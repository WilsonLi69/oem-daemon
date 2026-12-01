# oem-daemon

The first slice of the OpenBMC OEM daemon: it publishes **CPU and DIMM
temperatures from the Intel ME Node Manager** as standard D-Bus temperature
sensors.

| Item | Value |
| :--- | :--- |
| D-Bus name | `xyz.openbmc_project.OemDaemon` |
| Sensor objects | `/xyz/openbmc_project/sensors/temperature/<Name>` |
| Interfaces | `xyz.openbmc_project.Sensor.Value`, `...State.Decorator.Availability`, `...Association.Definitions` |
| Transport | `org.openbmc.Ipmb.sendRequest`, channel 1, NetFn `0x2e` |
| ME commands | `DEh` (capability gate), `4Bh` (temperatures), `46h` (Tjmax) |

It owns exactly this and nothing else. PSU telemetry stays in `psu-nm-proxy`
until the port ticket; this daemon never issues `D9h`/`D7h`/`D8h`.

## What it does

Once a second it asks `4Bh` for the die-temperature margin of each configured
CPU and the absolute temperature of each configured DIMM. While the host is off
the ME answers `0xD5` instead and the sensors stay unavailable — that is also
how the daemon notices the host powering on, so there is no separate
power-state source.

1. A CPU byte is **degrees below TCC activation**, not a temperature. The
   daemon reads `46h` (MSR `0x1A2`) once per host power-on to learn `Tjmax`
   and the TCC offset, and publishes `Tjmax - margin`.
2. A DIMM byte is already an absolute temperature and is published as-is.
3. `46h` is re-read on every power-on and forgotten when the host goes down,
   because `Tjmax` belongs to the part in the socket.

Before any temperature is requested the daemon checks `DEh` and refuses to
poll unless the PECI proxy reports **supported and enabled** (`0b11`). It
re-checks after three consecutive transport failures.

## D-Bus contract

Each sensor is one object with three interfaces, the same shape
`psu-nm-proxy` publishes, so Redfish and the web UI see it without changes:

```sh
busctl introspect xyz.openbmc_project.OemDaemon \
    /xyz/openbmc_project/sensors/temperature/CPU0_Temp

busctl get-property xyz.openbmc_project.OemDaemon \
    /xyz/openbmc_project/sensors/temperature/CPU0_Temp \
    xyz.openbmc_project.Sensor.Value Value

busctl get-property xyz.openbmc_project.OemDaemon \
    /xyz/openbmc_project/sensors/temperature/CPU0_Temp \
    xyz.openbmc_project.State.Decorator.Availability Available
```

`Value` is NaN and `Available` is `false` whenever there is no trustworthy
reading. Nothing is ever published as zero to stand in for "unknown":
| Condition | ME signal | Presented as |
| :--- | :--- | :--- |
| host in S0/S1 | `cc=0x00` | reading |
| host off / not posting | `cc=0xD5` | NaN, `Available=false` |
| CPU socket empty | CPU byte `0xFF` | NaN, `Available=false` |
| DIMM slot empty | DIMM byte `0xFF` | NaN, `Available=false` |
| DIMM not readable | DIMM byte `0xFD` | NaN, `Available=false` |
| ME absent, bridge timeout, D-Bus error | transport failure | NaN, `Available=false` |
| `Tjmax` not read yet | — | NaN, `Available=false` |

### A note on `org.freedesktop.DBus.Properties`

Each sensor object replaces zbus' built-in `Properties` interface with a small
one in `src/sensors.rs`. zbus rejects `GetAll("")` ("Invalid interface name"),
while bmcweb renders a sensor by asking for exactly that, relying on the
convention that an empty interface name returns every property on the object.
sd-bus and sdbusplus implement the convention; zbus does not. Without the
replacement the sensor is listed in the Redfish collection but every read of it
returns `InternalError`. Introspection is unchanged, including the
`PropertiesChanged` declaration.

## Configuration

The plan is installed by the layer at `/etc/oem-daemon/config.json`
(ADR-0002: board configuration lives in `meta-custom`, not here):

```json
{
  "pollIntervalMs": 1000,
  "chassisPath": "/xyz/openbmc_project/inventory/system/board/custom_board",
  "cpus": [{ "index": 0, "name": "CPU0_Temp" }],
  "dimms": [{ "cpu": 0, "channel": 3, "dimm": 0, "name": "DIMM_C3D0_Temp" }]
}
```

- `cpus[].index` is the ME's CPU number (`0..=3`), not a socket label.
- `dimms[]` lists only populated slots. Requesting unpopulated DIMM bits is
  what makes a `4Bh` expensive (21 ms instead of 9 ms), so the plan is
  explicit rather than "ask for all 64 bits and see".
- `channel`/`dimm` are the ME's own numbering: bit `channel*4 + dimm` of the
  per-CPU 16-bit mask. On the bench board the one module sits at channel 3 /
  DIMM 0, hence `DIMM_C3D0_Temp`.
- Names become the last element of the object path, so they must be ASCII
  letters, digits or `_`. Unknown keys and out-of-range values are startup
  errors, not silently ignored.

Run with `--config <path>` to use another file; `--help` prints usage.

## Build and test

Targets Rust 1.84 (the OpenBMC Yocto toolchain) and edition 2021.
`Cargo.lock` is part of the repository and pins the dependency versions whose
MSRV is at most 1.84; do not `cargo update` without re-checking that.

```sh
cargo build --release
cargo test
./run-ci        # fmt + clippy -D warnings + tests
```

The decoder tests in `tests/captures.rs` replay the raw byte captures recorded
in `docs/research/26-me-node-manager-temperature.md` of the
`openbmc_private` monorepo — the request/response pairs the ME actually
produced on this board.

## Layout

```
src/nm.rs       Node Manager encoding/decoding (pure, tested against captures)
src/me.rs       command-level client: completion codes -> typed errors
src/ipmb.rs     org.openbmc.Ipmb.sendRequest client
src/config.rs   declarative sensor plan and validation
src/sensors.rs  D-Bus sensor objects and change-only updates
src/poller.rs   the loop and the reading -> sensor decision
src/main.rs     entry point
tests/captures.rs  hardware captures as regression tests
```
