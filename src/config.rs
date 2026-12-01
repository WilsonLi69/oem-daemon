//! Declarative sensor plan read at startup.
//!
//! The file lives in the layer (`/etc/oem-daemon/config.json`) so that a
//! board's sensor list is a configuration change, not a source change. This
//! mirrors the decision recorded in ADR-0002 for `psu-nm-proxy`.
//!
//! A concrete configuration:
//!
//! ```json
//! {
//!   "pollIntervalMs": 1000,
//!   "chassisPath": "/xyz/openbmc_project/inventory/system/board/custom_board",
//!   "cpus":  [{ "index": 0, "name": "CPU0_Temp",
//!               "thresholds": { "warningHigh": 88, "criticalHigh": 93,
//!                               "hysteresis": 1 } }],
//!   "dimms": [{ "cpu": 0, "channel": 3, "dimm": 0, "name": "DIMM_C3D0_Temp",
//!               "thresholds": { "warningHigh": 80, "criticalHigh": 85,
//!                               "hysteresis": 1 } }]
//! }
//! ```
//!
//! The plan is deliberately explicit: only the DIMM slots listed here are
//! requested, because asking the ME for unpopulated slots is what makes a
//! `4Bh` expensive, and only listed sensors are published.
//!
//! `thresholds` is required, not optional. Roadmap 4.4 asks for every
//! published sensor to be judgeable; an optional block would let a sensor ship
//! with no limits at all by simple omission, which is the state this ticket
//! fixes. `warningHigh`, `criticalHigh` and `hysteresis` are absolute degrees
//! Celsius, and the daemon checks them against the part it finds (see
//! [`crate::poller`]).

use std::collections::HashSet;
use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::nm::DimmAddress;
use crate::thresholds::Limits;

const DEFAULT_POLL_INTERVAL_MS: u64 = 1000;
const DEFAULT_CHASSIS_PATH: &str = "/xyz/openbmc_project/inventory/system/board/custom_board";
const MIN_POLL_INTERVAL_MS: u64 = 100;

/// One temperature sensor to publish.
#[derive(Debug, Clone, PartialEq)]
pub struct SensorSpec {
    pub name: String,
    pub kind: SensorKind,
    /// Warning and critical limits. Every published sensor carries them: a
    /// sensor a client can read but not judge is the gap roadmap 4.4 closes.
    pub limits: Limits,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SensorKind {
    Cpu { index: u8 },
    Dimm { address: DimmAddress },
}

/// Loaded and validated configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub poll_interval_ms: u64,
    pub chassis_path: String,
    pub sensors: Vec<SensorSpec>,
}

impl Config {
    /// Reads and validates a configuration file.
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        Self::from_json(&text).with_context(|| format!("invalid {}", path.display()))
    }

    /// Parses and validates a configuration document. Public so tests do not
    /// need a file.
    pub fn from_json(text: &str) -> Result<Self> {
        let raw: RawConfig = serde_json::from_str(text).context("not valid JSON")?;
        raw.validate()
    }

    /// The `4Bh` request implied by this plan.
    pub fn temp_request(&self) -> Result<crate::nm::TempRequest> {
        let cpus = self.sensors.iter().filter_map(|sensor| match sensor.kind {
            SensorKind::Cpu { index } => Some(index),
            SensorKind::Dimm { .. } => None,
        });
        let dimms = self.sensors.iter().filter_map(|sensor| match sensor.kind {
            SensorKind::Dimm { address } => Some(address),
            SensorKind::Cpu { .. } => None,
        });
        Ok(crate::nm::TempRequest::new(cpus, dimms)?)
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawConfig {
    #[serde(default = "default_poll_interval_ms")]
    poll_interval_ms: u64,
    #[serde(default = "default_chassis_path")]
    chassis_path: String,
    cpus: Vec<CpuConfig>,
    #[serde(default)]
    dimms: Vec<DimmConfig>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CpuConfig {
    index: u8,
    name: String,
    thresholds: Limits,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DimmConfig {
    cpu: u8,
    channel: u8,
    dimm: u8,
    name: String,
    thresholds: Limits,
}

fn default_poll_interval_ms() -> u64 {
    DEFAULT_POLL_INTERVAL_MS
}

fn default_chassis_path() -> String {
    DEFAULT_CHASSIS_PATH.to_owned()
}

impl RawConfig {
    fn validate(self) -> Result<Config> {
        if self.poll_interval_ms < MIN_POLL_INTERVAL_MS {
            bail!(
                "pollIntervalMs must be at least {MIN_POLL_INTERVAL_MS}, got {}",
                self.poll_interval_ms
            );
        }
        if !self.chassis_path.starts_with('/') || self.chassis_path.len() < 2 {
            bail!("chassisPath must be an absolute D-Bus object path");
        }
        if self.cpus.is_empty() {
            bail!("at least one CPU must be configured");
        }

        let mut names = HashSet::new();
        let mut cpu_indexes = HashSet::new();
        let mut dimm_addresses = HashSet::new();
        let mut sensors = Vec::with_capacity(self.cpus.len() + self.dimms.len());

        for cpu in self.cpus {
            if cpu.index > 3 {
                bail!("CPU index {} is outside 0..=3", cpu.index);
            }
            if !cpu_indexes.insert(cpu.index) {
                bail!("CPU {} is configured twice", cpu.index);
            }
            check_sensor_name(&cpu.name)?;
            if !names.insert(cpu.name.clone()) {
                bail!("sensor name {} is used twice", cpu.name);
            }
            cpu.thresholds
                .validate()
                .map_err(|reason| anyhow::anyhow!("CPU {} thresholds: {reason}", cpu.index))?;
            sensors.push(SensorSpec {
                name: cpu.name,
                kind: SensorKind::Cpu { index: cpu.index },
                limits: cpu.thresholds,
            });
        }

        for dimm in self.dimms {
            if dimm.cpu > 3 || dimm.channel > 3 || dimm.dimm > 3 {
                bail!(
                    "DIMM address cpu={} channel={} dimm={} is outside 0..=3",
                    dimm.cpu,
                    dimm.channel,
                    dimm.dimm
                );
            }
            let address = DimmAddress {
                cpu: dimm.cpu,
                channel: dimm.channel,
                dimm: dimm.dimm,
            };
            if !dimm_addresses.insert(address) {
                bail!(
                    "DIMM cpu={} channel={} dimm={} is configured twice",
                    dimm.cpu,
                    dimm.channel,
                    dimm.dimm
                );
            }
            check_sensor_name(&dimm.name)?;
            if !names.insert(dimm.name.clone()) {
                bail!("sensor name {} is used twice", dimm.name);
            }
            dimm.thresholds.validate().map_err(|reason| {
                anyhow::anyhow!(
                    "DIMM cpu={} channel={} dimm={} thresholds: {reason}",
                    dimm.cpu,
                    dimm.channel,
                    dimm.dimm
                )
            })?;
            sensors.push(SensorSpec {
                name: dimm.name,
                kind: SensorKind::Dimm { address },
                limits: dimm.thresholds,
            });
        }

        Ok(Config {
            poll_interval_ms: self.poll_interval_ms,
            chassis_path: self.chassis_path,
            sensors,
        })
    }
}

/// D-Bus object paths are built by appending the name to a fixed prefix, so
/// the name must be a single valid element: no slashes, no dots, no dashes.
fn check_sensor_name(name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("sensor name must not be empty");
    }
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        bail!("sensor name {name:?} must be ASCII letters, digits or '_'");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: &str =
        r#""thresholds": { "warningHigh": 88, "criticalHigh": 93, "hysteresis": 1 }"#;

    fn cpu(index: u8, name: &str) -> String {
        format!(r#"{{ "index": {index}, "name": "{name}", {LIMITS} }}"#)
    }

    fn config(cpus: &str, dimms: &str) -> String {
        format!(r#"{{ "cpus": [{cpus}], "dimms": [{dimms}] }}"#)
    }

    fn minimal() -> String {
        config(&cpu(0, "CPU0_Temp"), "")
    }

    #[test]
    fn defaults_apply_to_the_optional_fields() {
        let config = Config::from_json(&minimal()).unwrap();
        assert_eq!(config.poll_interval_ms, 1000);
        assert_eq!(config.chassis_path, DEFAULT_CHASSIS_PATH);
        assert_eq!(config.sensors.len(), 1);
        // dimms is optional, so an empty list is fine
        assert_eq!(config.temp_request().unwrap().dimms.len(), 0);
    }

    #[test]
    fn the_bench_configuration_parses() {
        let config = Config::from_json(&config(
            &cpu(0, "CPU0_Temp"),
            r#"{ "cpu": 0, "channel": 3, "dimm": 0, "name": "DIMM_C3D0_Temp",
                 "thresholds": { "warningHigh": 80, "criticalHigh": 85, "hysteresis": 1 } }"#,
        ))
        .unwrap();
        assert_eq!(config.sensors.len(), 2);
        assert_eq!(
            config.sensors[1].kind,
            SensorKind::Dimm {
                address: DimmAddress {
                    cpu: 0,
                    channel: 3,
                    dimm: 0
                }
            }
        );
        assert_eq!(
            config.sensors[1].limits,
            Limits {
                warning_high: 80.0,
                critical_high: 85.0,
                hysteresis: 1.0
            }
        );
        let request = config.temp_request().unwrap();
        assert_eq!(request.cpus, vec![0]);
        assert_eq!(request.dimms.len(), 1);
    }

    #[test]
    fn a_sensor_without_thresholds_is_rejected() {
        let err =
            Config::from_json(r#"{ "cpus": [{ "index": 0, "name": "CPU0_Temp" }] }"#).unwrap_err();
        assert!(format!("{err:#}").contains("thresholds"), "{err:#}");
    }

    #[test]
    fn unknown_threshold_keys_are_rejected() {
        // A typo must not silently become a default limit.
        let err = Config::from_json(&config(
            r#"{ "index": 0, "name": "CPU0_Temp",
                 "thresholds": { "warningHigh": 88, "criticalHigh": 93, "hysterisis": 1 } }"#,
            "",
        ))
        .unwrap_err();
        assert!(format!("{err:#}").contains("unknown field"), "{err:#}");
    }

    #[test]
    fn nonsensical_thresholds_are_rejected() {
        for limits in [
            r#"{ "warningHigh": 93, "criticalHigh": 88, "hysteresis": 1 }"#,
            r#"{ "warningHigh": 90, "criticalHigh": 90, "hysteresis": 1 }"#,
            r#"{ "warningHigh": 88, "criticalHigh": 93, "hysteresis": 0 }"#,
            r#"{ "warningHigh": 88, "criticalHigh": 93, "hysteresis": -1 }"#,
        ] {
            let json =
                format!(r#"{{ "cpus": [{{ "index": 0, "name": "T", "thresholds": {limits} }}] }}"#);
            assert!(
                Config::from_json(&json).is_err(),
                "thresholds {limits} should be rejected"
            );
        }
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let err = Config::from_json(r#"{ "cpus": [], "poillIntervalMs": 1000 }"#).unwrap_err();
        assert!(format!("{err:#}").contains("unknown field"), "{err:#}");
    }

    #[test]
    fn poll_interval_has_a_floor() {
        let err = Config::from_json(&format!(
            r#"{{ "pollIntervalMs": 10, "cpus": [{}] }}"#,
            cpu(0, "CPU0_Temp")
        ))
        .unwrap_err();
        assert!(format!("{err:#}").contains("at least 100"), "{err:#}");
    }

    #[test]
    fn duplicate_and_invalid_names_are_rejected() {
        assert!(
            Config::from_json(&config(&format!("{}, {}", cpu(0, "T"), cpu(1, "T")), "")).is_err()
        );
        assert!(Config::from_json(&config(&cpu(0, "CPU-0"), "")).is_err());
        assert!(Config::from_json(&config(&cpu(4, "CPU4"), "")).is_err());
    }

    #[test]
    fn the_same_dimm_cannot_appear_twice() {
        let dimm = |name: &str| {
            format!(r#"{{ "cpu": 0, "channel": 3, "dimm": 0, "name": "{name}", {LIMITS} }}"#)
        };
        let err = Config::from_json(&config(
            &cpu(0, "CPU0_Temp"),
            &format!("{}, {}", dimm("A"), dimm("B")),
        ))
        .unwrap_err();
        assert!(format!("{err:#}").contains("configured twice"), "{err:#}");
    }
}
