//! The poll loop: one `4Bh` per interval, `46h` once per host power-on.
//!
//! ```text
//! tick ──▶ gate passed? ──no──▶ DEh ──▶ pass? ──no──▶ all unavailable
//!             │ yes                        │ yes
//!             ▼                            ▼
//!           4Bh ──▶ 0xD5 ──▶ all unavailable, forget Tjmax
//!             │ ok
//!             ▼
//!        missing Tjmax for a present CPU? ──▶ 46h
//!             ▼
//!        publish (die = Tjmax - margin; DIMM bytes are already Celsius)
//! ```
//!
//! `46h` is read once per host power-on because `Tjmax` and the TCC offset are
//! constants of the part; the transition is detected by `4Bh` starting to
//! answer `cc=0` after `cc=0xD5`.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::Result;
use tokio::time::{interval, MissedTickBehavior};

use crate::config::{Config, SensorKind, SensorSpec};
use crate::me::{MeError, NodeManager};
use crate::nm::{CpuLimits, CpuReading, DimmReading, TempReading, TempRequest};
use crate::sensors::Publisher;

/// Consecutive non-"host off" failures before the `DEh` gate is re-checked.
/// A single lost reply is not enough: the bridge already retries internally.
const GATE_RECHECK_AFTER: u32 = 3;

/// Publishes a "still failing" line every this many attempts, so a missing ME
/// does not flood the journal at 1 Hz.
const LOG_EVERY: u32 = 60;

/// One reading per sensor in the plan, in plan order.
///
/// `None` means the sensor must present itself as unavailable: no reply, host
/// off, empty socket, unreadable DIMM, or a CPU margin whose `Tjmax` is not
/// known yet.
pub fn apply(
    sensors: &[SensorSpec],
    reading: Option<&TempReading>,
    limits: &HashMap<u8, CpuLimits>,
) -> Vec<Option<f64>> {
    sensors
        .iter()
        .map(|sensor| match sensor.kind {
            SensorKind::Cpu { index } => match reading?.cpu(index)? {
                CpuReading::Absent => None,
                CpuReading::MarginBelowTcc(margin) => limits
                    .get(&index)
                    .map(|limits| limits.temperature_c(margin)),
            },
            SensorKind::Dimm { address } => match reading?.dimm(address)? {
                DimmReading::Celsius(celsius) => Some(f64::from(celsius)),
                DimmReading::Absent | DimmReading::Unavailable => None,
            },
        })
        .collect()
}

pub struct Poller {
    node_manager: NodeManager,
    publisher: Publisher,
    sensors: Vec<SensorSpec>,
    request: TempRequest,
    interval: Duration,
}

impl Poller {
    pub fn new(
        node_manager: NodeManager,
        publisher: Publisher,
        config: &Config,
        request: TempRequest,
    ) -> Self {
        Self {
            node_manager,
            publisher,
            sensors: config.sensors.clone(),
            request,
            interval: Duration::from_millis(config.poll_interval_ms),
        }
    }

    /// Polls until the process is asked to stop. Only a D-Bus failure of the
    /// daemon's own objects ends the loop; every ME failure is a sensor state.
    pub async fn run(&mut self) -> Result<()> {
        let mut ticker = interval(self.interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

        let mut gated = false;
        let mut gate_failures = 0u32;
        let mut poll_failures = 0u32;
        let mut busy_failures = 0u32;
        let mut host_ready = false;
        let mut limits: HashMap<u8, CpuLimits> = HashMap::new();

        loop {
            ticker.tick().await;

            if !gated {
                match self.node_manager.capabilities().await {
                    Ok(capabilities) => {
                        gated = true;
                        gate_failures = 0;
                        match capabilities.version {
                            Some(version) => eprintln!(
                                "oem-daemon: ME firmware {version}, PECI proxy enabled \
                                 (DEh proxy byte 0x{:02x})",
                                capabilities.proxy_byte
                            ),
                            None => eprintln!(
                                "oem-daemon: PECI proxy enabled \
                                 (DEh proxy byte 0x{:02x})",
                                capabilities.proxy_byte
                            ),
                        }
                    }
                    Err(err) => {
                        gate_failures += 1;
                        if gate_failures == 1 || gate_failures % LOG_EVERY == 0 {
                            eprintln!(
                                "oem-daemon: cannot use the ME PECI proxy \
                                 (attempt {gate_failures}): {err}"
                            );
                        }
                        self.publish_unavailable().await?;
                        continue;
                    }
                }
            }

            match self.node_manager.temperatures(&self.request).await {
                Ok(reading) => {
                    if poll_failures > 0 {
                        poll_failures = 0;
                    }
                    if busy_failures > 0 {
                        eprintln!(
                            "oem-daemon: the ME is answering 4Bh again after {busy_failures} \
                             busy reply/replies"
                        );
                        busy_failures = 0;
                    }
                    if !host_ready {
                        host_ready = true;
                        limits.clear();
                        eprintln!("oem-daemon: host is in S0/S1, temperature polling active");
                    }

                    self.learn_limits(&reading, &mut limits).await;
                    let readings = apply(&self.sensors, Some(&reading), &limits);
                    for (index, reading) in readings.iter().enumerate() {
                        self.publisher.set(index, *reading).await?;
                    }
                }
                Err(MeError::HostNotReady) => {
                    if host_ready {
                        host_ready = false;
                        limits.clear();
                        eprintln!(
                            "oem-daemon: host left S0/S1, temperatures unavailable \
                             until it returns"
                        );
                    }
                    self.publish_unavailable().await?;
                }
                Err(err) => {
                    // A completion code is the ME answering; `0xC0` ("node
                    // busy") is what it returns while the host is POSTing.
                    // Only a missing or undecodable answer counts toward
                    // re-checking the capability gate.
                    let lost = matches!(err, MeError::Transport(_) | MeError::Protocol(_));
                    if lost {
                        poll_failures += 1;
                        if poll_failures == 1 || poll_failures % LOG_EVERY == 0 {
                            eprintln!("oem-daemon: 4Bh failed (attempt {poll_failures}): {err}");
                        }
                    } else {
                        busy_failures += 1;
                        if busy_failures == 1 || busy_failures % LOG_EVERY == 0 {
                            eprintln!("oem-daemon: the ME is not serving 4Bh yet: {err}");
                        }
                    }
                    self.publish_unavailable().await?;
                    if lost && poll_failures >= GATE_RECHECK_AFTER {
                        eprintln!(
                            "oem-daemon: {poll_failures} consecutive lost replies, \
                             re-checking the ME capability gate"
                        );
                        gated = false;
                        gate_failures = 0;
                        host_ready = false;
                        limits.clear();
                        poll_failures = 0;
                    }
                }
            }
        }
    }

    /// Reads `46h` for every CPU that answered with a margin but whose
    /// `Tjmax` is not known yet. Normally once per host power-on.
    async fn learn_limits(&self, reading: &TempReading, limits: &mut HashMap<u8, CpuLimits>) {
        for cpu in &self.request.cpus {
            let present = matches!(reading.cpu(*cpu), Some(CpuReading::MarginBelowTcc(_)));
            if !present || limits.contains_key(cpu) {
                continue;
            }
            match self.node_manager.cpu_limits(*cpu).await {
                Ok(cpu_limits) => {
                    eprintln!(
                        "oem-daemon: CPU{cpu} Tjmax {} C, TCC offset {} C, \
                         throttling target {} C",
                        cpu_limits.tjmax_c,
                        cpu_limits.tcc_offset_c,
                        cpu_limits.throttle_target_c()
                    );
                    limits.insert(*cpu, cpu_limits);
                }
                Err(err) => {
                    eprintln!("oem-daemon: 46h failed for CPU{cpu}: {err}");
                }
            }
        }
    }

    async fn publish_unavailable(&self) -> Result<()> {
        for index in 0..self.publisher.len() {
            self.publisher.set(index, None).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nm::{DimmAddress, TempRequest};

    fn cpu_name(index: u8) -> SensorSpec {
        SensorSpec {
            name: format!("CPU{index}_Temp"),
            kind: SensorKind::Cpu { index },
        }
    }

    fn dimm_spec(channel: u8, dimm: u8) -> SensorSpec {
        SensorSpec {
            name: format!("DIMM_C{channel}D{dimm}_Temp"),
            kind: SensorKind::Dimm {
                address: DimmAddress {
                    cpu: 0,
                    channel,
                    dimm,
                },
            },
        }
    }

    fn request(sensors: &[SensorSpec]) -> TempRequest {
        let cpus = sensors.iter().filter_map(|s| match s.kind {
            SensorKind::Cpu { index } => Some(index),
            _ => None,
        });
        let dimms = sensors.iter().filter_map(|s| match s.kind {
            SensorKind::Dimm { address } => Some(address),
            _ => None,
        });
        TempRequest::new(cpus, dimms).unwrap()
    }

    #[test]
    fn no_reply_means_every_sensor_is_unavailable() {
        let sensors = [cpu_name(0), dimm_spec(3, 0)];
        let readings = apply(&sensors, None, &HashMap::new());
        assert_eq!(readings, vec![None, None]);
    }

    #[test]
    fn the_cpu_value_is_derived_from_tjmax_and_the_dimm_is_absolute() {
        let sensors = [cpu_name(0), dimm_spec(3, 0)];
        let request = request(&sensors);
        // the two-row capture from the research document
        let reading =
            crate::nm::decode_temperature(&request, &[0x57, 0x01, 0x00, 0x32, 0x1f]).unwrap();
        let mut limits = HashMap::new();
        limits.insert(
            0,
            CpuLimits {
                tjmax_c: 93,
                tcc_offset_c: 10,
            },
        );
        // 93 - 50 = 43 C for the margin, 31 C as reported for the DIMM
        assert_eq!(
            apply(&sensors, Some(&reading), &limits),
            vec![Some(43.0), Some(31.0)]
        );
    }

    #[test]
    fn a_margin_without_tjmax_is_not_published() {
        let sensors = [cpu_name(0)];
        let request = request(&sensors);
        let reading = crate::nm::decode_temperature(&request, &[0x57, 0x01, 0x00, 0x32]).unwrap();
        assert_eq!(apply(&sensors, Some(&reading), &HashMap::new()), vec![None]);
    }

    #[test]
    fn absent_and_unreadable_items_are_unavailable() {
        let sensors = [cpu_name(0), cpu_name(1), dimm_spec(3, 0), dimm_spec(3, 1)];
        let request = request(&sensors);
        let reading =
            crate::nm::decode_temperature(&request, &[0x57, 0x01, 0x00, 0x32, 0xff, 0x1e, 0xfd])
                .unwrap();
        let mut limits = HashMap::new();
        limits.insert(
            0,
            CpuLimits {
                tjmax_c: 93,
                tcc_offset_c: 10,
            },
        );
        assert_eq!(
            apply(&sensors, Some(&reading), &limits),
            vec![Some(43.0), None, Some(30.0), None]
        );
    }

    #[test]
    fn a_sensor_outside_the_reply_is_unavailable() {
        // A plan misalignment must degrade to "unavailable", never to a
        // plausible-looking number.
        let sensors = [cpu_name(0), dimm_spec(3, 0)];
        let request = request(&[cpu_name(0)]);
        let reading = crate::nm::decode_temperature(&request, &[0x57, 0x01, 0x00, 0x32]).unwrap();
        let readings = apply(&sensors, Some(&reading), &HashMap::new());
        assert_eq!(readings, vec![None, None]);
    }
}
