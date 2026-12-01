//! Intel ME Node Manager commands at the level this daemon cares about.

use std::fmt;

use anyhow::anyhow;

use crate::ipmb;
use crate::nm;

/// Everything that can go wrong between asking the ME for a number and
/// decoding it.
#[derive(Debug)]
pub enum MeError {
    /// The host is not in S0/S1, so no PECI client exists. Normal when the
    /// host is off; not a fault.
    HostNotReady,
    /// The ME answered with a completion code the daemon does not expect.
    Completion(u8),
    /// `DEh` says the PECI proxy is not supported and enabled. Carries the
    /// proxy byte (0 when the reply was too short to contain one).
    PeciProxyDisabled(u8),
    /// D-Bus, the bridge, or the ME did not answer at all.
    Transport(anyhow::Error),
    /// The reply did not match the Node Manager framing.
    Protocol(nm::ProtocolError),
}

impl fmt::Display for MeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HostNotReady => write!(f, "host is not in S0/S1"),
            Self::Completion(cc) => write!(f, "ME completion code 0x{cc:02x}"),
            Self::PeciProxyDisabled(proxy) => write!(
                f,
                "PECI proxy is not supported and enabled (DEh proxy byte 0x{proxy:02x})"
            ),
            Self::Transport(err) => write!(f, "{err}"),
            Self::Protocol(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for MeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transport(err) => Some(err.as_ref()),
            Self::Protocol(err) => Some(err),
            _ => None,
        }
    }
}

/// What `DEh` told us about the ME.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    pub version: Option<nm::MeVersion>,
    pub proxy_byte: u8,
}

/// Command-level client: encodes a request, sends it, decodes the reply, and
/// turns completion codes into [`MeError`].
pub struct NodeManager {
    client: ipmb::Client,
}

impl NodeManager {
    pub fn new(client: ipmb::Client) -> Self {
        Self { client }
    }

    /// Confirms the PECI proxy is live before any temperature is requested.
    pub async fn capabilities(&self) -> Result<Capabilities, MeError> {
        let payload = nm::encode_get_fw_capabilities();
        let reply = self.call(nm::CMD_GET_FW_CAPABILITIES, &payload).await?;
        let data = nm::strip_intel_echo(&reply.data).map_err(MeError::Protocol)?;
        let proxy_byte = data.get(8).copied().unwrap_or(0);
        if !nm::peci_proxy_supported_and_enabled(data) {
            return Err(MeError::PeciProxyDisabled(proxy_byte));
        }
        Ok(Capabilities {
            version: nm::decode_fw_version(data),
            proxy_byte,
        })
    }

    /// One `4Bh` for every CPU and DIMM in the request.
    pub async fn temperatures(
        &self,
        request: &nm::TempRequest,
    ) -> Result<nm::TempReading, MeError> {
        let reply = self
            .call(nm::CMD_GET_TEMPERATURE, &request.encode())
            .await?;
        nm::decode_temperature(request, &reply.data).map_err(MeError::Protocol)
    }

    /// `Tjmax` and the TCC offset of one CPU, read from MSR `0x1A2`.
    pub async fn cpu_limits(&self, cpu: u8) -> Result<nm::CpuLimits, MeError> {
        let payload = nm::encode_msr_read(cpu).map_err(MeError::Protocol)?;
        let reply = self.call(nm::CMD_MSR_READ, &payload).await?;
        nm::decode_msr_1a2(&reply.data).map_err(MeError::Protocol)
    }

    async fn call(&self, cmd: u8, payload: &[u8]) -> Result<ipmb::Reply, MeError> {
        let reply = self
            .client
            .send(cmd, payload)
            .await
            .map_err(MeError::Transport)?;
        if reply.status != 0 {
            return Err(MeError::Transport(anyhow!("IPMB status {}", reply.status)));
        }
        match reply.cc {
            nm::CC_SUCCESS => Ok(reply),
            nm::CC_HOST_NOT_READY => Err(MeError::HostNotReady),
            other => Err(MeError::Completion(other)),
        }
    }
}
