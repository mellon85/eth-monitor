# eth-monitor

A lightweight Linux daemon that monitors an Ethernet interface's carrier and
link speed via sysfs and automatically triggers auto-negotiation (`SIOCETHTOOL`
/ `ETHTOOL_NWAY_RST`) when the link goes down or drops below a target speed.

## Why

This tool was created because the network would sometimes fail to renegotiate a
1000 Mbit/s connection and get stuck at 100 Mbit/s. `eth-monitor` watches the
link speed in the background and automatically restarts auto-negotiation until
the connection returns to the target speed.

## Features

- **Automatic interface detection**: Picks the wired Ethernet interface
  carrying the default route in `/proc/net/route`, or falls back to the first
  physical wired interface in `/sys/class/net/`.
- **Low-overhead monitoring**: Polls `/sys/class/net/<iface>/carrier` and
  `/sys/class/net/<iface>/speed` on a configurable interval.
- **Direct kernel renegotiation**: Restarts auto-negotiation via `SIOCETHTOOL`
  (`ETHTOOL_NWAY_RST`) without shelling out to external tools.
- **Desktop notifications**: Sends optional D-Bus notifications
  (`org.freedesktop.Notifications`) when the link degrades and when it is
  restored.
- **Systemd ready**: Includes a unit file (`eth-monitor.service`) and
  `Makefile` targets for building, installing, and enabling the service.

## Requirements

- Linux (reads `/sys/class/net/`, `/proc/net/route`, `/proc/self/status`, and
  uses `SIOCETHTOOL`)
- `CAP_NET_ADMIN` capability (run as `root` or grant `cap_net_admin+ep` to the
  binary)
- Rust toolchain (`cargo`, `rustc`) to build from source
- Optional: `x86_64-unknown-linux-musl` target for static builds

## Building

Using the `Makefile`:

```sh
# Release build
make build

# Static musl build (x86_64-unknown-linux-musl)
make build-static

# Run unit tests
make test
```

Or directly with Cargo:

```sh
cargo build --release
cargo test
```

## Installation (systemd)

The `Makefile` installs the binary to `/usr/local/bin/eth-monitor` and the
service unit to `/etc/systemd/system/eth-monitor.service`, runs `restorecon` if
SELinux is present, and enables/starts the service:

```sh
make install
# or for a static musl build:
make install-static
```

To uninstall:

```sh
make uninstall
```

## Usage

```sh
eth-monitor [OPTIONS]
```

### Options

- `--iface <IFACE>`: Network interface to monitor (auto-detected if omitted).
- `--target-speed <TARGET_SPEED>`: Minimum healthy link speed in Mbps
  (default: `1000`).
- `--check-interval <CHECK_INTERVAL>`: Seconds between health checks when
  healthy (default: `5.0`).
- `--retry-wait <RETRY_WAIT>`: Seconds to wait after each renegotiation cycle
  (default: `4.0`).
- `-h`, `--help`: Print help.

### Examples

Monitor the auto-detected Ethernet interface at 1000 Mbps:

```sh
sudo eth-monitor
```

Monitor `enp5s0` with a 2500 Mbps target speed and a 10-second check interval:

```sh
sudo eth-monitor --iface enp5s0 --target-speed 2500 --check-interval 10
```

Run without `sudo` by granting `CAP_NET_ADMIN` to the binary:

```sh
sudo setcap cap_net_admin+ep /usr/local/bin/eth-monitor
eth-monitor
```

## How It Works

1. **Startup**: Resolves the target interface (explicit `--iface` or
   auto-detected wired Ethernet interface) and verifies `CAP_NET_ADMIN` in
   `/proc/self/status`.
2. **Health check**: Considers the link healthy when `carrier == 1` and
   `speed >= target_speed`.
3. **Renegotiation loop**: If the link is down or degraded, logs a warning,
   sends a desktop notification (if a session D-Bus socket is available), and
   repeatedly triggers `ETHTOOL_NWAY_RST` via `SIOCETHTOOL` every `retry_wait`
   seconds until the link recovers or `SIGINT`/`SIGTERM` is received.
