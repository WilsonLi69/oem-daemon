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
//!   "cpus":  [{ "index": 0, "name": "CPU0_Temp" }],
//!   "dimms": [{ "cpu": 0, "channel": 3, "dimm": 0, "name": "DIMM_C3D0_Temp" }]
//! }
//! ```
//!
//! The plan is deliberately explicit: only the DIMM slots listed here are
//! requested, because asking the ME for unpopulated slots is what makes a
//! `4Bh` expensive, and only listed sensors are published.

use std::collections::HashSet;
use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::nm::DimmAddress;

const DEFAULT_POLL_INTERVAL_MS: u64 = 1000;
const DEFAULT_CHASSIS_PATH: &str = "/xyz/openbmc_project/inventory/system/board/custom_board";
const MIN_POLL_INTERVAL_MS: u64 = 100;

/// One temperature sensor to publish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SensorSpec {
    pub name: String,
    pub kind: SensorKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SensorKind {
    Cpu { index: u8 },
    Dimm { address: DimmAddress },
}

/// Loaded and validated configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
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
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DimmConfig {
    cpu: u8,
    channel: u8,
    dimm: u8,
    name: String,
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
            sensors.push(SensorSpec {
                name: cpu.name,
                kind: SensorKind::Cpu { index: cpu.index },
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
            sensors.push(SensorSpec {
                name: dimm.name,
                kind: SensorKind::Dimm { address },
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

    const MINIMAL: &str = r#"{
        "cpus": [{ "index": 0, "name": "CPU0_Temp" }]
    }"#;

    #[test]
    fn defaults_apply_to_the_optional_fields() {
        let config = Config::from_json(MINIMAL).unwrap();
        assert_eq!(config.poll_interval_ms, 1000);
        assert_eq!(config.chassis_path, DEFAULT_CHASSIS_PATH);
        assert_eq!(config.sensors.len(), 1);
        // dimms is optional, so an empty list is fine
        assert_eq!(config.temp_request().unwrap().dimms.len(), 0);
    }

    #[test]
    fn the_bench_configuration_parses() {
        let config = Config::from_json(
            r#"{
                "pollIntervalMs": 1000,
                "chassisPath": "/xyz/openbmc_project/inventory/system/board/custom_board",
                "cpus": [{ "index": 0, "name": "CPU0_Temp" }],
                "dimms": [{ "cpu": 0, "channel": 3, "dimm": 0, "name": "DIMM_C3D0_Temp" }]
            }"#,
        )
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
        let request = config.temp_request().unwrap();
        assert_eq!(request.cpus, vec![0]);
        assert_eq!(request.dimms.len(), 1);
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let err = Config::from_json(r#"{ "cpus": [], "poillIntervalMs": 1000 }"#).unwrap_err();
        assert!(format!("{err:#}").contains("unknown field"), "{err:#}");
    }

    #[test]
    fn poll_interval_has_a_floor() {
        let err = Config::from_json(
            r#"{ "pollIntervalMs": 10, "cpus": [{ "index": 0, "name": "CPU0_Temp" }] }"#,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("at least 100"), "{err:#}");
    }

    #[test]
    fn duplicate_and_invalid_names_are_rejected() {
        assert!(Config::from_json(
            r#"{ "cpus": [
                { "index": 0, "name": "T" },
                { "index": 1, "name": "T" }
            ] }"#
        )
        .is_err());
        assert!(Config::from_json(r#"{ "cpus": [{ "index": 0, "name": "CPU-0" }] }"#).is_err());
        assert!(Config::from_json(r#"{ "cpus": [{ "index": 4, "name": "CPU4" }] }"#).is_err());
    }

    #[test]
    fn the_same_dimm_cannot_appear_twice() {
        let err = Config::from_json(
            r#"{ "cpus": [{ "index": 0, "name": "CPU0_Temp" }],
                 "dimms": [
                    { "cpu": 0, "channel": 3, "dimm": 0, "name": "A" },
                    { "cpu": 0, "channel": 3, "dimm": 0, "name": "B" }
                 ] }"#,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("configured twice"), "{err:#}");
    }
}
