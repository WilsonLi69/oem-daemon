//! D-Bus client for the IPMB bridge's `org.openbmc.Ipmb.sendRequest`.
//!
//! `ipmb.service` exposes one generic method; every Intel ME command goes
//! through it as `sendRequest(channel=1, netfn=0x2e, lun=0, cmd, data)`. The
//! bridge matches replies on the IPMB sequence number, so this client can run
//! next to `psu-nm-proxy` without coordinating with it.

use std::time::Duration;

use anyhow::{anyhow, Result};

use crate::nm;

pub const SERVICE: &str = "xyz.openbmc_project.Ipmi.Channel.Ipmb";
pub const PATH: &str = "/xyz/openbmc_project/Ipmi/Channel/Ipmb";
pub const INTERFACE: &str = "org.openbmc.Ipmb";

/// Channel 1 selects the Intel ME; channel 0 would be the BMC's own IPMB.
pub const CHANNEL_ME: u8 = 0x01;
pub const LUN: u8 = 0x00;

/// The bridge retries a lost ME reply for about 1.5 s (250 ms, six tries);
/// two seconds leaves room for that budget without blocking the poll loop.
const CALL_TIMEOUT: Duration = Duration::from_secs(2);

#[zbus::proxy(
    interface = "org.openbmc.Ipmb",
    default_service = "xyz.openbmc_project.Ipmi.Channel.Ipmb",
    default_path = "/xyz/openbmc_project/Ipmi/Channel/Ipmb"
)]
trait Ipmb {
    /// Returns `(status, response netfn, response lun, response cmd,
    /// completion code, data)`. A non-zero `status` is a transport failure
    /// (timeout, absent ME); a non-zero completion code is the ME's answer.
    ///
    /// The method is literally `sendRequest`; zbus would otherwise rename the
    /// Rust snake_case name to `SendRequest`.
    #[zbus(name = "sendRequest")]
    fn send_request(
        &self,
        channel: u8,
        netfn: u8,
        lun: u8,
        cmd: u8,
        data: &[u8],
    ) -> zbus::Result<(i32, u8, u8, u8, u8, Vec<u8>)>;
}

/// One reply from the bridge, unfiltered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub status: i32,
    pub netfn: u8,
    pub lun: u8,
    pub cmd: u8,
    pub cc: u8,
    /// Reply data, including the Intel IANA echo the ME prefixes.
    pub data: Vec<u8>,
}

/// Thin wrapper that fixes the channel, NetFn and LUN used by every command.
pub struct Client {
    proxy: IpmbProxy<'static>,
}

impl Client {
    pub async fn new(conn: &zbus::Connection) -> Result<Self> {
        let proxy = IpmbProxy::new(conn).await?;
        Ok(Self { proxy })
    }

    /// Sends one Node Manager command and returns the raw reply.
    ///
    /// D-Bus and timeout failures are errors here; completion codes are not,
    /// because `0xD5` (host not in S0/S1) is a normal state the caller has to
    /// distinguish from a fault.
    pub async fn send(&self, cmd: u8, data: &[u8]) -> Result<Reply> {
        let call = self
            .proxy
            .send_request(CHANNEL_ME, nm::NETFN, LUN, cmd, data);
        let (status, netfn, lun, reply_cmd, cc, response) =
            tokio::time::timeout(CALL_TIMEOUT, call)
                .await
                .map_err(|_| anyhow!("IPMB request timed out after {CALL_TIMEOUT:?}"))??;
        Ok(Reply {
            status,
            netfn,
            lun,
            cmd: reply_cmd,
            cc,
            data: response,
        })
    }
}
