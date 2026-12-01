//! OEM daemon for OpenBMC.
//!
//! This is the first slice of the single Rust daemon described in
//! `docs/roadmap.md` §3.8: it owns the Intel ME Node Manager temperature path
//! (`4Bh` + `46h`) and nothing else. PSU telemetry stays with `psu-nm-proxy`
//! until the port ticket; this daemon never issues a `D9h`/`D7h`/`D8h`.
//!
//! The crate is split so that everything that can be checked without hardware
//! is:
//!
//! - [`nm`] encodes and decodes the Node Manager commands. It is pure and is
//!   tested against the raw captures in
//!   `docs/research/26-me-node-manager-temperature.md`.
//! - [`config`] is the declarative sensor plan read at startup (ADR-0002 puts
//!   it in the layer, not in this repository).
//! - [`ipmb`] is the D-Bus client for
//!   `xyz.openbmc_project.Ipmi.Channel.Ipmb.sendRequest`.
//! - [`thresholds`] holds the warning/critical limits and the alarm state
//!   machine, which is pure and tested without hardware.
//! - [`sensors`] publishes standard temperature sensors.
//! - [`poller`] joins them: one request per second, unavailable rather than
//!   zero on every failure mode.

pub mod config;
pub mod ipmb;
pub mod me;
pub mod nm;
pub mod poller;
pub mod sensors;
pub mod thresholds;

/// Well-known name this daemon requests on the system bus.
pub const SERVICE_NAME: &str = "xyz.openbmc_project.OemDaemon";

/// Root of the temperature sensor objects this daemon owns.
pub const SENSOR_ROOT: &str = "/xyz/openbmc_project/sensors";

/// Declarative configuration installed by the layer.
pub const DEFAULT_CONFIG_PATH: &str = "/etc/oem-daemon/config.json";
