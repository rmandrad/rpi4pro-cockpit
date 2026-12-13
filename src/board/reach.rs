//! Which hosts the PPE cannot send to.
//!
//! A connection has two directions and the kernel offloads each on its own, but conntrack's
//! `[HW_OFFLOAD]` is set when one of the two was accepted (`flow_offload_work_add()`). The PPE driver
//! can address a port of a switch only if the switch uses MediaTek's tag (`mtk_flow_get_dsa_port()`
//! in mtk_ppe_offload.c). The MxL86252 of this board uses VLAN tags, so what is sent *to* its
//! ports stays in the software flow table while the way back may be in hardware.
//!
//! The kernel does not report which direction was refused, so this is worked out: address ->
//! neighbour table -> MAC -> bridge table -> port -> switch. Should a driver learn to do it, the
//! queues tell: see `Reach::learn`.
use super::fs::Fs;
use super::tc::Tc;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::time::Duration;

/// A switch port the PPE cannot send to.
#[derive(Serialize, Clone, Default, Debug, PartialEq)]
pub struct Limited {
    pub port: String,
    /// the Ethernet interface the switch hangs off
    pub conduit: String,
    /// the switch's tag format
    pub tag: String,
}

#[derive(Default)]
pub struct Reach {
    /// MAC -> bridge port. Kept after the bridge forgets an address: it ages out when the packets
    /// that would refresh it are offloaded.
    seen: HashMap<String, String>,
    /// conduits that were seen to send far more than their queues let through
    proven: HashSet<String>,
}

/// User ports of switches with a tag that the PPE driver does not know.
fn foreign_ports(fs: &Fs) -> Vec<Limited> {
    let base = "/sys/class/net";
    let devs = fs.list(base);
    let tags: HashMap<u32, (&String, String)> = devs.iter().filter_map(|d| Some((fs.num(&format!("{base}/{d}/ifindex"))?, (d, fs.text(&format!("{base}/{d}/dsa/tagging"))?)))).collect();
    let is_port = |d: &&String| fs.text(&format!("{base}/{d}/uevent")).is_some_and(|u| u.lines().any(|l| l == "DEVTYPE=dsa"));
    devs.iter()
        .filter(is_port)
        .filter_map(|d| {
            let (conduit, tag) = tags.get(&fs.num(&format!("{base}/{d}/iflink"))?)?;
            (tag != "mtk").then(|| Limited { port: d.clone(), conduit: conduit.to_string(), tag: tag.clone() })
        })
        .collect()
}

/// `brforward`: 16 byte records, see `struct __fdb_entry`. (MAC, port number) without the bridge's own addresses.
fn parse_brforward(b: &[u8]) -> Vec<(String, u32)> {
    let mac = |r: &[u8]| r[..6].iter().map(|x| format!("{x:02x}")).collect::<Vec<_>>().join(":");
    b.chunks_exact(16).filter(|r| r[7] == 0).map(|r| (mac(r), u32::from(r[6]) | u32::from(r[12]) << 8)).collect()
}

/// `ip -j neigh show`: (address, interface, MAC).
pub(super) fn parse_neigh(t: &str) -> Vec<(IpAddr, String, String)> {
    let v: Vec<serde_json::Value> = serde_json::from_str(t).unwrap_or_default();
    v.iter().filter_map(|n| Some((n["dst"].as_str()?.parse().ok()?, n["dev"].as_str()?.to_string(), n["lladdr"].as_str()?.to_lowercase()))).collect()
}

impl Reach {
    /// All that passes a conduit goes to its switch. If it sends at least twice what the CPU put into
    /// its queue over the same interval, the hardware does reach that switch and the rule above is out of date.
    fn learn(&mut self, tc: Option<&Tc>) {
        for q in tc.iter().flat_map(|t| &t.qdiscs).filter(|q| q.root) {
            if let (Some(queue), Some(all)) = (q.st.mbps, q.dev_mbps) {
                if all >= 10.0 && queue < all * 0.5 {
                    self.proven.insert(q.dev.clone());
                }
            }
        }
    }

    /// The ports out of reach, and the addresses of the hosts behind them.
    pub fn read(&mut self, fs: &Fs, tc: Option<&Tc>) -> (Vec<Limited>, HashSet<IpAddr>) {
        self.learn(tc);
        let ports: Vec<Limited> = foreign_ports(fs).into_iter().filter(|l| !self.proven.contains(&l.conduit)).collect();
        if ports.is_empty() || !fs.is_live() {
            return (ports, HashSet::new());
        }
        let neigh = crate::util::run_strs("ip", &["-j", "neigh", "show"], Duration::from_secs(5)).unwrap_or_default();
        let hosts = self.hosts(fs, &ports, &neigh);
        (ports, hosts)
    }

    fn hosts(&mut self, fs: &Fs, ports: &[Limited], neigh: &str) -> HashSet<IpAddr> {
        let base = "/sys/class/net";
        for br in fs.list(base) {
            let members = fs.list(&format!("{base}/{br}/brif"));
            if members.is_empty() {
                continue;
            }
            let by_no: HashMap<u32, &String> = members
                .iter()
                .filter_map(|m| Some((u32::from_str_radix(fs.text(&format!("{base}/{m}/brport/port_no"))?.trim_start_matches("0x"), 16).ok()?, m)))
                .collect();
            for (mac, no) in parse_brforward(&fs.records(&format!("{base}/{br}/brforward"), 16)) {
                if let Some(p) = by_no.get(&no) {
                    self.seen.insert(mac, p.to_string());
                }
            }
        }
        let out = |p: &str| ports.iter().any(|l| l.port == p);
        // a port outside a bridge has its neighbours itself
        parse_neigh(neigh).into_iter().filter(|(_, dev, mac)| out(dev) || self.seen.get(mac).is_some_and(|p| out(p))).map(|n| n.0).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::super::fs::fixture::Tree;
    use super::super::tc::{Qdisc, Stats};
    use super::*;

    /// lan1 and lan5 of the board, with Wi-Fi in the same bridge.
    fn tree(name: &str) -> Tree {
        let t = Tree::new(name);
        for (d, index, link, kind) in [("eth0", 2, 2, ""), ("eth1", 3, 3, ""), ("eth2", 4, 4, ""), ("lan5", 10, 2, "DEVTYPE=dsa\n"), ("lan1", 11, 4, "DEVTYPE=dsa\n"), ("eth2.7", 12, 4, "DEVTYPE=vlan\n"), ("wlan0", 13, 13, "DEVTYPE=wlan\n"), ("lanbr0", 14, 14, "DEVTYPE=bridge\n")] {
            t.file(&format!("/sys/class/net/{d}/ifindex"), &index.to_string()).file(&format!("/sys/class/net/{d}/iflink"), &link.to_string()).file(&format!("/sys/class/net/{d}/uevent"), &format!("{kind}INTERFACE={d}\n"));
        }
        t.file("/sys/class/net/eth0/dsa/tagging", "mtk\n").file("/sys/class/net/eth2/dsa/tagging", "mxl862xx-8021q\n");
        for (d, no) in [("lan5", "0x1"), ("lan1", "0x2"), ("wlan0", "0x3")] {
            t.file(&format!("/sys/class/net/{d}/brport/port_no"), no).file(&format!("/sys/class/net/lanbr0/brif/{d}/x"), "");
        }
        let rec = |last: u8, port: u8, local: u8| [2, 0, 0, 0, 0, last, port, local, 0, 0, 0, 0, 0, 0, 0, 0];
        let fdb: Vec<u8> = [rec(1, 2, 0), rec(2, 3, 0), rec(3, 1, 0), rec(9, 2, 1)].concat();
        std::fs::write(t.dir.join("sys/class/net/lanbr0/brforward"), fdb).unwrap();
        t
    }
    const NEIGH: &str = r#"[{"dst":"192.168.200.10","dev":"lanbr0","lladdr":"02:00:00:00:00:01","state":["REACHABLE"]},{"dst":"fd20:20::10","dev":"lanbr0","lladdr":"02:00:00:00:00:01","state":["STALE"]},
        {"dst":"192.168.200.11","dev":"lanbr0","lladdr":"02:00:00:00:00:02"},{"dst":"192.168.200.12","dev":"lanbr0","lladdr":"02:00:00:00:00:03"},{"dst":"192.168.200.13","dev":"lanbr0","state":["FAILED"]},{"dst":"192.168.0.1","dev":"eth1","lladdr":"02:00:00:00:00:aa"}]"#;

    #[test]
    fn hosts_behind_a_foreign_switch() {
        let (t, mut r) = (tree("reach"), Reach::default());
        let fs = t.fs();
        let ports = foreign_ports(&fs);
        assert_eq!(ports, [Limited { port: "lan1".into(), conduit: "eth2".into(), tag: "mxl862xx-8021q".into() }], "not the MediaTek switch, not a VLAN on eth2");
        let want: HashSet<IpAddr> = ["192.168.200.10", "fd20:20::10"].iter().map(|a| a.parse().unwrap()).collect();
        assert_eq!(r.hosts(&fs, &ports, NEIGH), want, "not Wi-Fi, not lan5, not the WAN");
        // the bridge forgot the address, the connection is still there
        t.file("/sys/class/net/lanbr0/brforward", "");
        assert_eq!(r.hosts(&fs, &ports, NEIGH), want);
    }

    /// The real tables. In a network namespace with a host 10.0.0.2 behind port `lan1` of a bridge and
    /// 10.0.0.3 behind `lan5`; the addresses must be in the neighbour table.
    #[test]
    #[ignore]
    fn real_bridge_and_neighbours() {
        let neigh = crate::util::run_strs("ip", &["-j", "neigh", "show"], Duration::from_secs(5)).unwrap();
        let ports = [Limited { port: "lan1".into(), ..Default::default() }];
        let hosts = Reach::default().hosts(&Fs::new("/"), &ports, &neigh);
        assert_eq!(hosts, HashSet::from(["10.0.0.2".parse().unwrap()]), "{neigh}");
    }

    #[test]
    fn the_queues_overrule_the_driver_table() {
        let (t, mut r) = (tree("reach-learn"), Reach::default());
        let tc = |queue: f64, all: f64| Tc { qdiscs: vec![Qdisc { dev: "eth2".into(), root: true, dev_mbps: Some(all), st: Stats { mbps: Some(queue), ..Default::default() }, ..Default::default() }], ..Default::default() };
        assert_eq!(r.read(&t.fs(), Some(&tc(930.0, 940.0))).0.len(), 1, "the CPU sends it all");
        assert_eq!(r.read(&t.fs(), Some(&tc(0.1, 2.0))).0.len(), 1, "too little to judge");
        assert!(r.read(&t.fs(), Some(&tc(3.0, 940.0))).0.is_empty());
        assert!(r.read(&t.fs(), Some(&tc(1.0, 1.0))).0.is_empty(), "stays known while idle");
    }
}
