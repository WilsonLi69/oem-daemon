//! Warning and critical limits, and the alarm state machine behind them.
//!
//! The shape is the one `dbus-sensors` publishes for the board's ADC and
//! LM95241 sensors, because that is what bmcweb, the web UI and anything else
//! reading a sensor already understand:
//!
//! ```text
//! xyz.openbmc_project.Sensor.Threshold.Warning   WarningHigh, WarningLow,
//!                                                WarningAlarmHigh, WarningAlarmLow
//! xyz.openbmc_project.Sensor.Threshold.Critical  CriticalHigh, CriticalLow,
//!                                                CriticalAlarmHigh, CriticalAlarmLow
//! ```
//!
//! Only the high side is used here: these are temperatures, and a cold CPU is
//! not a fault. The low properties exist so the interfaces have the same shape
//! as the board's other sensors; `dbus-sensors` publishes them as NaN for the
//! same reason, and bmcweb leaves NaN thresholds out of Redfish altogether.
//!
//! ## Why the release is not simply the inverse of the assert
//!
//! A reading that hovers at a limit would otherwise toggle the alarm on every
//! sample, and every toggle is a `PropertiesChanged` that a client may turn
//! into an event. So the assert is immediate - one sample at or above the
//! limit is a real excursion and must not be delayed (ADR-0004 records the
//! same rule for PSU faults: suppressing the first true fault is worse than
//! one extra record) - while the release needs the reading to come back past
//! the limit by `hysteresis`. That is the same Schmitt-trigger behaviour
//! `dbus-sensors`' `thresholds::checkThresholds` implements, so a sensor
//! published by this daemon and one published by `dbus-sensors` behave
//! identically.

use serde::Deserialize;

/// Limits for one sensor, from `/etc/oem-daemon/config.json`.
///
/// `deny_unknown_fields` is deliberate: a misspelled key would otherwise
/// silently fall back to a default, and a sensor with no limit is exactly what
/// roadmap 4.4 exists to prevent.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Limits {
    /// `WarningHigh`, degrees Celsius.
    pub warning_high: f64,
    /// `CriticalHigh`, degrees Celsius.
    pub critical_high: f64,
    /// How far below a limit the reading has to retreat before the alarm
    /// clears, degrees Celsius.
    pub hysteresis: f64,
}

impl Limits {
    /// Rejects limits that cannot describe a working sensor.
    pub fn validate(&self) -> Result<(), String> {
        if !self.warning_high.is_finite() || !self.critical_high.is_finite() {
            return Err("threshold values must be finite".to_owned());
        }
        if !(self.hysteresis.is_finite() && self.hysteresis > 0.0) {
            return Err(format!(
                "hysteresis must be a positive number, got {}",
                self.hysteresis
            ));
        }
        if self.critical_high <= self.warning_high {
            return Err(format!(
                "criticalHigh ({}) must be above warningHigh ({})",
                self.critical_high, self.warning_high
            ));
        }
        Ok(())
    }
}

/// Which alarms are asserted. One of these belongs to each published sensor.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Alarms {
    pub warning: bool,
    pub critical: bool,
}

impl Alarms {
    /// The next state, given the previous one and the reading.
    ///
    /// `None` means "no trustworthy reading": the sensor is unavailable, so
    /// neither alarm can be true. This is what keeps a host power-off from
    /// looking like a cold CPU that tripped a limit.
    pub fn step(self, reading: Option<f64>, limits: &Limits) -> Self {
        let Some(value) = reading else {
            return Self::default();
        };
        Self {
            warning: step_high(self.warning, value, limits.warning_high, limits.hysteresis),
            critical: step_high(
                self.critical,
                value,
                limits.critical_high,
                limits.hysteresis,
            ),
        }
    }

    /// True if anything is asserted, for the log line.
    pub fn any(&self) -> bool {
        self.warning || self.critical
    }
}

/// One limit, as a Schmitt trigger.
fn step_high(asserted: bool, value: f64, limit: f64, hysteresis: f64) -> bool {
    if value >= limit {
        true
    } else if value < limit - hysteresis {
        false
    } else {
        asserted
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits() -> Limits {
        Limits {
            warning_high: 88.0,
            critical_high: 93.0,
            hysteresis: 1.0,
        }
    }

    fn step(alarms: Alarms, reading: Option<f64>) -> Alarms {
        alarms.step(reading, &limits())
    }

    #[test]
    fn a_reading_at_the_limit_asserts() {
        let a = step(Alarms::default(), Some(88.0));
        assert!(a.warning, "88 C must warn at a warning limit of 88 C");
        assert!(!a.critical);
    }

    #[test]
    fn a_reading_below_the_limit_does_not_assert() {
        let a = step(Alarms::default(), Some(87.875));
        assert!(!a.warning);
    }

    #[test]
    fn the_alarm_latches_until_the_reading_retreats_past_the_hysteresis() {
        let asserted = step(Alarms::default(), Some(89.0));
        assert!(asserted.warning);
        // One degree below the limit is still inside the one degree band.
        assert!(step(asserted, Some(87.5)).warning);
        // Below limit - hysteresis it clears.
        assert!(!step(asserted, Some(86.875)).warning);
    }

    #[test]
    fn the_band_edge_itself_stays_asserted() {
        let asserted = step(Alarms::default(), Some(89.0));
        // Exactly limit - hysteresis is not "below" it.
        assert!(step(asserted, Some(87.0)).warning);
    }

    #[test]
    fn a_cleared_alarm_does_not_reassert_inside_the_band() {
        let cleared = Alarms::default();
        // 87.5 is inside the band and below the limit: no new assert.
        assert!(!step(cleared, Some(87.5)).warning);
    }

    #[test]
    fn critical_is_independent_and_also_warns() {
        let a = step(Alarms::default(), Some(94.0));
        assert!(a.warning, "a value above critical is also above warning");
        assert!(a.critical);
    }

    #[test]
    fn critical_releases_with_the_same_hysteresis() {
        let a = step(Alarms::default(), Some(94.0));
        assert!(step(a, Some(92.5)).critical, "0.5 C below must latch");
        let cleared = step(a, Some(91.875));
        assert!(!cleared.critical);
        // 91.875 C is still far above the 88 C warning limit, so the warning
        // stays asserted: the two limits are independent.
        assert!(cleared.warning);
        let cooler = step(cleared, Some(86.875));
        assert!(!cooler.warning);
    }

    #[test]
    fn an_unavailable_reading_clears_both_alarms() {
        let a = step(Alarms::default(), Some(99.0));
        assert!(a.any());
        assert_eq!(step(a, None), Alarms::default());
    }

    #[test]
    fn a_nan_reading_keeps_the_current_state() {
        // Only `None` means "no trustworthy reading". NaN cannot arrive from
        // the poller, and every comparison with it is false, so the state is
        // kept rather than cleared - clearing here would hide a genuine
        // assertion behind a NaN that nothing produces.
        assert!(!step(Alarms::default(), Some(f64::NAN)).any());
        let asserted = step(Alarms::default(), Some(94.0));
        assert!(step(asserted, Some(f64::NAN)).any());
    }

    #[test]
    fn limits_are_validated() {
        assert!(limits().validate().is_ok());

        let inverted = Limits {
            warning_high: 93.0,
            critical_high: 88.0,
            hysteresis: 1.0,
        };
        assert!(inverted.validate().is_err());

        let equal = Limits {
            warning_high: 90.0,
            critical_high: 90.0,
            hysteresis: 1.0,
        };
        assert!(equal.validate().is_err());

        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let limits = Limits {
                hysteresis: bad,
                ..limits()
            };
            assert!(
                limits.validate().is_err(),
                "hysteresis {bad} must be rejected"
            );
        }

        let infinite = Limits {
            warning_high: f64::INFINITY,
            ..limits()
        };
        assert!(infinite.validate().is_err());
    }
}
