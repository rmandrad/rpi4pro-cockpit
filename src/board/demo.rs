//! Synthetic board for `--demo`: every panel filled, with a few deliberate findings.
use super::*;

#[derive(Default)]
pub struct Demo {
    t0: f64,
    bytes: HashMap<&'static str, (f64, f64)>,
    last: f64,
}

/// Smooth pseudo-noise in 0..1.
fn wob(t: f64, seed: f64) -> f64 {
    0.5 + 0.25 * (t / 37.0 + seed).sin() + 0.15 * (t / 11.0 + seed * 2.3).sin() + 0.1 * (t / 4.1 + seed * 5.7).sin()
}

fn r1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

/// Connection `i` of the demo, between private and documentation addresses.
fn demo_conn(i: u64, path: offload::Path, t: f64) -> offload::Conn {
    let (a, b) = (i * 7919 % 200, i * 104_729 % 250);
    let udp = i.is_multiple_of(5);
    let (src, dst) = if i % 9 == 4 { (format!("[2001:db8::{:x}]", 16 + a), format!("[2001:db8:1::{b:x}]")) } else { (format!("192.168.1.{}", 20 + a), format!("{}.{}", if i.is_multiple_of(2) { "203.0.113" } else { "198.51.100" }, 1 + b)) };
    // a few large flows, a long tail
    let mbps = (300.0 / (1.0 + i as f64 * 1.7) * wob(t, i as f64) * 1000.0).round() / 1000.0;
    let state = if udp { (i.is_multiple_of(35) && path == offload::Path::Slow).then_some("UNREPLIED") } else if path == offload::Path::Slow { Some(["ESTABLISHED", "TIME_WAIT", "SYN_SENT"][(i % 3) as usize]) } else { None };
    offload::Conn::demo(i, if udp { "udp" } else { "tcp" }, state, format!("{src}:{}", 32_768 + i * 37 % 28_000), format!("{dst}:{}", [443, 80, 53, 22, 8443][(i % 5) as usize]), path, ((4e9 / (1.0 + i as f64)) + 150.0 / (1.0 + i as f64 * 1.7) * t * 125e3) as u64, mbps)
}

impl Demo {
    pub fn sample(&mut self, now: f64) -> BoardState {
        if self.t0 == 0.0 {
            self.t0 = now;
        }
        let t = now - self.t0 + 1000.0;
        let dt = if self.last > 0.0 { now - self.last } else { 0.0 };
        self.last = now;
        let wan = 600.0 + 2400.0 * wob(t, 1.0).powi(2);
        let busy = r1(12.0 + 30.0 * wob(t, 2.0));
        let temp = r1(52.0 + 8.0 * wob(t, 3.0));
        let soc = |n: f64| soc::Core { busy_pct: r1(busy * (0.6 + 0.8 * wob(t, n))), softirq_pct: r1(busy * 0.5 * wob(t, n)), drops: 0, squeezed: if n > 3.0 { 41 } else { 2 } };

        // name, role, title, chip, max, link, medium, rx, tx
        type Row = (&'static str, &'static str, &'static str, &'static str, u32, Option<u32>, Option<&'static str>, f64, f64);
        let (l1, l3, l6) = (180.0 * wob(t, 4.0), 60.0 * wob(t, 5.0), wan * 0.55);
        const MXL: &str = "MxL86252 switch";
        const MAC: &str = "MT7988 MAC";
        let rows: [Row; 9] = [
            ("eth1", "wan", "WAN (10G combo)", MAC, 10000, Some(10000), Some("SFP+"), wan, wan * 0.12),
            ("lan1", "lan", "LAN 1", MXL, 2500, Some(2500), None, 12.0 * wob(t, 6.0), l1),
            ("lan2", "lan", "LAN 2", MXL, 2500, None, None, 0.0, 0.0),
            ("lan3", "lan", "LAN 3", MXL, 2500, Some(1000), None, 4.0, l3),
            ("lan4", "lan", "LAN 4", MXL, 2500, None, None, 0.0, 0.0),
            ("lan5", "lan", "LAN 5", "MT7988 switch", 1000, Some(1000), None, 0.4, 1.1),
            ("lan6", "lan", "LAN 6 (10G combo)", MXL, 10000, Some(10000), Some("RJ45"), wan * 0.1, l6),
            ("eth0", "uplink", "Uplink to the MT7988 switch", MAC, 10000, Some(10000), None, 0.4, 1.1),
            ("eth2", "uplink", "Uplink to the MxL86252 switch", MAC, 10000, Some(10000), None, wan * 0.1 + 12.0, l1 + l3 + l6),
        ];
        let ports = rows
            .into_iter()
            .map(|(name, role, title, chip, max, speed, medium, rx, tx)| {
                let b = self.bytes.entry(name).or_insert((4e11, 9e10));
                *b = (b.0 + rx * dt * 125e3, b.1 + tx * dt * 125e3);
                let rate = |v: f64| (dt > 0.0).then_some((v * 1000.0).round() / 1000.0);
                ports::Port {
                    name: name.into(),
                    role: role.into(),
                    title: title.into(),
                    chip: chip.into(),
                    max_mbps: Some(max),
                    medium: medium.map(Into::into),
                    up: speed.is_some(),
                    admin_up: true,
                    speed,
                    duplex: speed.map(|_| "full".into()),
                    mtu: Some(1500),
                    mac: Some("02:00:00:00:00:01".into()),
                    master: (role == "lan").then(|| "br-lan".into()),
                    link_changes: Some(if speed.is_some() { 3 } else { 1 }),
                    rx_bytes: b.0 as u64,
                    tx_bytes: b.1 as u64,
                    mbps_rx: rate(rx),
                    mbps_tx: rate(tx),
                    pps_rx: rate(rx * 90.0).map(f64::round),
                    pps_tx: rate(tx * 90.0).map(f64::round),
                    err_pm: (dt > 0.0).then_some(if name == "lan3" { (t / 90.0).sin().max(0.0).powi(8) * 6.0 } else { 0.0 }),
                    drop_pm: (dt > 0.0).then_some(if name == "eth1" { 2.0 * wob(t, 25.0) } else { 0.0 }),
                    util_pct: speed.filter(|_| dt > 0.0).map(|s| r1(rx.max(tx) * 100.0 / s as f64)),
                    counters: if name == "lan3" { vec![("RxBadBytes".into(), 1284)] } else { vec![] },
                    ..Default::default()
                }
            })
            .collect::<Vec<_>>();

        let chip = |id: &str, label: &str, temp: f64| sensors::Chip { id: id.into(), label: label.into(), temp: Some(r1(temp)), ..Default::default() };
        let mut sfp = chip("sfp2", "SFP2 module (WAN)", 41.0 + 3.0 * wob(t, 8.0));
        (sfp.volt, sfp.bias_ma, sfp.tx_dbm, sfp.rx_dbm) = (Some(3.29), Some(6.0), Some(-2.4), Some(r1(-5.6 + 0.4 * wob(t, 9.0))));
        let hw = 820 + (300.0 * wob(t, 10.0)) as u64;
        let pci = |addr: &str, id: &str, class: &str, drv: &str| io::PciDev { addr: addr.into(), id: id.into(), class: class.into(), driver: Some(drv.into()) };
        let slot = |title: &str, c: &str, devs: Vec<io::PciDev>, cur: f64, w: u32| io::Slot {
            title: title.into(),
            controller: format!("pcie@{c}"),
            enabled: !devs.is_empty(),
            speed_gt: (!devs.is_empty()).then_some(cur),
            width: (!devs.is_empty()).then_some(w),
            best_speed_gt: (!devs.is_empty()).then_some(8.0),
            best_width: (!devs.is_empty()).then_some(w),
            degraded: !devs.is_empty() && cur < 8.0,
            devices: devs,
            ..Default::default()
        };
        let conns = (0..hw + 64 + 210).map(|i| demo_conn(i, if i < hw { if i % 9 < 5 { offload::Path::Part } else { offload::Path::Hw } } else if i < hw + 64 { offload::Path::Sw } else { offload::Path::Slow }, t)).collect();
        // multi-queue ports as mtk_eth_soc sets them up, a shaped guest network and a filter
        let st = |bytes: f64, drops: u64, qlen: u64, mbps: f64, drop_pm: f64| tc::Stats {
            bytes: bytes as u64,
            packets: (bytes / 1100.0) as u64,
            drops,
            overlimits: 0,
            requeues: 40,
            backlog: qlen * 1400,
            qlen,
            mbps: (dt > 0.0).then_some((mbps * 1e3).round() / 1e3),
            drop_pm: (dt > 0.0).then_some(r1(drop_pm)),
        };
        let mut qdiscs = vec![];
        for (dev, share, seed) in [("eth1", wan * 0.004, 30.0), ("eth2", (l1 + l3 + l6) * 0.98, 31.0), ("eth0", 0.2, 32.0)] {
            let (drops, qlen) = (if dev == "eth2" { 5_210 + (t / 6.0) as u64 } else { 12 }, if dev == "eth2" { (14.0 * wob(t, seed)) as u64 } else { 0 });
            let pm = if dev == "eth2" { 20.0 * wob(t, seed) } else { 0.0 };
            qdiscs.push(tc::Qdisc { dev: dev.into(), kind: "mq".into(), handle: "0:".into(), root: true, dev_mbps: ports.iter().find(|p: &&ports::Port| p.name == dev).and_then(|p| p.mbps_tx), st: st(6e9 + share * t * 125e3, drops, qlen, share, pm), ..Default::default() });
            for i in 1..=16u64 {
                let one = i == 1;
                qdiscs.push(tc::Qdisc {
                    dev: dev.into(),
                    kind: "fq_codel".into(),
                    handle: "0:".into(),
                    parent: Some(format!(":{i:x}")),
                    setup: "target 5 ms, limit 10240 packets".into(),
                    marked: Some(if one { 310 } else { 0 }),
                    st: if one { st(6e9 + share * t * 125e3, drops, qlen, share, pm) } else { Default::default() },
                    ..Default::default()
                });
            }
        }
        let guest = 18.0 * wob(t, 33.0);
        qdiscs.push(tc::Qdisc { dev: "wlan1".into(), kind: "htb".into(), handle: "1:".into(), root: true, setup: "default class 20".into(), st: st(9e8 + guest * t * 125e3, 88, 3, guest, 1.5 * wob(t, 34.0)), ..Default::default() });
        qdiscs.push(tc::Qdisc { dev: "eth1".into(), kind: "clsact".into(), handle: "ffff:".into(), parent: Some("ffff:fff1".into()), st: st(8e9, 0, 0, 4.0, 0.0), ..Default::default() });
        let class = |h: &str, parent: Option<&str>, rate: f64, part: f64| tc::Class { dev: "wlan1".into(), kind: "htb".into(), handle: h.into(), parent: parent.map(Into::into), rate_mbps: Some(rate), ceil_mbps: Some(50.0), st: st((9e8 + guest * t * 125e3) * part, (88.0 * part) as u64, 0, guest * part, 0.0) };
        let tc = tc::Tc {
            qdiscs,
            classes: vec![class("1:1", None, 50.0, 1.0), class("1:10", Some("1:1"), 10.0, 0.1), class("1:20", Some("1:1"), 40.0, 0.9)],
            filters: vec![
                tc::Filter { dev: "eth1".into(), hook: "ingress".into(), kind: "flower".into(), pref: 5, protocol: "ip".into(), matches: "eth_type ipv4, ip_proto udp, dst_port 1900".into(), action: "drop".into(), in_hw: Some(false), st: Some(st(61_000.0, 402, 0, 0.0, 0.0)) },
                tc::Filter { dev: "wlan1".into(), hook: "1:".into(), kind: "flower".into(), pref: 1, protocol: "ip".into(), matches: "eth_type ipv4, ip_proto udp, dst_port 53".into(), action: "class 1:10".into(), in_hw: Some(false), st: None },
            ],
        };
        BoardState {
            ts: now,
            tc: Some(tc),
            demo: true,
            conns: Arc::new(conns),
            identity: soc::Identity {
                model: "Bananapi BPI-R4 Pro 8X".into(),
                is_r4pro: true,
                is_8x: true,
                kernel: "demo".into(),
                mux: soc::Mux { wan: Some("sfp".into()), lan: Some("phy".into()), m2_a: Some("CN13".into()), m2_b: Some("CN18".into()) },
            },
            cpu: soc::Cpu {
                busy_pct: Some(busy),
                softirq_pct: Some(r1(busy * 0.35)),
                cores: (1..=4).map(|n| soc(n as f64)).collect(),
                load: vec![r1(busy / 30.0), 0.7, 0.6],
                freq_mhz: Some(1800),
                freq_max_mhz: Some(1800),
                governor: Some("schedutil".into()),
                devfreq: vec![("cci".into(), 1080)],
                uptime_s: Some(86400.0 * 12.4 + t),
            },
            mem: Some(soc::Mem { total_mb: 7850, available_mb: 6920, cached_mb: 610, slab_mb: 180, used_pct: 11.8 }),
            zones: vec![sensors::Zone {
                name: "cpu-thermal".into(),
                temp,
                trips: vec![("active".into(), 40.0), ("active".into(), 85.0), ("active".into(), 115.0), ("hot".into(), 120.0), ("critical".into(), 125.0)],
            }],
            fan: Some(sensors::Fan { duty_pct: Some(31.0), level: Some(1), max_level: Some(3), rpm: None }),
            chips: vec![
                chip("phy-lan", "10G PHY, LAN (AS21xxx)", 63.0 + 4.0 * wob(t, 11.0)),
                sfp,
                chip("wifi-phy0.0", "Wi-Fi radio 0", 54.0 + 4.0 * wob(t, 12.0)),
                chip("wifi-phy0.1", "Wi-Fi radio 1", 57.0 + 5.0 * wob(t, 13.0)),
                chip("wifi-phy0.2", "Wi-Fi radio 2", 58.0 + 5.0 * wob(t, 14.0)),
                chip("nvme-nvme0", "NVMe nvme0", 43.0 + 2.0 * wob(t, 15.0)),
            ],
            power: {
                let w = 17.0 + 6.0 * wob(t, 16.0);
                Some(sensors::Power { volts: 12.08, amps: (w / 12.08 * 1000.0).round() / 1000.0, watts: (w * 1000.0).round() / 1000.0, shunt_mohm: 10.0, calibrated: false })
            },
            regulators: vec![("vcore".into(), 0.85), ("vproc".into(), 0.9), ("3V3VD".into(), 3.3), ("DVDD1V8_SOC".into(), 1.8)],
            ports,
            cages: vec![
                ports::Cage {
                    cage: "sfp2".into(),
                    title: "SFP2 (WAN)".into(),
                    present: true,
                    state: Some("link_up".into()),
                    module: Some(ports::Module {
                        vendor: "EXAMPLE".into(),
                        part: "SFP-10G-SR".into(),
                        rev: "A".into(),
                        serial: "DEMO0001".into(),
                        date: "2025-03-15".into(),
                        kind: "10GBASE-SR".into(),
                        connector: "LC".into(),
                        baud: 10300,
                        wavelength_nm: Some(850),
                        has_ddm: true,
                    }),
                    ..Default::default()
                },
                ports::Cage { cage: "sfp1".into(), title: "SFP1 (LAN)".into(), state: Some("down".into()), ..Default::default() },
            ],
            slots: vec![
                slot("mPCIe (SIM2 side)", "11300000", vec![pci("0000:01:00.0", "14c3:7990", "wireless / network", "mt7996e")], 8.0, 2),
                slot("mPCIe (SIM3 side)", "11310000", vec![pci("0001:01:00.0", "14c3:7991", "wireless / network", "mt7996e_hif")], 8.0, 2),
                slot("M.2 CN13 key-M (SSD1)", "11280000", vec![pci("0003:01:00.0", "144d:a80d", "NVMe SSD", "nvme")], 5.0, 1),
                slot("M.2 CN18 key-B (SIM2)", "11290000", vec![], 0.0, 0),
            ],
            usb: vec![io::Usb { port: "2-1".into(), name: "Example 5G Modem".into(), mbps: Some(5000.0) }],
            disks: vec![
                io::Disk { name: "mmcblk0".into(), model: "8GTF4R".into(), size_gb: 7.8, mb_s_read: Some(0.0), mb_s_write: Some(0.1), life_used_pct: Some(10), pre_eol: Some(1) },
                io::Disk { name: "nvme0n1".into(), model: "Example NVMe 1TB".into(), size_gb: 1000.2, mb_s_read: Some(r1(40.0 * wob(t, 17.0))), mb_s_write: Some(r1(12.0 * wob(t, 18.0))), ..Default::default() },
            ],
            ubi: vec![io::Ubi { name: "ubi0".into(), total_blocks: 2032, free_blocks: 310, bad_blocks: 0, reserved_for_bad: 40, max_erase_count: 12 }],
            mounts: vec![
                io::Mount { at: "/".into(), dev: "/dev/mmcblk0p6".into(), fs: "ext4".into(), size_mb: 6900, used_pct: 37.5, read_only: false },
                io::Mount { at: "/mnt/data".into(), dev: "/dev/nvme0n1p1".into(), fs: "ext4".into(), size_mb: 938000, used_pct: 61.0, read_only: false },
            ],
            clock: io::Clock { rtc: Some("rtc-pcf8563 5-0051".into()), rtc_offset_s: Some(0.0), watchdog: Some("active".into()), watchdog_timeout_s: Some(31) },
            offload: offload::Offload {
                flows: Some(offload::Flows {
                    total: hw + 64 + 210,
                    hw: (0..hw).filter(|i| i % 9 >= 5).count() as u64,
                    part: (0..hw).filter(|i| i % 9 < 5).count() as u64,
                    sw: 64,
                    slow: 210,
                    by_proto: [("tcp".to_string(), hw), ("udp".to_string(), 262), ("icmp".to_string(), 12)].into(),
                    accounting: true,
                    ..Default::default()
                }),
                limited: ["lan1", "lan2", "lan3", "lan4", "lan6"].map(|p| reach::Limited { port: p.into(), conduit: "eth2".into(), tag: "mxl862xx-8021q".into() }).to_vec(),
                rates: (dt > 0.0).then(|| offload::PathRates { hw: r1(wan * 0.45), part: r1(wan * 0.57), sw: r1(38.0 * wob(t, 20.0)), slow: r1(16.0 * wob(t, 21.0)) }),
                acct: Some(true),
                counted: Some(true),
                pending: Some((0, 0, 2)),
                nft: Some(nft::Nft {
                    flowtables: vec![nft::Flowtable { table: "inet fw4".into(), name: "ft".into(), devices: ["eth1", "lan1", "lan2", "lan3", "lan4", "lan5", "lan6"].map(String::from).to_vec(), offload: true, counter: true, used: true }],
                    counters: {
                        let c = |chain: Option<&str>, text: &str, mb: f64, mbps: f64, offloads| nft::Counter { table: "inet fw4".into(), chain: chain.map(Into::into), text: text.into(), packets: ((mb + t) * 1100.0) as u64, bytes: ((mb + t) * 1e6) as u64, mbps: Some(r1(mbps)), offloads, ppm: Some((mbps * 5500.0).round()), series: None };
                        vec![
                            c(Some("forward"), "meta l4proto { tcp, udp } flow add @ft comment \"start offload\"", 812.0, 9.0 * wob(t, 22.0), true),
                            c(Some("forward"), "ct state vmap { established : accept, related : accept }", 2310.0, 12.0 * wob(t, 23.0), false),
                            c(Some("input_wan"), "tcp flags syn / fin,syn,rst,ack drop comment \"syn flood\"", 3.0, 0.004 * wob(t, 26.0), false),
                            c(None, "guest_in", 140.0, 1.5 * wob(t, 24.0), false),
                        ]
                        .into_iter()
                        .map(|c| nft::Counter { series: Some(c.series_name()), ..c })
                        .collect()
                    },
                }),
                conntrack_count: Some(hw + 274),
                conntrack_max: Some(65536),
                wed_enabled: Some(true),
                wed_units: 3,
                ppe_units: 3,
                crypto: offload::Crypto {
                    bound: true,
                    algs: 41,
                    in_use: vec!["rfc4106(gcm(aes))".into()],
                    preferred: vec![("gcm(aes)".into(), "safexcel-gcm-aes".into()), ("rfc4106(gcm(aes))".into(), "safexcel-rfc4106-gcm-aes".into())],
                    irqs: Some(918_221 + t as u64 * 400),
                    irq_per_s: Some((400.0 * wob(t, 19.0)).round()),
                },
                ..Default::default()
            },
            ..Default::default()
        }
    }
}
