//! Standard D-Bus temperature sensors.
//!
//! Each sensor is five interfaces on one object:
//!
//! | Interface | Property | Purpose |
//! | :--- | :--- | :--- |
//! | `xyz.openbmc_project.Sensor.Value` | `Value`, `Unit` | the reading |
//! | `xyz.openbmc_project.Sensor.Threshold.Warning` | `WarningHigh`, `WarningAlarmHigh` | the warning limit and its alarm |
//! | `xyz.openbmc_project.Sensor.Threshold.Critical` | `CriticalHigh`, `CriticalAlarmHigh` | the critical limit and its alarm |
//! | `xyz.openbmc_project.State.Decorator.Availability` | `Available` | `false` while there is no trustworthy reading |
//! | `xyz.openbmc_project.Association.Definitions` | `Associations` | `chassis`/`all_sensors`, so Redfish lists it |
//!
//! That is the same shape `psu-nm-proxy` publishes for its temperature
//! sensors, which is what Redfish, the web UI and `dbus-sensors` consumers
//! already expect. The two threshold interfaces are the shape `dbus-sensors`
//! publishes for the board's own sensors, including the unusable low-side
//! properties as NaN - see [`crate::thresholds`].
//!
//! ## Why this file implements `org.freedesktop.DBus.Properties`
//!
//! zbus' built-in implementation rejects `GetAll("")` with "Invalid interface
//! name". bmcweb asks for exactly that when it renders a sensor
//! (`sensors.hpp`, `getAllProperties(..., "")`), relying on the convention
//! that an empty interface name means "every property on the object". sd-bus
//! implements it (`if (iface[0] == 0) iface = NULL;`), sdbusplus services
//! therefore answer it, and zbus does not.
//!
//! So each sensor object swaps zbus' standard `Properties` for the small
//! implementation below. It answers `Get`/`GetAll` for this object's own
//! interfaces, and `GetAll("")` with all of them merged. Without it the
//! sensor appears in the Redfish collection but every read of it is an
//! InternalError.

use std::borrow::Cow;
use std::collections::HashMap;

use anyhow::{Context, Result};
use zbus::fdo;
use zbus::object_server::InterfaceRef;
use zbus::zvariant::{OwnedValue, Value};
use zbus::Connection;

use crate::config::{Config, SensorKind};
use crate::thresholds::{Alarms, Limits};
use crate::SENSOR_ROOT;

pub const VALUE_INTERFACE: &str = "xyz.openbmc_project.Sensor.Value";
pub const WARNING_INTERFACE: &str = "xyz.openbmc_project.Sensor.Threshold.Warning";
pub const CRITICAL_INTERFACE: &str = "xyz.openbmc_project.Sensor.Threshold.Critical";
pub const AVAILABILITY_INTERFACE: &str = "xyz.openbmc_project.State.Decorator.Availability";
pub const ASSOCIATION_INTERFACE: &str = "xyz.openbmc_project.Association.Definitions";
pub const TEMPERATURE_UNIT: &str = "xyz.openbmc_project.Sensor.Value.Unit.DegreesC";
const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";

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

/// `xyz.openbmc_project.Sensor.Threshold.Warning`.
///
/// `WarningLow` and `WarningAlarmLow` exist because the interface is fixed;
/// they are NaN and `false`, the same values `dbus-sensors` publishes for a
/// sensor with only an upper limit, and bmcweb drops NaN thresholds from the
/// Redfish rendering.
struct WarningLimit {
    high: f64,
    alarm_high: bool,
}

#[zbus::interface(name = "xyz.openbmc_project.Sensor.Threshold.Warning")]
impl WarningLimit {
    #[zbus(property)]
    fn warning_high(&self) -> f64 {
        self.high
    }

    #[zbus(property)]
    fn warning_low(&self) -> f64 {
        f64::NAN
    }

    #[zbus(property)]
    fn warning_alarm_high(&self) -> bool {
        self.alarm_high
    }

    #[zbus(property)]
    fn warning_alarm_low(&self) -> bool {
        false
    }
}

/// `xyz.openbmc_project.Sensor.Threshold.Critical`.
struct CriticalLimit {
    high: f64,
    alarm_high: bool,
}

#[zbus::interface(name = "xyz.openbmc_project.Sensor.Threshold.Critical")]
impl CriticalLimit {
    #[zbus(property)]
    fn critical_high(&self) -> f64 {
        self.high
    }

    #[zbus(property)]
    fn critical_low(&self) -> f64 {
        f64::NAN
    }

    #[zbus(property)]
    fn critical_alarm_high(&self) -> bool {
        self.alarm_high
    }

    #[zbus(property)]
    fn critical_alarm_low(&self) -> bool {
        false
    }
}

/// Replacement for zbus' `org.freedesktop.DBus.Properties`, see the module
/// documentation.
struct SensorProperties {
    connection: Connection,
    path: String,
}

#[zbus::interface(name = "org.freedesktop.DBus.Properties")]
impl SensorProperties {
    async fn get(&self, interface_name: &str, property_name: &str) -> fdo::Result<OwnedValue> {
        let properties = self.properties(interface_name).await?;
        properties.get(property_name).cloned().ok_or_else(|| {
            fdo::Error::UnknownProperty(format!("Unknown property '{property_name}'"))
        })
    }

    async fn get_all(&self, interface_name: &str) -> fdo::Result<HashMap<String, OwnedValue>> {
        self.properties(interface_name).await
    }

    async fn set(
        &self,
        interface_name: &str,
        property_name: &str,
        _value: Value<'_>,
    ) -> fdo::Result<()> {
        Err(fdo::Error::PropertyReadOnly(format!(
            "{interface_name}.{property_name} is read-only"
        )))
    }

    /// Declared so introspection still advertises it; zbus emits the signal
    /// itself from `SignalEmitter`, not through this method.
    #[zbus(signal)]
    #[rustfmt::skip]
    async fn properties_changed(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        interface_name: &str,
        changed_properties: HashMap<&str, Value<'_>>,
        invalidated_properties: Cow<'_, [&str]>,
    ) -> zbus::Result<()>;
}

impl SensorProperties {
    /// Every property on the object, or the ones of `interface_name`.
    ///
    /// An empty name means "all interfaces", which is what sd-bus and
    /// sdbusplus do and what bmcweb relies on.
    async fn properties(&self, interface_name: &str) -> fdo::Result<HashMap<String, OwnedValue>> {
        let wants = |name: &str| interface_name.is_empty() || interface_name == name;
        let mut properties = HashMap::new();

        if wants(VALUE_INTERFACE) {
            let iface = self
                .connection
                .object_server()
                .interface::<_, SensorValue>(self.path.as_str())
                .await
                .map_err(failed)?;
            let value = iface.get().await;
            properties.insert("Value".to_owned(), owned(value.value)?);
            properties.insert("Unit".to_owned(), owned(value.unit.clone())?);
        }

        if wants(AVAILABILITY_INTERFACE) {
            let iface = self
                .connection
                .object_server()
                .interface::<_, Availability>(self.path.as_str())
                .await
                .map_err(failed)?;
            properties.insert("Available".to_owned(), owned(iface.get().await.available)?);
        }

        if wants(WARNING_INTERFACE) {
            let iface = self
                .connection
                .object_server()
                .interface::<_, WarningLimit>(self.path.as_str())
                .await
                .map_err(failed)?;
            let warning = iface.get().await;
            properties.insert("WarningHigh".to_owned(), owned(warning.high)?);
            properties.insert("WarningLow".to_owned(), owned(f64::NAN)?);
            properties.insert("WarningAlarmHigh".to_owned(), owned(warning.alarm_high)?);
            properties.insert("WarningAlarmLow".to_owned(), owned(false)?);
        }

        if wants(CRITICAL_INTERFACE) {
            let iface = self
                .connection
                .object_server()
                .interface::<_, CriticalLimit>(self.path.as_str())
                .await
                .map_err(failed)?;
            let critical = iface.get().await;
            properties.insert("CriticalHigh".to_owned(), owned(critical.high)?);
            properties.insert("CriticalLow".to_owned(), owned(f64::NAN)?);
            properties.insert("CriticalAlarmHigh".to_owned(), owned(critical.alarm_high)?);
            properties.insert("CriticalAlarmLow".to_owned(), owned(false)?);
        }

        if wants(ASSOCIATION_INTERFACE) {
            let iface = self
                .connection
                .object_server()
                .interface::<_, Associations>(self.path.as_str())
                .await
                .map_err(failed)?;
            properties.insert(
                "Associations".to_owned(),
                owned(iface.get().await.associations.clone())?,
            );
        }

        // The standard interfaces carry no properties; an empty map is the
        // right answer for them, not an unknown-interface error.
        let known_standard = matches!(
            interface_name,
            "org.freedesktop.DBus.Peer"
                | "org.freedesktop.DBus.Introspectable"
                | PROPERTIES_INTERFACE
        );
        if properties.is_empty() && !interface_name.is_empty() && !known_standard {
            return Err(fdo::Error::UnknownInterface(format!(
                "Unknown interface '{interface_name}'"
            )));
        }

        Ok(properties)
    }
}

fn failed(error: zbus::Error) -> fdo::Error {
    fdo::Error::Failed(error.to_string())
}

/// Converts a property value to the type `GetAll` returns.
fn owned<T>(value: T) -> fdo::Result<OwnedValue>
where
    T: Into<Value<'static>>,
{
    OwnedValue::try_from(value.into())
        .map_err(|error| fdo::Error::Failed(format!("cannot encode property: {error}")))
}

struct Published {
    value: InterfaceRef<SensorValue>,
    availability: InterfaceRef<Availability>,
    warning: InterfaceRef<WarningLimit>,
    critical: InterfaceRef<CriticalLimit>,
    limits: Limits,
    name: String,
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
            conn.object_server()
                .at(
                    path.as_str(),
                    WarningLimit {
                        high: spec.limits.warning_high,
                        alarm_high: false,
                    },
                )
                .await
                .with_context(|| format!("cannot publish {path} Warning"))?;
            conn.object_server()
                .at(
                    path.as_str(),
                    CriticalLimit {
                        high: spec.limits.critical_high,
                        alarm_high: false,
                    },
                )
                .await
                .with_context(|| format!("cannot publish {path} Critical"))?;

            // Replace zbus' `Properties` (see the module documentation). The
            // standard interface is pre-registered for every object, so it has
            // to be removed before ours can take its place.
            conn.object_server()
                .remove::<zbus::fdo::Properties, _>(path.as_str())
                .await
                .with_context(|| format!("cannot replace the Properties interface at {path}"))?;
            conn.object_server()
                .at(
                    path.as_str(),
                    SensorProperties {
                        connection: conn.clone(),
                        path: path.clone(),
                    },
                )
                .await
                .with_context(|| format!("cannot publish Properties at {path}"))?;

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
            let warning = conn
                .object_server()
                .interface::<_, WarningLimit>(path.as_str())
                .await
                .with_context(|| format!("cannot look up {path}"))?;
            let critical = conn
                .object_server()
                .interface::<_, CriticalLimit>(path.as_str())
                .await
                .with_context(|| format!("cannot look up {path}"))?;

            sensors.push(Published {
                value,
                availability,
                warning,
                critical,
                limits: spec.limits,
                name: spec.name.clone(),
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
        drop(iface);

        // Thresholds. The previous state is the D-Bus properties themselves,
        // so there is no second copy to keep in step.
        let previous = Alarms {
            warning: sensor.warning.get().await.alarm_high,
            critical: sensor.critical.get().await.alarm_high,
        };
        let next = previous.step(reading, &sensor.limits);
        if next.warning != previous.warning {
            let mut iface = sensor.warning.get_mut().await;
            iface.alarm_high = next.warning;
            iface
                .warning_alarm_high_changed(sensor.warning.signal_emitter())
                .await
                .context("cannot emit WarningAlarmHigh change")?;
            log_transition(
                &sensor.name,
                "warning",
                next.warning,
                reading,
                sensor.limits.warning_high,
            );
        }
        if next.critical != previous.critical {
            let mut iface = sensor.critical.get_mut().await;
            iface.alarm_high = next.critical;
            iface
                .critical_alarm_high_changed(sensor.critical.signal_emitter())
                .await
                .context("cannot emit CriticalAlarmHigh change")?;
            log_transition(
                &sensor.name,
                "critical",
                next.critical,
                reading,
                sensor.limits.critical_high,
            );
        }

        Ok(())
    }
}

/// One line per alarm transition, so the journal records when and why a limit
/// fired. A steady sensor logs nothing.
fn log_transition(name: &str, level: &str, asserted: bool, reading: Option<f64>, limit: f64) {
    match (asserted, reading) {
        (true, Some(value)) => {
            eprintln!("oem-daemon: {name} = {value} C crossed the {level} limit {limit} C")
        }
        (false, Some(value)) => {
            eprintln!("oem-daemon: {name} = {value} C cleared the {level} limit {limit} C")
        }
        (false, None) => eprintln!("oem-daemon: {name} has no reading, clearing the {level} limit"),
        (true, None) => {
            eprintln!("oem-daemon: {name} asserts the {level} limit {limit} C with no reading")
        }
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

    #[test]
    fn values_convert_to_the_property_type() {
        assert!(owned(42.0f64).is_ok());
        assert!(owned(true).is_ok());
        assert!(owned("text".to_owned()).is_ok());
        assert!(owned(vec![("a".to_owned(), "b".to_owned(), "c".to_owned())]).is_ok());
    }
}
