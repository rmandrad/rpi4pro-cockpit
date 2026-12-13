//! Network ports: which connector a netdev is, link state, counters and SFP modules.
use super::ethtool::Ethtool;
use super::fs::Fs;
use super::soc::Mux;
use serde::Serialize;
use std::collections::HashMap;

/// What a device tree node is on the board.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Place {
    pub role: &'static str,
    pub title: &'static str,
    pub chip: &'static str,
    /// fastest the connector can link at
    pub max_mbps: u32,
    /// SFP cage that shares this port through a mux
    pub cage: Option<&'static str>,
}

const fn place(role: &'static str, title: &'static str, chip: &'static str, max_mbps: u32, cage: Option<&'static str>) -> Place {
    Place { role, title, chip, max_mbps, cage }
}

/// From mt7988a-bananapi-bpi-r4-pro{,-8x}.dts and its overlays. Keyed on the device tree node and
/// not on the interface name: names can be changed by udev / OpenWrt, the wiring cannot.
pub fn locate(of: &str) -> Option<Place> {
    const MXL: &str = "MxL86252 switch";
    const GSW: &str = "MT7988 switch";
    const MAC: &str = "MT7988 MAC";
    let port = of.rsplit_once("port@").map(|x| x.1);
    if of.contains("/switch@16/") {
        return match port? {
            "1" => Some(place("lan", "LAN 1", MXL, 2500, None)),
            "2" => Some(place("lan", "LAN 2", MXL, 2500, None)),
            "3" => Some(place("lan", "LAN 3", MXL, 2500, None)),
            "4" => Some(place("lan", "LAN 4", MXL, 2500, None)),
            "13" | "d" => Some(place("lan", "LAN 6 (10G combo)", MXL, 10000, Some("sfp1"))),
            _ => None,
        };
    }
    if of.contains("/switch@15020000/") {
        return match port? {
            "0" => Some(place("lan", "LAN 5", GSW, 1000, None)),
            "2" => Some(place("lan", "LAN 6", GSW, 1000, None)),
            "3" => Some(place("lan", "LAN (FPC)", GSW, 1000, None)),
            _ => None,
        };
    }
    match of.rsplit_once("/ethernet@15100000/mac@")?.1 {
        "0" => Some(place("uplink", "Uplink to the MT7988 switch", MAC, 10000, None)),
        "1" => Some(place("wan", "WAN (10G combo)", MAC, 10000, Some("sfp2"))),
        "2" => Some(place("uplink", "Uplink to the MxL86252 switch", MAC, 10000, None)),
        _ => None,
    }
}

#[derive(Serialize, Clone, Default, Debug)]
pub struct Port {
    pub name: String,
    /// "wan" | "lan" | "uplink" | "wifi" | "other"
    pub role: String,
    pub title: String,
    pub chip: String,
    pub max_mbps: Option<u32>,
    /// "RJ45" / "SFP+" for the combo ports, when an overlay says which
    pub medium: Option<String>,
    pub up: bool,
    pub admin_up: bool,
    pub speed: Option<u32>,
    pub duplex: Option<String>,
    pub mtu: Option<u32>,
    pub mac: Option<String>,
    pub master: Option<String>,
    pub link_changes: Option<u64>,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub rx_errors: u64,
    pub tx_errors: u64,
    pub rx_dropped: u64,
    pub tx_dropped: u64,
    /// rates, rx = into the router
    pub mbps_rx: Option<f64>,
    pub mbps_tx: Option<f64>,
    pub pps_rx: Option<f64>,
    pub pps_tx: Option<f64>,
    /// busier direction against the link speed
    pub util_pct: Option<f64>,
    /// errors counted since the previous sample
    pub new_errors: u64,
    /// errors and dropped packets per minute, both directions
    pub err_pm: Option<f64>,
    pub drop_pm: Option<f64>,
    /// non-zero error-like driver counters (`ethtool -S`)
    pub counters: Vec<(String, u64)>,
}

#[derive(Clone, Copy, Default)]
struct Ctr {
    ts: f64,
    rx: u64,
    tx: u64,
    rxp: u64,
    txp: u64,
    err: u64,
    drop: u64,
}

#[derive(Default)]
pub struct PortReader {
    prev: HashMap<String, Ctr>,
    counters: HashMap<String, Vec<(String, u64)>>,
}

/// Driver counters that point at a problem when they are not zero.
pub fn is_trouble(name: &str) -> bool {
    let n = name.to_lowercase();
    ["err", "drop", "fcs", "crc", "overflow", "collision", "discard", "bad", "jabber", "undersize", "oversize", "fragment", "alloc_fail"].iter().any(|k| n.contains(k))
        && !n.contains("filtered")
}

impl PortReader {
    pub fn read(&mut self, fs: &Fs, mux: &Mux, now: f64) -> Vec<Port> {
        let base = "/sys/class/net";
        let mut out = vec![];
        for name in fs.list(base) {
            if name == "lo" || !fs.exists(&format!("{base}/{name}/statistics")) {
                continue;
            }
            let d = format!("{base}/{name}");
            let at = fs.of_node(&d).and_then(|o| locate(&o));
            let st = |k: &str| fs.num::<u64>(&format!("{d}/statistics/{k}")).unwrap_or(0);
            let c = Ctr { ts: now, rx: st("rx_bytes"), tx: st("tx_bytes"), rxp: st("rx_packets"), txp: st("tx_packets"), err: st("rx_errors") + st("tx_errors"), drop: st("rx_dropped") + st("tx_dropped") };
            let prev = self.prev.insert(name.clone(), c).filter(|p| now > p.ts);
            let rate = |cur: u64, old: fn(&Ctr) -> u64| prev.as_ref().and_then(|p| Some(cur.checked_sub(old(p))? as f64 / (now - p.ts)));
            let mbit = |v: Option<f64>| v.map(|b| (b * 8.0 / 1e3).round() / 1e3);
            let up = fs.text(&format!("{d}/carrier")).as_deref() == Some("1");
            // the kernel answers -1 (or EINVAL) without a link
            let speed = fs.num::<i64>(&format!("{d}/speed")).filter(|s| up && *s > 0).map(|s| s as u32);
            let (mbps_rx, mbps_tx) = (mbit(rate(c.rx, |p| p.rx)), mbit(rate(c.tx, |p| p.tx)));
            let medium = at.and_then(|a| match a.cage? {
                "sfp1" => mux.lan.as_deref(),
                _ => mux.wan.as_deref(),
            });
            let role = match at {
                Some(a) => a.role,
                None if fs.exists(&format!("{d}/phy80211")) => "wifi",
                None => "other",
            };
            out.push(Port {
                role: role.into(),
                title: at.map(|a| a.title.to_string()).unwrap_or_default(),
                chip: at.map(|a| a.chip.to_string()).unwrap_or_default(),
                max_mbps: at.map(|a| a.max_mbps),
                medium: medium.map(|m| if m == "sfp" { "SFP+" } else { "RJ45" }.to_string()),
                up,
                admin_up: fs.text(&format!("{d}/flags")).and_then(|f| u32::from_str_radix(f.trim_start_matches("0x"), 16).ok()).is_some_and(|f| f & 1 != 0),
                speed,
                duplex: fs.text(&format!("{d}/duplex")).filter(|x| speed.is_some() && x != "unknown"),
                mtu: fs.num(&format!("{d}/mtu")),
                mac: fs.text(&format!("{d}/address")),
                master: fs.link_name(&format!("{d}/master")),
                link_changes: fs.num(&format!("{d}/carrier_changes")),
                rx_bytes: c.rx,
                tx_bytes: c.tx,
                rx_errors: st("rx_errors"),
                tx_errors: st("tx_errors"),
                rx_dropped: st("rx_dropped"),
                tx_dropped: st("tx_dropped"),
                pps_rx: rate(c.rxp, |p| p.rxp).map(f64::round),
                pps_tx: rate(c.txp, |p| p.txp).map(f64::round),
                util_pct: speed.zip(mbps_rx.zip(mbps_tx)).map(|(s, (r, t))| (r.max(t) * 1000.0 / s as f64).round() / 10.0),
                mbps_rx,
                mbps_tx,
                err_pm: rate(c.err, |p| p.err).map(|x| x * 60.0),
                drop_pm: rate(c.drop, |p| p.drop).map(|x| x * 60.0),
                new_errors: prev.map_or(0, |p| c.err.saturating_sub(p.err)),
                counters: self.counters.get(&name).cloned().unwrap_or_default(),
                name,
            });
        }
        self.prev.retain(|_, c| now - c.ts < 60.0);
        let order = |p: &Port| ["wan", "lan", "uplink", "wifi", "other"].iter().position(|r| *r == p.role);
        out.sort_by_key(|p| (order(p), p.title.clone()));
        out
    }

    /// `ethtool -S` of the wired ports. Slow: the MxL86252 answers through firmware calls over MDIO.
    pub fn read_counters(&mut self, et: &Ethtool, ports: &[Port]) {
        for p in ports.iter().filter(|p| p.max_mbps.is_some()) {
            let v = et.stats(&p.name).unwrap_or_default().into_iter().filter(|(n, v)| *v > 0 && is_trouble(n)).collect();
            self.counters.insert(p.name.clone(), v);
        }
    }
}

/// An SFP cage and what is plugged into it.
#[derive(Serialize, Clone, Default, Debug, PartialEq)]
pub struct Cage {
    /// device tree node, "sfp1" (LAN) / "sfp2" (WAN)
    pub cage: String,
    pub title: String,
    pub present: bool,
    /// sfp.c state machine, e.g. "link_up", "wait_los"
    pub state: Option<String>,
    pub rx_los: bool,
    pub tx_fault: bool,
    pub tx_disable: bool,
    pub module: Option<Module>,
}

#[derive(Serialize, Clone, Default, Debug, PartialEq)]
pub struct Module {
    pub vendor: String,
    pub part: String,
    pub rev: String,
    pub serial: String,
    pub date: String,
    pub kind: String,
    pub connector: String,
    /// nominal signalling rate, MBd
    pub baud: u32,
    pub wavelength_nm: Option<u32>,
    pub has_ddm: bool,
}

/// `/sys/kernel/debug/<cage>/state`, see `sfp_debug_state_show()`.
pub fn parse_sfp_state(cage: &str, t: &str) -> Cage {
    let get = |k: &str| t.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix(':').map(|v| v.trim().to_string()));
    let flag = |k: &str| get(k).as_deref() == Some("1");
    Cage {
        cage: cage.into(),
        title: if cage == "sfp1" { "SFP1 (LAN)" } else { "SFP2 (WAN)" }.into(),
        present: flag("moddef0"),
        state: get("Main state"),
        rx_los: flag("rx_los"),
        tx_fault: flag("tx_fault"),
        tx_disable: flag("tx_disable"),
        module: None,
    }
}

/// Identity fields of an SFF-8472 A0h page.
pub fn parse_module(b: &[u8]) -> Option<Module> {
    if b.len() < 96 {
        return None;
    }
    let s = |r: std::ops::Range<usize>| String::from_utf8_lossy(&b[r]).chars().filter(|c| !c.is_control()).collect::<String>().trim().to_string();
    let (e10, e1, cable) = (b[3], b[6], b[8]);
    let kind = match () {
        _ if e10 & 0x10 != 0 => "10GBASE-SR",
        _ if e10 & 0x20 != 0 => "10GBASE-LR",
        _ if e10 & 0x40 != 0 => "10GBASE-LRM",
        _ if e10 & 0x80 != 0 => "10GBASE-ER",
        _ if cable & 0x04 != 0 => "passive DAC",
        _ if cable & 0x08 != 0 => "active cable",
        // SFF-8024 extended compliance codes
        _ if b[36] == 0x16 || b[36] == 0x1c => "10GBASE-T",
        _ if b[36] == 0x1e => "2.5GBASE-T",
        _ if e1 & 0x08 != 0 => "1000BASE-T",
        _ if e1 & 0x02 != 0 => "1000BASE-LX",
        _ if e1 & 0x01 != 0 => "1000BASE-SX",
        _ => "unknown type",
    };
    let connector = match b[2] {
        0x07 => "LC",
        0x01 => "SC",
        0x21 => "copper pigtail",
        0x22 => "RJ45",
        0x23 => "no separable connector",
        _ => "",
    };
    let baud = if b[12] == 0xff { b[66] as u32 * 250 } else { b[12] as u32 * 100 };
    let d = s(84..90);
    Some(Module {
        vendor: s(20..36),
        part: s(40..56),
        rev: s(56..60),
        serial: s(68..84),
        date: if d.len() == 6 && d.is_ascii() { format!("20{}-{}-{}", &d[..2], &d[2..4], &d[4..]) } else { d },
        kind: kind.into(),
        connector: connector.into(),
        baud,
        wavelength_nm: (cable & 0x0c == 0).then(|| u32::from(b[60]) << 8 | u32::from(b[61])).filter(|w| *w > 0),
        has_ddm: b[92] & 0x40 != 0,
    })
}

#[derive(Default)]
pub struct CageReader {
    modules: HashMap<String, Module>,
}

impl CageReader {
    pub fn read(&mut self, fs: &Fs, et: Option<&Ethtool>, ports: &[Port], mux: &Mux) -> Vec<Cage> {
        ["sfp2", "sfp1"]
            .into_iter()
            .filter_map(|c| {
                let mut cage = parse_sfp_state(c, &fs.text(&format!("/sys/kernel/debug/{c}/state"))?);
                if !cage.present {
                    self.modules.remove(c);
                    return Some(cage);
                }
                // identity never changes while a module stays in: read its EEPROM once. Only the port
                // wired to the cage can be asked, and only while the mux points at it.
                if !self.modules.contains_key(c) {
                    let side = if c == "sfp1" { &mux.lan } else { &mux.wan };
                    let role = if c == "sfp1" { "lan" } else { "wan" };
                    let dev = ports.iter().find(|p| p.role == role && p.max_mbps == Some(10000)).filter(|_| side.as_deref() != Some("phy"));
                    if let Some(m) = dev.and_then(|p| parse_module(&et?.module_id(&p.name)?)) {
                        self.modules.insert(c.into(), m);
                    }
                }
                cage.module = self.modules.get(c).cloned();
                Some(cage)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::super::fs::fixture::Tree;
    use super::*;

    const ETH: &str = "../../../../../firmware/devicetree/base/soc/ethernet@15100000";

    #[test]
    fn connectors_come_from_the_device_tree_node() {
        let t = |p: &str| locate(p).map(|x| (x.role, x.title, x.max_mbps));
        assert_eq!(t("/soc/ethernet@15100000/mdio-bus/switch@16/ports/port@1"), Some(("lan", "LAN 1", 2500)));
        assert_eq!(t("/soc/ethernet@15100000/mdio-bus/switch@16/ports/port@13").unwrap().2, 10000);
        assert_eq!(t("/soc/switch@15020000/ports/port@0"), Some(("lan", "LAN 5", 1000)));
        assert_eq!(t("/soc/ethernet@15100000/mac@1").unwrap().0, "wan");
        assert_eq!(t("/soc/ethernet@15100000/mac@2").unwrap().0, "uplink");
        assert_eq!(t("/soc/pcie@11300000"), None);
    }

    fn netdev(t: &Tree, n: &str, of: &str, rx: u64, speed: &str, carrier: &str) {
        let d = format!("sys/class/net/{n}");
        for f in ["tx_bytes", "rx_packets", "tx_packets", "rx_errors", "tx_errors", "rx_dropped", "tx_dropped"] {
            t.file(&format!("{d}/statistics/{f}"), "0\n");
        }
        t.file(&format!("{d}/statistics/rx_bytes"), &rx.to_string()).file(&format!("{d}/speed"), speed).file(&format!("{d}/carrier"), carrier).file(&format!("{d}/flags"), "0x1003\n");
        if !of.is_empty() && !t.dir.join(format!("{d}/of_node")).is_symlink() {
            t.link(&format!("{d}/of_node"), of);
        }
    }

    #[test]
    fn rates_roles_and_links() {
        let t = Tree::new("ports");
        let mux = Mux { wan: Some("sfp".into()), ..Default::default() };
        let mut r = PortReader::default();
        netdev(&t, "lan3", &format!("{ETH}/mdio-bus/switch@16/ports/port@3"), 0, "-1\n", "0\n");
        netdev(&t, "eth1", &format!("{ETH}/mac@1"), 1_000_000, "10000\n", "1\n");
        netdev(&t, "br-lan", "", 5, "2500\n", "1\n");
        assert_eq!(r.read(&t.fs(), &mux, 100.0)[0].mbps_rx, None);
        netdev(&t, "eth1", "", 1_000_000 + 250_000_000, "10000\n", "1\n");
        let p = r.read(&t.fs(), &mux, 102.0);
        assert_eq!(p.iter().map(|p| (p.name.as_str(), p.role.as_str())).collect::<Vec<_>>(), [("eth1", "wan"), ("lan3", "lan"), ("br-lan", "other")]);
        assert_eq!((p[0].mbps_rx, p[0].util_pct, p[0].medium.as_deref()), (Some(1000.0), Some(10.0), Some("SFP+")));
        assert_eq!((p[1].up, p[1].speed, p[1].admin_up), (false, None, true));
        // a counter that went backwards (interface re-created) is not a rate
        netdev(&t, "eth1", "", 7, "10000\n", "1\n");
        assert_eq!(r.read(&t.fs(), &mux, 104.0)[0].mbps_rx, None);
    }

    #[test]
    fn sfp_debugfs_state() {
        let c = parse_sfp_state("sfp2", "Module state: present\nModule probe attempts: 0 0\nDevice state: up\nMain state: wait_los\nSignalling rate: 10312500 kBd\nmoddef0: 1\nrx_los: 1\ntx_fault: 0\ntx_disable: 0\n");
        assert_eq!((c.present, c.rx_los, c.tx_fault, c.state.as_deref()), (true, true, false, Some("wait_los")));
    }

    #[test]
    fn sfp_identity_page() {
        let mut b = vec![0u8; 128];
        (b[0], b[2], b[3], b[12], b[60], b[61], b[92]) = (3, 7, 0x10, 103, 0x03, 0x52, 0x68);
        let mut put = |at: usize, len: usize, s: &str| {
            b[at..at + len].fill(b' ');
            b[at..at + s.len()].copy_from_slice(s.as_bytes());
        };
        put(20, 16, "ACME");
        put(40, 16, "SFP-10G-SR");
        put(84, 8, "240315");
        let m = parse_module(&b).unwrap();
        assert_eq!((m.vendor.as_str(), m.part.as_str(), m.kind.as_str(), m.connector.as_str()), ("ACME", "SFP-10G-SR", "10GBASE-SR", "LC"));
        assert_eq!((m.baud, m.wavelength_nm, m.date.as_str(), m.has_ddm), (10300, Some(850), "2024-03-15", true));
        assert!(parse_module(&b[..40]).is_none());
    }

    #[test]
    fn trouble_counters() {
        assert!(is_trouble("rx_fcs_errors") && is_trouble("RxBadBytes") && is_trouble("MtuExceedDiscardPkts"));
        assert!(!is_trouble("RxFilteredPkts") && !is_trouble("tx_bytes"));
    }
}
