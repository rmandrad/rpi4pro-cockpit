# rpi4pro-cockpit

A live dashboard for the **Banana Pi BPI-R4 Pro 8X** (MediaTek MT7988A): one static binary, one web page, no external
assets. It **replaces [mt7996app](https://github.com/rmandrad/mt7996app)**: all of its Wi-Fi 7 features are here, plus the rest of
the board.

| Tab | Shows |
|---|---|
| **Overview** | what needs attention, WAN / CPU / temperature / memory / offload at a glance, event log |
| **Ports** | every port grouped by the switch it hangs off, the load on each switch's shared 10G uplink, traffic per port, SFP modules (identity, light levels, alarms) |
| **Wi-Fi** | radios and airtime, MLO stations per link, channel / puncturing planner, airtime fairness, band steering, mt76 hardware counters; optional control |
| **System** | traffic by path (PPE, software flow table, normal stack) beside the nftables flowtables and counters, tc queues, classes and filters, the connection list by path, WED, EIP-197, PCIe slots and link speed, storage and flash wear, per-core load, sensors, clocks, USB |

Every tab has a **Now | History** switch. History covers 6 h to 1 year, as averages or with peaks, with the figures of the
period, the busy hours of the week and the volume per day; link and channel changes, health warnings and restarts are marked
on the charts. `#ports/history` in the address opens it directly. Besides what the Now side shows it has:

- per port: how long the link was down, errors and dropped packets
- storage reads and writes, and how full the connection table is
- nftables: **named counters** (traffic) and **rules that count** (packets per minute and traffic). A rule goes by its comment;
  without one by its text, so editing it starts a new series. At most 128 are recorded, named ones first, then rules with a
  comment, and only those that have counted something.
- with `--conn-log`: every finished connection, and the volume per device and destination, see [Connection log](#connection-log)
- tc: dropped packets and backlog of each interface's queue
- Wi-Fi: traffic by band or station, connection times, clients per band, SNR, retries, channel load

The Wi-Fi part is documented in **[docs/wifi.md](docs/wifi.md)**.

> **Status: 0.1, the board part has not yet run on an R4 Pro.** Its readers follow the device tree and driver sources of the
> BPI-Router-Linux 7.3 tree and are tested on fixture files. Run `--check` first on the board (below). What is verified of the
> Wi-Fi part is listed in [docs/wifi.md](docs/wifi.md).

## Screenshots

All taken in `--demo` mode; every device, address and number in them is made up.

### Overview

<p align="center">
  <img src="docs/screenshots/overview.png" alt="Overview, light theme" width="49%">
  <img src="docs/screenshots/overview-dark.png" alt="Overview, dark theme" width="49%">
</p>

History: traffic, load, temperatures, fan and connections:

![Overview, 7 days](docs/screenshots/overview-history.png)

### Ports

![Ports grouped by switch, the traffic of the selected port, its details and the SFP cages](docs/screenshots/ports.png)

History of one port with its link and errors, the SFP light levels and all ports side by side:

![Ports, 24 hours](docs/screenshots/ports-history.png)

### Wi-Fi

Radios with their airtime, client traffic and stations:

![Wi-Fi tab: radios, traffic by band, stations](docs/screenshots/wifi.png)

A station opens into its MLO links and its last 10 minutes:

![An MLO station expanded into its links, with download, upload, signal and SNR charts](docs/screenshots/wifi-station.png)

Channel and puncturing planner:

![Channel planner with puncturing recommendations](docs/screenshots/wifi-planner.png)

Airtime fairness, band steering, Wi-Fi events and the mt76 hardware counters:

![Airtime fairness, band steering, events, hardware counters](docs/screenshots/wifi-airtime-hardware.png)

History by station, with connection times and link quality:

![7 days of traffic by station](docs/screenshots/wifi-history.png)

By band; hovering shows every series at that time:

![7 days of traffic by band with a tooltip](docs/screenshots/wifi-history-band.png)

Channel load per link, the busy hours of the week and the volume per day:

![Channel load, weekly heat map, daily volume](docs/screenshots/wifi-history-patterns.png)

### System

Offload: traffic by path, flowtables, nftables counters, tc queues, WED and crypto engine:

![System tab, offload half](docs/screenshots/system-offload.png)

Every tracked connection, by path (hardware, partly hardware, software flow table, normal stack), busiest first, with a filter. The names need [`--resolve`](#connection-names):

![Connections offloaded to hardware](docs/screenshots/system-connections.png)

Slots, storage, cores, board, sensors and USB:

![System tab, hardware half](docs/screenshots/system-hardware.png)

History: traffic and connections by path, temperatures, CPU, connection table, storage, nftables counters and rules, tc queues:

![System, 7 days](docs/screenshots/system-history.png)

Recorded connections, with [`--conn-log`](#connection-log):

![Recorded connections, 30 days](docs/screenshots/system-connection-log.png)

### On a phone

<p align="center"><img src="docs/screenshots/overview-phone.png" alt="Overview on a phone" width="320"></p>

To retake them after a change to the page, see the head of [docs/demo-history.py](docs/demo-history.py) and
[docs/screenshots.mjs](docs/screenshots.mjs).

## Try it

```sh
cargo run --release -- --demo      # synthetic data; http://127.0.0.1:8996/
```

## Build and install

```sh
rustup target add aarch64-unknown-linux-musl
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=aarch64-linux-gnu-gcc \
  cargo build --release --target aarch64-unknown-linux-musl
scp target/aarch64-unknown-linux-musl/release/rpi4pro-cockpit root@<router>:/usr/local/bin/
ssh root@<router> rpi4pro-cockpit --check
```

`--check` only reads. It lists each source as `OK`, `WARN` (missing) or `FAIL` (a port of the 8X was not recognised),
then runs the [Wi-Fi checks](docs/wifi.md#first-run-on-hardware---check). `--once [--json]` prints one sample.

The router needs `iw`; `nft`, `tc`, `hostapd_cli` and `ip` are used when present.

As a service, with [contrib/rpi4pro-cockpit.service](contrib/rpi4pro-cockpit.service):

```sh
scp contrib/rpi4pro-cockpit.service root@<router>:/etc/systemd/system/
ssh root@<router> 'systemctl daemon-reload && systemctl enable --now rpi4pro-cockpit'
```

It starts last in the boot, after `multi-user.target` (network, nftables, hostapd and the rest), and nothing waits for it.

On OpenWrt use the procd script in [docs/wifi.md](docs/wifi.md#saving-the-history-across-restarts) (`START=99`, also last).

To update, copy the new binary next to the old one and rename it, since a running binary cannot be overwritten:
`mv rpi4pro-cockpit.new rpi4pro-cockpit && systemctl restart rpi4pro-cockpit`.
When building on the machine that runs it, `make && sudo make install` does this and restarts the service if it is
running (`TARGET=aarch64-unknown-linux-musl` for a cross-compiled binary, `PREFIX`/`DESTDIR` as usual).

Run it as root: debugfs (SFP state, Wi-Fi counters), the connection table and the kernel log need it. Without
`--history-file` the history is lost at a restart.

**Security:** the page has no login and shows client addresses, connections and traffic. It listens on
`127.0.0.1:8996` by default; use `ssh -L 8996:127.0.0.1:8996 root@<router>`, or `--listen ADDR:PORT` only on a trusted
network. The board part is strictly read-only. Wi-Fi control stays off unless started with `--allow-control` and a token.

## Moving from mt7996app

Same port (8996), same options, same Wi-Fi API and history format, so the year of history moves over.
Install the binary and the unit file as above, but start the service only after copying the history (a running one would
overwrite the copy at its next save):

```sh
systemctl disable --now mt7996app                      # saves its history on the way out
systemctl stop rpi4pro-cockpit                         # if it was already started
install -d /var/lib/rpi4pro-cockpit
cp /var/lib/mt7996app/history.json /var/lib/rpi4pro-cockpit/   # or wherever --history-file pointed
systemctl enable --now rpi4pro-cockpit
```

- If the old unit had `--allow-control`, `--listen` or other options, add them to the new `ExecStart`.
- The `MT7996APP_*` environment variables still work; `COCKPIT_*` wins when both are set.
- `--once --json` prints the same document with one more key, `board`. `GET /api/board` is new.
- The history now also holds the board, so the file grows to several MB.

## Options

All options of mt7996app plus:

| Option | Meaning |
|---|---|
| `--shunt-mohm R` | Value of the INA226 current shunt, for boards where that chip works (see Known limits). The device tree does not give it, so 10 mΩ is assumed. Compare with a power meter once: `R = 10 x shown watts / real watts`. |
| `--offload-debugfs` | Also read `ppe*/bind` and `wed*/txinfo`. **This changes accounting**: the PPE counters clear when read and the driver takes its flow statistics from the same counters, so conntrack loses the bytes read here. Flow counts do not need it; they come from conntrack's `[HW_OFFLOAD]` flag. |
| `--resolve` | Show names for the "To" side of connections, see [Connection names](#connection-names). Off by default: anyone who can open the page then sees which sites are visited. |
| `--conn-log DIR` | Record every finished connection and the traffic per device in DIR, see [Connection log](#connection-log). Off by default: anyone who can open the page then sees who was connected to what. |

Environment variables are `COCKPIT_LISTEN`, `COCKPIT_BIND`, `COCKPIT_PORT` and `COCKPIT_TOKEN`. The rest is in `--help`.

## Where the numbers come from

CPU, traffic, temperature zone and fan are read every `--interval` (2 s); sources behind I2C or MDIO, the
connection table, PCIe and storage every 10 s, all on a thread of their own so that they cannot delay the Wi-Fi collector.

| Shown | Source |
|---|---|
| Port names | device tree node of each netdev (`switch@16/ports/port@1` = LAN 1), so renamed interfaces still match |
| RJ45 / SFP+, M.2 key-M / key-B | GPIO hogs that the applied overlays leave in `/proc/device-tree` |
| PCIe slot | controller address. Not the PCI domain: `pcie2` is domain 3 and `pcie3` domain 2 |
| SFP state, module, light levels | `debugfs/sfp1`, `sfp2`, ethtool ioctls, hwmon |
| 10G PHY, Wi-Fi, NVMe temperatures | hwmon |
| Connections and traffic by path | `/proc/net/nf_conntrack` (`[HW_OFFLOAD]`, `[OFFLOAD]`); traffic is the growth of its byte counts |
| Flowtables, rule and named counters | `nft -t list ruleset` as text: nft's JSON leaves out the `offload` and `counter` flags |
| Queues, classes, filters | `tc -s -j qdisc show`; classes and filters only of interfaces that have them |
| Driver error counters | `ETHTOOL_GSTATS` |

`debugfs/mtketh` is never touched: even reading a queue there writes a register the driver uses.

### PPE, conntrack and nftables counters

Three counters that are easy to mix up:

- **PPE**: what the hardware forwarded. The driver hands it to the flowtable code.
- **conntrack**: gets those bytes only if the flowtable has `counter`, and counts at all only with
  `net.netfilter.nf_conntrack_acct=1`. *Traffic by path* is built on this, so it needs both:

  ```
  flowtable ft { hook ingress priority 0; devices = { eth1, lan1 }; flags offload; counter; }
  ```
- **tc queues**: offloaded packets skip them as well. A port that sends much more than its queue is mostly offloaded.
- **nftables rules**: offloaded packets skip the chains, so a `forward` rule counts only what the CPU still handles.
  These are shown next to the PPE, never added to it. If the rule with `flow add` keeps a high rate, connections are not being offloaded.

### Connection names

With `--resolve`, names come from systemd-resolved on the router (252 or newer; run as root):

- The name somebody looked up, from its monitor socket (the one behind `resolvectl monitor`) and, at the start, its cache.
- Else the reverse name, looked up for the connections on the page only. For a CDN it says whose server it is, not which
  site: `88.221.87.193` is `a88-221-87-193.deploy.static.akamaitechnologies.com`.

resolved has to answer the clients' lookups. It listens only on the router itself unless told otherwise in
`/etc/systemd/resolved.conf`, and DHCP must hand out that address as DNS server:

```
[Resolve]
DNSStubListenerExtra=192.168.1.1
```

A name is a best guess: sites share addresses and the monitor does not say who asked, so the latest lookup wins. Clients
that use DNS over HTTPS or another DNS server get reverse names only.

### Connection log

`--conn-log /var/lib/rpi4pro-cockpit/connections` adds **Recorded connections** to System → History: volume per device or path over
time, the largest destinations, and a searchable log. Add `--resolve` to have names in it; names are not added afterwards.

- `conn-YYYY-MM-DD.log` has one JSON array per connection: start, end, protocol, device, from, to, name, best path, bytes to
  and from the device, state, flags (1 = the device was called, 2 = reverse name, 4 = began on an earlier day), bytes by path
  (hardware, partly, software, normal stack).
  `totals-YYYY-MM-DD.json` has the volume per device and hour, and the 100 largest destinations of each device, all by
  path as well.
- **Nothing is ever deleted.** A connection takes some 150 bytes: at 30 000 a day, 1.6 GB a year. To keep less, delete old
  `conn-*.log` files; the totals are separate and small. When less than 1 GB (or 10 % of a smaller disk) is free, connections
  are no longer written, only totals, and the event log says so.
- Files are written as often as the history (`--history-save`) and at a normal stop. A crash loses what finished since then.
- Devices are told apart by MAC address, so IPv4 and changing IPv6 addresses count as one. "The router itself" is the rest.
- The connection table is read every 10 s. What opens and expires in between is missed; the kernel keeps nearly all
  entries longer than that. Volumes need `net.netfilter.nf_conntrack_acct=1` and `counter` in the flowtable, see above.

## Known limits

- No power figures on the page: the INA226 in the device tree does not answer on the R4 Pro 8X this was run on
  (`ina2xx_adc 3-0040: error configuring the device`). If yours works, `--once` and `GET /api/board` report it.
- Traffic by path is approximate: the kernel fetches PPE statistics every few seconds, and what a connection moved after
  the last reading (10 s) is lost when it closes. "Normal stack" includes the router's own traffic.
- **Partly hardware**: the kernel sets `[HW_OFFLOAD]` when *one* direction of a connection was accepted. The PPE driver can
  only address ports of a switch with MediaTek's tag; the MxL86252 (LAN 1 to 4 and the LAN 10G combo port) uses VLAN tags, so
  packets to hosts there are forwarded by the CPU in the software flow table. The kernel does not say which direction was
  refused: it is worked out from the neighbour and bridge tables, for hosts directly on the LAN. If the queues (tc) show that
  the hardware does send to the switch, the split is dropped until the next start. History from before this version counts
  these connections as "Hardware".
- "Hardware" and "Partly hardware" together are the kernel's `[HW_OFFLOAD]` flag, the same as in `conntrack -L` (which lists IPv4 only unless given `-f ipv6`).
  The kernel sets it once the PPE accepted at least one direction, so a half-offloaded connection counts as hardware.
- The fan has no speed signal in the device tree. The page shows duty and level; a stalled fan looks the same as a running one.
- "Both ends can do" for PCIe compares the two link partners only; a slow riser or cable is what makes it drop.
- The current per-flow path is conntrack's view. Bridged traffic inside one switch never reaches the CPU or conntrack.
- On the Pro 4E most of it works, but its port layout differs.

## Code

`src/board/` is the new part; the other files in `src/` come from mt7996app at `6a0e7eb`. All board reads go through `board/fs.rs`, which can be pointed at a fixture directory (see the tests).
`GET /api/connections?path=hw|part|sw|slow&q=TEXT&limit=N` returns conntrack entries (default 100, at most 5000), with `--resolve` also `dst_name` and `dst_name_reverse`.
`GET /api/board` returns the board state; its series are in `/api/history` as `board:*`, `port:*`, `flows:*` and `path:*`.
Only with `?tier=1m|10m|1h`: `port:*:up|err|drop`, `disk:*`, `nft:*`, `nftb:*`, `tc:*`, `clients:*` and `flows:fill`.

`GET /api/connlog?days=N&device=ID&path=hw|part|sw|slow&q=TEXT&limit=N` returns recorded connections, latest first; `days=0` is all, `day=YYYY-MM-DD` a
single one. `GET /api/conntotals` takes the same period and device.

## License

GPL-2.0-only, see [LICENSE](LICENSE). The channel planner contains tables ported from the Linux kernel (`net/wireless/chan.c`, GPL-2.0).
