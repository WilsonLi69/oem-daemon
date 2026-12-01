//! OEM daemon entry point.
//!
//! Publishes standard temperature sensors for the CPUs and DIMMs the Intel ME
//! can see, and nothing else. See `README.md` for the contract and
//! `docs/roadmap.md` §3.8 in the `openbmc_private` monorepo for why this is the
//! first slice of one daemon rather than an extension of `psu-nm-proxy`.

use std::path::PathBuf;

use anyhow::{anyhow, Context, Result};

use oem_daemon::config::Config;
use oem_daemon::ipmb;
use oem_daemon::me::NodeManager;
use oem_daemon::poller::Poller;
use oem_daemon::sensors::{describe, Publisher};
use oem_daemon::{DEFAULT_CONFIG_PATH, SENSOR_ROOT, SERVICE_NAME};

const USAGE: &str = "\
Usage: oem-daemon [--config <PATH>]

Options:
      --config <PATH>  Declarative sensor plan [default: /etc/oem-daemon/config.json]
  -h, --help           Print this help
";

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let Some(config_path) = parse_args()? else {
        print!("{USAGE}");
        return Ok(());
    };
    run(config_path).await
}

/// Parses the command line. `Ok(None)` means help was requested.
fn parse_args() -> Result<Option<PathBuf>> {
    let mut args = std::env::args().skip(1);
    let mut config_path = PathBuf::from(DEFAULT_CONFIG_PATH);

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(None),
            "--config" => {
                config_path = args
                    .next()
                    .ok_or_else(|| anyhow!("--config requires a path"))?
                    .into();
            }
            other => return Err(anyhow!("unexpected argument: {other}\n\n{USAGE}")),
        }
    }

    Ok(Some(config_path))
}

async fn run(config_path: PathBuf) -> Result<()> {
    let config = Config::load(&config_path)?;
    let request = config.temp_request()?;

    eprintln!(
        "oem-daemon: config {} pollIntervalMs={} chassis={}",
        config_path.display(),
        config.poll_interval_ms,
        config.chassis_path
    );
    for spec in &config.sensors {
        eprintln!(
            "oem-daemon: publishing {} (warn {} C, crit {} C, hysteresis {} C)",
            describe(spec),
            spec.limits.warning_high,
            spec.limits.critical_high,
            spec.limits.hysteresis
        );
    }

    let connection = zbus::connection::Builder::system()?
        .name(SERVICE_NAME)?
        .build()
        .await
        .context("cannot request the system bus name")?;

    let publisher = Publisher::publish(&connection, &config).await?;

    // Advertise the temperature subtree so the object mapper and Redfish can
    // enumerate it. zbus signals InterfacesAdded for the objects published
    // above when the manager appears.
    connection
        .object_server()
        .at(SENSOR_ROOT, zbus::fdo::ObjectManager)
        .await
        .with_context(|| format!("cannot serve an object manager at {SENSOR_ROOT}"))?;

    let client = ipmb::Client::new(&connection)
        .await
        .context("cannot create the IPMB client")?;
    let mut poller = Poller::new(NodeManager::new(client), publisher, &config, request);

    eprintln!("oem-daemon: running as {SERVICE_NAME}");
    poller.run().await
}
