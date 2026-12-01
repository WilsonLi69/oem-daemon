//! Standard D-Bus temperature sensors.
//!
//! Each sensor is three interfaces on one object:
//!
//! | Interface | Property | Purpose |
//! | :--- | :--- | :--- |
//! | `xyz.openbmc_project.Sensor.Value` | `Value`, `Unit` | the reading |
//! | `xyz.openbmc_project.State.Decorator.Availability` | `Available` | `false` while there is no trustworthy reading |
//! | `xyz.openbmc_project.Association.Definitions` | `Associations` | `chassis`/`all_sensors`, so Redfish lists it |
//!
//! That is the same shape `psu-nm-proxy` publishes for its temperature
//! sensors, which is what Redfish, the web UI and `dbus-sensors` consumers
//! already expect.

use anyhow::{Context, Result};
use zbus::object_server::InterfaceRef;
use zbus::Connection;

use crate::config::{Config, SensorKind};
use crate::SENSOR_ROOT;

pub const VALUE_INTERFACE: &str = "xyz.openbmc_project.Sensor.Value";
pub const AVAILABILITY_INTERFACE: &str = "xyz.openbmc_project.State.Decorator.Availability";
pub const ASSOCIATION_INTERFACE: &str = "xyz.openbmc_project.Association.Definitions";
pub const TEMPERATURE_UNIT: &str = "xyz.openbmc_project.Sensor.Value.Unit.DegreesC";

/// Object path of the sensor called `name`.
pub fn sensor_path(name: &str) -> String {
    format!("{SENSOR_ROOT}/temperature/{name}")
}

struct SensorValue {
    value: f64,
    unit: String,
}

#[zbus::interface(name = "xyz.openbmc_project.Sensor.Value")]
impl SensorValue {
    #[zbus(property)]
    fn value(&self) -> f64 {
        self.value
    }

    #[zbus(property)]
    fn unit(&self) -> &str {
        &self.unit
    }
}

struct Availability {
    available: bool,
}

#[zbus::interface(name = "xyz.openbmc_project.State.Decorator.Availability")]
impl Availability {
    #[zbus(property)]
    fn available(&self) -> bool {
        self.available
    }
}

struct Associations {
    associations: Vec<(String, String, String)>,
}

#[zbus::interface(name = "xyz.openbmc_project.Association.Definitions")]
impl Associations {
    #[zbus(property)]
    fn associations(&self) -> Vec<(String, String, String)> {
        self.associations.clone()
    }
}

struct Published {
    value: InterfaceRef<SensorValue>,
    availability: InterfaceRef<Availability>,
}

/// Publishes every sensor in the plan and keeps its two mutable properties.
pub struct Publisher {
    sensors: Vec<Published>,
}

impl Publisher {
    /// Creates all sensor objects, starting unavailable with a NaN value.
    ///
    /// Nothing is known before the first successful `4Bh`, and publishing a
    /// zero would look like a very cold CPU.
    pub async fn publish(conn: &Connection, config: &Config) -> Result<Self> {
        let mut sensors = Vec::with_capacity(config.sensors.len());

        for spec in &config.sensors {
            let path = sensor_path(&spec.name);
            let association = vec![(
                "chassis".to_owned(),
                "all_sensors".to_owned(),
                config.chassis_path.clone(),
            )];

            conn.object_server()
                .at(
                    path.as_str(),
                    SensorValue {
                        value: f64::NAN,
                        unit: TEMPERATURE_UNIT.to_owned(),
                    },
                )
                .await
                .with_context(|| format!("cannot publish {path}"))?;
            conn.object_server()
                .at(path.as_str(), Availability { available: false })
                .await
                .with_context(|| format!("cannot publish {path}"))?;
            conn.object_server()
                .at(
                    path.as_str(),
                    Associations {
                        associations: association,
                    },
                )
                .await
                .with_context(|| format!("cannot publish {path}"))?;

            let value = conn
                .object_server()
                .interface::<_, SensorValue>(path.as_str())
                .await
                .with_context(|| format!("cannot look up {path}"))?;
            let availability = conn
                .object_server()
                .interface::<_, Availability>(path.as_str())
                .await
                .with_context(|| format!("cannot look up {path}"))?;

            sensors.push(Published {
                value,
                availability,
            });
        }

        Ok(Self { sensors })
    }

    pub fn len(&self) -> usize {
        self.sensors.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sensors.is_empty()
    }

    /// Publishes one reading. `None` means "no trustworthy reading": the value
    /// becomes NaN and the sensor unavailable.
    ///
    /// Properties change only when they actually change, so a steady CPU does
    /// not wake every D-Bus client once a second.
    pub async fn set(&self, index: usize, reading: Option<f64>) -> Result<()> {
        let sensor = self
            .sensors
            .get(index)
            .with_context(|| format!("sensor {index} is not published"))?;

        let value = reading.unwrap_or(f64::NAN);
        {
            let mut iface = sensor.value.get_mut().await;
            if !same_value(iface.value, value) {
                iface.value = value;
                iface
                    .value_changed(sensor.value.signal_emitter())
                    .await
                    .context("cannot emit Value change")?;
            }
        }

        let available = reading.is_some();
        let mut iface = sensor.availability.get_mut().await;
        if iface.available != available {
            iface.available = available;
            iface
                .available_changed(sensor.availability.signal_emitter())
                .await
                .context("cannot emit Available change")?;
        }

        Ok(())
    }
}

/// NaN equals NaN for the purpose of "the reading did not change".
fn same_value(a: f64, b: f64) -> bool {
    (a.is_nan() && b.is_nan()) || a == b
}

/// Used by the startup log.
pub fn describe(spec: &crate::config::SensorSpec) -> String {
    match spec.kind {
        SensorKind::Cpu { index } => format!("{} (CPU{index})", spec.name),
        SensorKind::Dimm { address } => format!(
            "{} (cpu{} channel{} dimm{})",
            spec.name, address.cpu, address.channel, address.dimm
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_under_the_temperature_class() {
        assert_eq!(
            sensor_path("CPU0_Temp"),
            "/xyz/openbmc_project/sensors/temperature/CPU0_Temp"
        );
    }

    #[test]
    fn nan_is_stable_for_change_detection() {
        assert!(same_value(f64::NAN, f64::NAN));
        assert!(same_value(42.0, 42.0));
        assert!(!same_value(42.0, 43.0));
        assert!(!same_value(f64::NAN, 0.0));
    }

    #[test]
    fn the_service_name_is_a_valid_bus_name() {
        assert!(crate::SERVICE_NAME.contains('.'));
    }
}
