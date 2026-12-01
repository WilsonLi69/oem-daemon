//! Intel Node Manager 2.0 IPMI OEM PECI proxy commands.
//!
//! Everything here is pure: it turns a sensor plan into request bytes and
//! reply bytes into readings, and is tested against the captures taken on this
//! board (see `docs/research/26-me-node-manager-temperature.md` in the
//! `openbmc_private` monorepo). The transport lives in [`crate::ipmb`].
//!
//! Three commands are used:
//!
//! | Command | Purpose |
//! | :--- | :--- |
//! | `DEh` | firmware capabilities; gates the poller on the PECI proxy |
//! | `4Bh` | CPU margin below TCC activation plus absolute DIMM temperatures |
//! | `46h` | MSR read; supplies `Tjmax` and the TCC activation offset |

use std::fmt;

/// NetFn of the Intel Node Manager / IPMI OEM group.
pub const NETFN: u8 = 0x2e;

/// Intel manufacturer ID `0x000157`, little-endian. The ME prefixes every
/// response with it and expects it in every request.
pub const INTEL_IANA: [u8; 3] = [0x57, 0x01, 0x00];

pub const CMD_GET_FW_CAPABILITIES: u8 = 0xde;
pub const CMD_GET_TEMPERATURE: u8 = 0x4b;
pub const CMD_MSR_READ: u8 = 0x46;

pub const CC_SUCCESS: u8 = 0x00;
/// The host is not in S0/S1, so no PECI client can be reached. This is the
/// "host is off" signal, not an error.
pub const CC_HOST_NOT_READY: u8 = 0xd5;

/// IA32_TEMPERATURE_TARGET on this platform: `Tjmax` and the TCC activation
/// offset live in this MSR.
pub const MSR_TEMPERATURE_TARGET: u16 = 0x01a2;

/// Per-byte sentinels in a `4Bh` reply.
pub const CPU_ABSENT: u8 = 0xff;
pub const DIMM_ABSENT: u8 = 0xff;
pub const DIMM_UNAVAILABLE: u8 = 0xfd;
/// Highest DIMM byte the specification calls an absolute temperature.
pub const DIMM_MAX_TEMPERATURE: u8 = 0xef;

/// A malformed or unsupported command or reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolError {
    /// The reply does not carry the Intel IANA echo, so it cannot be trusted.
    EchoMissing,
    /// The reply is not the length the request implies.
    LengthMismatch { expected: usize, actual: usize },
    /// A field of the reply is outside the documented range.
    Malformed(&'static str),
    /// A CPU, channel or DIMM index does not fit the command.
    InvalidAddress(&'static str),
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EchoMissing => write!(f, "reply is missing the Intel IANA echo"),
            Self::LengthMismatch { expected, actual } => {
                write!(f, "reply has {actual} bytes, expected {expected}")
            }
            Self::Malformed(what) => write!(f, "reply is malformed: {what}"),
            Self::InvalidAddress(what) => write!(f, "invalid address: {what}"),
        }
    }
}

impl std::error::Error for ProtocolError {}

/// One DIMM slot as the ME numbers it: socket, channel and DIMM index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DimmAddress {
    pub cpu: u8,
    pub channel: u8,
    pub dimm: u8,
}

impl DimmAddress {
    /// Bit position inside the 16-bit per-CPU mask (`NM 2.0` §2.9).
    pub fn bit(&self) -> u8 {
        self.channel * 4 + self.dimm
    }
}

/// What to ask `4Bh` for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TempRequest {
    /// CPU indexes in ascending order, deduplicated.
    pub cpus: Vec<u8>,
    /// DIMM addresses ordered by CPU and then by mask bit.
    pub dimms: Vec<DimmAddress>,
}

impl TempRequest {
    pub fn new(
        cpus: impl IntoIterator<Item = u8>,
        dimms: impl IntoIterator<Item = DimmAddress>,
    ) -> Result<Self, ProtocolError> {
        let mut cpus: Vec<u8> = cpus.into_iter().collect();
        for cpu in &cpus {
            if *cpu > 3 {
                return Err(ProtocolError::InvalidAddress("CPU index must be 0..=3"));
            }
        }
        cpus.sort_unstable();
        cpus.dedup();

        let mut dimms: Vec<DimmAddress> = dimms.into_iter().collect();
        for dimm in &dimms {
            if dimm.cpu > 3 {
                return Err(ProtocolError::InvalidAddress("CPU index must be 0..=3"));
            }
            if dimm.channel > 3 {
                return Err(ProtocolError::InvalidAddress("channel must be 0..=3"));
            }
            if dimm.dimm > 3 {
                return Err(ProtocolError::InvalidAddress("DIMM index must be 0..=3"));
            }
        }
        dimms.sort_unstable();
        dimms.dedup();

        Ok(Self { cpus, dimms })
    }

    /// Number of bytes the reply carries after the IANA echo.
    pub fn reading_count(&self) -> usize {
        self.cpus.len() + self.dimms.len()
    }

    /// Full `4Bh` data payload, IANA included.
    ///
    /// The whole nine bytes after the IANA are sent even when only one CPU and
    /// no DIMMs are wanted: the ME rejects a shorter payload with `0xC7`.
    pub fn encode(&self) -> Vec<u8> {
        let mut payload = Vec::with_capacity(3 + 1 + 4 * 2);
        payload.extend_from_slice(&INTEL_IANA);

        let mut cpu_bitmap = 0u8;
        for cpu in &self.cpus {
            cpu_bitmap |= 1 << cpu;
        }
        payload.push(cpu_bitmap);

        for cpu in 0..4u8 {
            let mut mask = 0u16;
            for dimm in self.dimms.iter().filter(|dimm| dimm.cpu == cpu) {
                mask |= 1 << dimm.bit();
            }
            payload.extend_from_slice(&mask.to_le_bytes());
        }

        payload
    }
}

/// Per-CPU answer from `4Bh`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuReading {
    /// Degrees Celsius below TCC activation. Meaningless without `Tjmax`.
    MarginBelowTcc(u8),
    /// No CPU in that socket.
    Absent,
}

/// Per-DIMM answer from `4Bh`; already an absolute temperature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DimmReading {
    Celsius(u8),
    Absent,
    Unavailable,
}

/// Decoded `4Bh` reply, addressed rather than positional.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TempReading {
    pub cpus: Vec<(u8, CpuReading)>,
    pub dimms: Vec<(DimmAddress, DimmReading)>,
}

impl TempReading {
    pub fn cpu(&self, index: u8) -> Option<CpuReading> {
        self.cpus
            .iter()
            .find_map(|(cpu, reading)| (*cpu == index).then_some(*reading))
    }

    pub fn dimm(&self, address: DimmAddress) -> Option<DimmReading> {
        self.dimms
            .iter()
            .find_map(|(dimm, reading)| (*dimm == address).then_some(*reading))
    }
}

/// `Tjmax` and the TCC activation offset of one CPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuLimits {
    pub tjmax_c: u8,
    pub tcc_offset_c: u8,
}

impl CpuLimits {
    /// Die temperature at which the CPU starts throttling: `Tjmax - offset`.
    pub fn throttle_target_c(self) -> u8 {
        self.tjmax_c.saturating_sub(self.tcc_offset_c)
    }

    /// Turns a `4Bh` margin byte into a die temperature.
    pub fn temperature_c(self, margin: u8) -> f64 {
        f64::from(self.tjmax_c) - f64::from(margin)
    }
}

/// ME firmware version from a `DEh` reply, for the startup log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MeVersion {
    pub major: u8,
    pub minor: u8,
    pub build: u8,
    pub patch: u8,
}

impl fmt::Display for MeVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}.{}.{}.{}",
            self.major, self.minor, self.build, self.patch
        )
    }
}

/// Strips the Intel IANA echo from a reply.
pub fn strip_intel_echo(response: &[u8]) -> Result<&[u8], ProtocolError> {
    if response.len() < INTEL_IANA.len() || response[..3] != INTEL_IANA {
        return Err(ProtocolError::EchoMissing);
    }
    Ok(&response[3..])
}

/// `DEh` request payload.
pub fn encode_get_fw_capabilities() -> Vec<u8> {
    let mut payload = Vec::with_capacity(11);
    payload.extend_from_slice(&INTEL_IANA);
    payload.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]); // reserved
    payload.push(0x02); // IPMI 2.0
    payload.extend_from_slice(&[0x20, 0x00]); // max message size
    payload.push(0x3f); // BMC proxy bitmap
    payload
}

/// True when the `DEh` reply says the PECI proxy is supported **and** enabled
/// (proxy bits `01b`/`11b` in NM 2.0 terms, `11b` required here).
///
/// The proxy byte sits at index 8 after the IANA echo and encodes four
/// two-bit fields; PECI is the lowest pair (`0b11` = supported and enabled).
pub fn peci_proxy_supported_and_enabled(payload_after_echo: &[u8]) -> bool {
    payload_after_echo
        .get(8)
        .is_some_and(|proxy| proxy & 0x03 == 0x03)
}

/// Parses the ME firmware version from a `DEh` reply, if it is long enough.
pub fn decode_fw_version(payload_after_echo: &[u8]) -> Option<MeVersion> {
    let bytes = payload_after_echo.get(0..4)?;
    Some(MeVersion {
        major: bytes[0],
        minor: bytes[1],
        build: bytes[2],
        patch: bytes[3],
    })
}

/// Decodes a `4Bh` reply. `response` is the full reply data, IANA included.
///
/// The reply carries exactly one byte per requested CPU (in CPU order) and
/// then one byte per requested DIMM bit (in mask order). A different length
/// means the framing is not what the request implies, so it is rejected rather
/// than guessed at.
pub fn decode_temperature(
    request: &TempRequest,
    response: &[u8],
) -> Result<TempReading, ProtocolError> {
    let payload = strip_intel_echo(response)?;
    let expected = request.reading_count();
    if payload.len() != expected {
        return Err(ProtocolError::LengthMismatch {
            expected,
            actual: payload.len(),
        });
    }

    let mut offset = 0;
    let mut cpus = Vec::with_capacity(request.cpus.len());
    for cpu in &request.cpus {
        let byte = payload[offset];
        offset += 1;
        let reading = match byte {
            CPU_ABSENT => CpuReading::Absent,
            0x00..=0xfe => CpuReading::MarginBelowTcc(byte),
        };
        cpus.push((*cpu, reading));
    }

    let mut dimms = Vec::with_capacity(request.dimms.len());
    for address in &request.dimms {
        let byte = payload[offset];
        offset += 1;
        let reading = match byte {
            DIMM_ABSENT => DimmReading::Absent,
            DIMM_UNAVAILABLE => DimmReading::Unavailable,
            0x00..=DIMM_MAX_TEMPERATURE => DimmReading::Celsius(byte),
            _ => {
                return Err(ProtocolError::Malformed(
                    "DIMM byte is outside the documented range",
                ))
            }
        };
        dimms.push((*address, reading));
    }

    Ok(TempReading { cpus, dimms })
}

/// `46h` request payload: read the four bytes of MSR `0x1A2` on `cpu`.
pub fn encode_msr_read(cpu: u8) -> Result<Vec<u8>, ProtocolError> {
    if cpu > 3 {
        return Err(ProtocolError::InvalidAddress("CPU index must be 0..=3"));
    }
    let mut payload = Vec::with_capacity(8);
    payload.extend_from_slice(&INTEL_IANA);
    payload.push(cpu); // CPU
    payload.push(0x00); // thread
    payload.extend_from_slice(&MSR_TEMPERATURE_TARGET.to_le_bytes());
    payload.push(0x04); // read length
    Ok(payload)
}

/// Decodes a `46h` reply into `Tjmax` and the TCC activation offset.
///
/// The ME answers a four-byte read with eight bytes (`4Bh`-style padding), so
/// only the first four are decoded.
pub fn decode_msr_1a2(response: &[u8]) -> Result<CpuLimits, ProtocolError> {
    let payload = strip_intel_echo(response)?;
    if payload.len() < 4 {
        return Err(ProtocolError::LengthMismatch {
            expected: 4,
            actual: payload.len(),
        });
    }

    let msr = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let tjmax_c = ((msr >> 16) & 0xff) as u8;
    let tcc_offset_c = ((msr >> 8) & 0xff) as u8;

    if tjmax_c == 0 {
        return Err(ProtocolError::Malformed("Tjmax is zero"));
    }
    if tcc_offset_c >= tjmax_c {
        return Err(ProtocolError::Malformed("TCC offset is not below Tjmax"));
    }

    Ok(CpuLimits {
        tjmax_c,
        tcc_offset_c,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_are_little_endian() {
        let request = TempRequest::new(
            [0],
            [DimmAddress {
                cpu: 0,
                channel: 3,
                dimm: 0,
            }],
        )
        .unwrap();
        // bit 12 of CPU0's mask
        assert_eq!(
            request.encode(),
            vec![0x57, 0x01, 0x00, 0x01, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]
        );
    }

    #[test]
    fn duplicate_addresses_are_collapsed() {
        let dimm = DimmAddress {
            cpu: 0,
            channel: 1,
            dimm: 2,
        };
        let request = TempRequest::new([0, 0], [dimm, dimm]).unwrap();
        assert_eq!(request.cpus, vec![0]);
        assert_eq!(request.dimms, vec![dimm]);
        assert_eq!(request.reading_count(), 2);
    }

    #[test]
    fn out_of_range_addresses_are_rejected() {
        assert!(TempRequest::new([4], []).is_err());
        assert!(TempRequest::new(
            [0],
            [DimmAddress {
                cpu: 0,
                channel: 4,
                dimm: 0
            }]
        )
        .is_err());
        assert!(encode_msr_read(4).is_err());
    }

    #[test]
    fn unknown_dimm_sentinel_is_rejected() {
        let request = TempRequest::new(
            [0],
            [DimmAddress {
                cpu: 0,
                channel: 0,
                dimm: 0,
            }],
        )
        .unwrap();
        let err = decode_temperature(&request, &[0x57, 0x01, 0x00, 0x30, 0xf0]).unwrap_err();
        assert_eq!(
            err,
            ProtocolError::Malformed("DIMM byte is outside the documented range")
        );
    }

    #[test]
    fn msr_requires_the_echo() {
        assert_eq!(
            decode_msr_1a2(&[0x00, 0x0a, 0x5d, 0x80]).unwrap_err(),
            ProtocolError::EchoMissing
        );
    }
}
