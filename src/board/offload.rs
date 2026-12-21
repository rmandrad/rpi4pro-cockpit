//! Hardware acceleration: flow offload (PPE), Wi-Fi offload (WED) and the crypto engine.
//!
//! What is *not* read, and why:
//! - `ppeN/{bind,entries}` only with `--offload-debugfs`. The PPE's flow counters are read-to-clear
//!   (`MTK_PPE_MIB_CFG_RD_CLR`) and `mtk_flow_offload_stats()` takes its deltas from the same read, so
//!   every look at those files removes bytes from conntrack's accounting of offloaded flows.
//! - `wedN/*info` only with the same flag: they read the Wi-Fi chip's DMA registers through WED.
//! - `mtketh/*` never: showing a QDMA queue writes the page-select register the driver uses.
//!
//! The default view comes from conntrack, where the kernel flags each offloaded flow.
use super::fs::Fs;
use super::nft::{self, Nft, NftReader};
use super::reach::{Limited, Reach};
use super::resolve::{Name, Names};
use super::tc::Tc;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::net::IpAddr;
use std::time::Duration;

#[derive(Serialize, Clone, Default, Debug)]
pub struct Offload {
    pub flows: Option<Flows>,
    /// switch ports the PPE cannot send to; offloaded connections of hosts there are `Path::Part`
    pub limited: Vec<Limited>,
    /// throughput by path, both directions, from the growth of conntrack's byte counts
    pub rates: Option<PathRates>,
    /// sysctl nf_conntrack_acct
    pub acct: Option<bool>,
    /// every flowtable reports offloaded bytes to conntrack; `None` = no flowtable or no nft
    pub counted: Option<bool>,
    pub nft: Option<Nft>,
    pub nft_error: Option<String>,
    /// offload work waiting in the kernel's queues: (add, delete, statistics)
    pub pending: Option<(i64, i64, i64)>,
    pub conntrack_count: Option<u64>,
    pub conntrack_max: Option<u64>,
    /// the mt7996e module parameter; `None` = module not loaded
    pub wed_enabled: Option<bool>,
    /// WED instances the Ethernet driver registered
    pub wed_units: usize,
    pub ppe_units: usize,
    pub ppe: Vec<Ppe>,
    pub wed: Vec<Wed>,
    pub crypto: Crypto,
}

#[derive(Serialize, Clone, Default, Debug, PartialEq)]
pub struct Flows {
    pub total: u64,
    /// in the PPE / one direction of it / in the software flow table / through the normal stack
    pub hw: u64,
    pub part: u64,
    pub sw: u64,
    pub slow: u64,
    pub by_proto: BTreeMap<String, u64>,
    /// conntrack accounting is on: connections have byte counts
    pub accounting: bool,
    /// every connection; served by `GET /api/connections`, not with the board state
    #[serde(skip)]
    pub conns: Vec<Conn>,
}

/// One conntrack entry; `bytes` / `packets` are both directions and need accounting.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Conn {
    pub proto: String,
    /// TCP state, or UNREPLIED
    pub state: Option<String>,
    pub src: String,
    pub dst: String,
    pub path: Path,
    pub bytes: Option<u64>,
    pub packets: Option<u64>,
    pub mbps: Option<f64>,
    /// bytes of the original and of the reply direction
    #[serde(skip)]
    pub(super) both: Option<(u64, u64)>,
    #[serde(skip)]
    pub(super) key: u64,
    /// the two hosts: sources of the original and of the reply direction, free of NAT
    #[serde(skip)]
    pub(super) hosts: [Option<IpAddr>; 2],
    /// address part of `dst`
    #[serde(skip)]
    pub(super) dst_ip: Option<IpAddr>,
}

#[derive(Serialize, Clone, Copy, Default, Debug, PartialEq)]
pub struct PathRates {
    pub hw: f64,
    pub part: f64,
    pub sw: f64,
    pub slow: f64,
}

impl Conn {
    #[allow(clippy::too_many_arguments)] // demo data: one argument per field that varies
    pub(super) fn demo(key: u64, proto: &str, state: Option<&str>, src: String, dst: String, path: Path, bytes: u64, mbps: f64) -> Self {
        let ip = |s: &str| s.parse::<std::net::SocketAddr>().ok().map(|a| a.ip());
        let (hosts, dst_ip) = ([ip(&src), ip(&dst)], ip(&dst));
        Self { proto: proto.into(), state: state.map(Into::into), src, dst, path, bytes: Some(bytes), packets: Some(bytes / 1100), mbps: Some(mbps), both: Some((bytes / 10, bytes - bytes / 10)), key, hosts, dst_ip }
    }
}

/// How the packets of a connection travel.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Path {
    /// in the PPE
    Hw,
    /// in the PPE one way, in the software flow table the other way
    Part,
    /// software flow table
    Sw,
    /// normal network stack
    Slow,
}

/// Identity of a connection: protocol and original tuple (the first of each key on the line).
fn flow_key(proto: &str, w: &[&str]) -> u64 {
    let mut h = DefaultHasher::new();
    proto.hash(&mut h);
    for k in ["src=", "dst=", "sport=", "dport=", "id=", "zone="] {
        w.iter().find(|x| x.starts_with(k)).hash(&mut h);
    }
    h.finish()
}

/// Mb/s per path since the previous reading. A connection that is new, or whose count restarted,
/// began within the interval and counts in full; what one carried after its last reading is lost
/// when it closes. All of an interval goes to the path the connection is on at its end.
#[derive(Default)]
struct PathMeter {
    prev: Option<(f64, HashMap<u64, u64>)>,
}

impl PathMeter {
    /// Also fills in the rate of each connection.
    fn step(&mut self, f: &mut Flows, now: f64) -> Option<PathRates> {
        let cur: HashMap<u64, u64> = f.conns.iter().filter_map(|c| Some((c.key, c.bytes?))).collect();
        let (at, old) = self.prev.replace((now, cur))?;
        if now <= at || !f.accounting {
            return None;
        }
        let mut sum = [0u64; 4];
        let r = |b: u64| (b as f64 * 8.0 / (now - at) / 1e3).round() / 1e3;
        for c in &mut f.conns {
            let Some(bytes) = c.bytes else { continue };
            let grown = bytes - old.get(&c.key).copied().filter(|b| *b <= bytes).unwrap_or(0);
            sum[c.path as usize] += grown;
            c.mbps = Some(r(grown));
        }
        Some(PathRates { hw: r(sum[0]), part: r(sum[1]), sw: r(sum[2]), slow: r(sum[3]) })
    }
}

impl Flows {
    /// Move offloaded connections of hosts that the PPE cannot send to from `Hw` to `Part`.
    fn split(&mut self, out_of_reach: &HashSet<IpAddr>) {
        for c in self.conns.iter_mut().filter(|c| c.path == Path::Hw && c.hosts.iter().flatten().any(|h| out_of_reach.contains(h))) {
            c.path = Path::Part;
            self.hw -= 1;
            self.part += 1;
        }
    }
}

/// `/proc/net/stat/nf_flowtable`: a header and one line per CPU.
pub fn parse_pending(t: &str) -> Option<(i64, i64, i64)> {
    let mut s = None;
    for l in t.lines().skip(1) {
        let v: Vec<i64> = l.split_whitespace().filter_map(|x| x.parse().ok()).collect();
        if let [a, d, st] = v[..] {
            let e = s.get_or_insert((0, 0, 0));
            *e = (e.0 + a, e.1 + d, e.2 + st);
        }
    }
    s
}

/// `/proc/net/nf_conntrack`, see `ct_seq_show()`.
pub fn parse_conntrack(t: &str) -> Flows {
    let mut f = Flows::default();
    for l in t.lines() {
        let w: Vec<&str> = l.split_whitespace().collect();
        let Some(proto) = w.get(2) else { continue };
        f.total += 1;
        *f.by_proto.entry(proto.to_string()).or_default() += 1;
        let path = if l.contains("[HW_OFFLOAD]") {
            f.hw += 1;
            Path::Hw
        } else if l.contains("[OFFLOAD]") {
            f.sw += 1;
            Path::Sw
        } else {
            f.slow += 1;
            Path::Slow
        };
        let all = |k: &str| w.iter().filter_map(|x| x.strip_prefix(k)).collect::<Vec<_>>();
        // one count per direction
        let sum = |k: &str| all(k).iter().filter_map(|b| b.parse::<u64>().ok()).reduce(|a, b| a + b);
        let bytes = sum("bytes=");
        let both = match all("bytes=")[..] {
            [a, b] => a.parse().ok().zip(b.parse().ok()),
            _ => None,
        };
        f.accounting |= bytes.is_some();
        // the first tuple is the original direction
        let end = |ip: &str, port: &str| {
            let a = all(ip).first().copied().unwrap_or("?").to_string();
            match all(port).first() {
                Some(p) if a.contains(':') => format!("[{a}]:{p}"),
                Some(p) => format!("{a}:{p}"),
                None => a,
            }
        };
        // "tcp 6 431999 ESTABLISHED src=...": the word before the first tuple; offloaded entries have no timeout
        let before = w.iter().position(|x| x.starts_with("src=")).and_then(|i| w.get(i.checked_sub(1)?));
        let state = before.filter(|s| s.len() > 3 && s.bytes().all(|b| b.is_ascii_uppercase() || b == b'_' || b.is_ascii_digit()) && s.bytes().any(|b| b.is_ascii_uppercase()));
        let state = if l.contains("[UNREPLIED]") { Some("UNREPLIED".to_string()) } else { state.map(|s| s.to_string()) };
        f.conns.push(Conn { proto: proto.to_string(), state, src: end("src=", "sport="), dst: end("dst=", "dport="), path, bytes, packets: sum("packets="), mbps: None, both, key: flow_key(proto, &w), hosts: [0, 1].map(|i| all("src=").get(i)?.parse().ok()), dst_ip: all("dst=").first().and_then(|a| a.parse().ok()) });
    }
    f
}

#[derive(Serialize, Clone, Default, Debug, PartialEq)]
pub struct Ppe {
    pub name: String,
    pub bound: u64,
    pub by_type: BTreeMap<String, u64>,
}

/// A connection as `GET /api/connections` lists it.
#[derive(Serialize)]
struct Row<'a> {
    #[serde(flatten)]
    conn: &'a Conn,
    #[serde(skip_serializing_if = "Option::is_none")]
    dst_name: Option<String>,
    /// `dst_name` is from a reverse lookup, not a name somebody asked for
    #[serde(skip_serializing_if = "Option::is_none")]
    dst_name_reverse: Option<bool>,
}

/// The connections of one path (all without one) whose addresses, protocol, state or name contain
/// `query`, busiest first, as JSON: how many match, and the first `limit` of them. Names that are
/// missing in those are looked up for the next call.
pub fn connections_json(conns: &[Conn], path: Option<Path>, query: &str, limit: usize, names: Option<&Names>) -> String {
    let q = query.trim().to_lowercase();
    let name = |c: &Conn| -> Option<Name> { names?.get(&c.dst_ip?) };
    let hit = |c: &&Conn| {
        path.is_none_or(|p| p == c.path)
            && (q.is_empty() || [c.src.as_str(), &c.dst, &c.proto, c.state.as_deref().unwrap_or("")].iter().any(|s| s.to_lowercase().contains(&q)) || name(c).is_some_and(|n| n.name.contains(&q)))
    };
    let mut v: Vec<&Conn> = conns.iter().filter(hit).collect();
    v.sort_by(|a, b| b.mbps.unwrap_or(0.0).total_cmp(&a.mbps.unwrap_or(0.0)).then(b.bytes.cmp(&a.bytes)).then_with(|| a.src.cmp(&b.src)));
    let shown = &v[..v.len().min(limit)];
    if let Some(n) = names {
        n.want(shown.iter().filter_map(|c| c.dst_ip));
    }
    let items: Vec<Row> = shown
        .iter()
        .map(|c| {
            let n = name(c);
            Row { conn: c, dst_name_reverse: n.as_ref().map(|n| n.reverse), dst_name: n.map(|n| n.name) }
        })
        .collect();
    serde_json::json!({"matching": v.len(), "names": names.is_some(), "items": items}).to_string()
}

/// `ppeN/bind`: "0012a BND IPv4 5T orig=... new=... packets=1 bytes=2"
pub fn parse_ppe(name: &str, t: &str) -> Ppe {
    let mut p = Ppe { name: name.into(), ..Default::default() };
    for l in t.lines() {
        let Some((head, _)) = l.split_once(" orig=") else { continue };
        let Some((_, ty)) = head.split_once(" BND ") else { continue };
        p.bound += 1;
        *p.by_type.entry(ty.trim().to_string()).or_default() += 1;
    }
    p
}

#[derive(Serialize, Clone, Default, Debug, PartialEq)]
pub struct Wed {
    pub name: String,
    /// a Wi-Fi device is attached to this unit
    pub attached: bool,
    pub rings: Vec<Ring>,
}

#[derive(Serialize, Clone, Default, Debug, PartialEq)]
pub struct Ring {
    pub name: String,
    pub size: u32,
    pub cidx: u32,
    pub didx: u32,
}

/// Rings of `wedN/txinfo`: "<name> CNT   00000800", then CIDX and DIDX.
pub fn parse_wed(name: &str, t: &str) -> Wed {
    let mut w = Wed { name: name.into(), attached: !t.trim().is_empty(), rings: vec![] };
    for l in t.lines() {
        let Some((key, val)) = l.trim_end().rsplit_once(' ') else { continue };
        let Ok(v) = u32::from_str_radix(val, 16) else { continue };
        let Some((ring, field)) = key.trim_end().rsplit_once(' ') else { continue };
        match field {
            "CNT" => w.rings.push(Ring { name: ring.trim().into(), size: v, ..Default::default() }),
            "CIDX" | "DIDX" => {
                if let Some(r) = w.rings.last_mut().filter(|r| r.name == ring.trim()) {
                    if field == "CIDX" { r.cidx = v } else { r.didx = v }
                }
            }
            _ => {}
        }
    }
    w.rings.retain(|r| r.size > 0);
    w
}

#[derive(Serialize, Clone, Default, Debug, PartialEq)]
pub struct Crypto {
    /// the EIP-197 driver is bound to its device
    pub bound: bool,
    /// algorithms it registered, and how many of them something holds right now
    pub algs: usize,
    pub in_use: Vec<String>,
    /// which driver the kernel would pick for common IPsec transforms: (algorithm, driver)
    pub preferred: Vec<(String, String)>,
    pub irqs: Option<u64>,
    pub irq_per_s: Option<f64>,
}

pub fn parse_crypto(t: &str) -> Crypto {
    let mut c = Crypto::default();
    let mut best: BTreeMap<String, (i64, String)> = BTreeMap::new();
    for block in t.split("\n\n") {
        let g = |k: &str| block.lines().find_map(|l| l.split_once(':').filter(|(n, _)| n.trim() == k).map(|x| x.1.trim()));
        let (Some(name), Some(drv)) = (g("name"), g("driver")) else { continue };
        if drv.starts_with("safexcel-") {
            c.algs += 1;
            // a registered algorithm holds one reference itself
            if g("refcnt").and_then(|r| r.parse::<u32>().ok()).is_some_and(|r| r > 1) {
                c.in_use.push(name.to_string());
            }
        }
        if ["rfc4106(gcm(aes))", "authenc(hmac(sha256),cbc(aes))", "gcm(aes)"].contains(&name) && g("internal") != Some("yes") {
            let prio = g("priority").and_then(|p| p.parse().ok()).unwrap_or(0);
            let e = best.entry(name.to_string()).or_insert((i64::MIN, String::new()));
            if prio > e.0 {
                *e = (prio, drv.to_string());
            }
        }
    }
    c.preferred = best.into_iter().map(|(k, v)| (k, v.1)).collect();
    c
}

#[derive(Default)]
pub struct OffloadReader {
    prev_irq: Option<(f64, u64)>,
    meter: PathMeter,
    nft: NftReader,
    reach: Reach,
}

impl OffloadReader {
    /// `tc`: the queues of the previous reading.
    pub fn read(&mut self, fs: &Fs, deep: bool, tc: Option<&Tc>, now: f64) -> Offload {
        let dbg = "/sys/kernel/debug";
        let units = |p: &str| fs.list(dbg).into_iter().filter(|n| n.strip_prefix(p).is_some_and(|x| !x.is_empty() && x.bytes().all(|b| b.is_ascii_digit()))).collect::<Vec<_>>();
        let (ppes, weds) = (units("ppe"), units("wed"));
        let mut crypto = parse_crypto(&fs.text("/proc/crypto").unwrap_or_default());
        crypto.bound = fs.list("/sys/bus/platform/drivers/crypto-safexcel").iter().any(|n| n.contains("crypto"));
        crypto.irqs = fs.text("/proc/interrupts").and_then(|t| super::soc::irq_count(&t, "15600000.crypto"));
        if let Some(n) = crypto.irqs {
            crypto.irq_per_s = self.prev_irq.filter(|p| now > p.0).and_then(|p| Some((n.checked_sub(p.1)? as f64 / (now - p.0)).round()));
            self.prev_irq = Some((now, n));
        }
        let ct = "/proc/sys/net/netfilter/nf_conntrack";
        let mut flows = fs.text("/proc/net/nf_conntrack").map(|t| parse_conntrack(&t));
        let (limited, hosts) = self.reach.read(fs, tc);
        if let Some(f) = &mut flows {
            f.split(&hosts);
        }
        let rates = flows.as_mut().and_then(|f| self.meter.step(f, now));
        // listing does not reset anything; -t leaves out set contents, which can be large
        let (nft, nft_error) = match fs.is_live().then(|| crate::util::run_strs("nft", &["-t", "list", "ruleset"], Duration::from_secs(5))) {
            Some(Ok(t)) => {
                let mut n = nft::parse(&t);
                self.nft.rates(&mut n, now);
                (Some(n), None)
            }
            Some(Err(e)) => (None, Some(e)),
            None => (None, None),
        };
        Offload {
            flows,
            limited,
            rates,
            acct: fs.num::<u32>(&format!("{ct}_acct")).map(|v| v != 0),
            counted: nft.as_ref().filter(|n| !n.flowtables.is_empty()).map(|n| n.flowtables.iter().all(|f| f.counter)),
            nft,
            nft_error,
            pending: fs.text("/proc/net/stat/nf_flowtable").and_then(|t| parse_pending(&t)),
            conntrack_count: fs.num(&format!("{ct}_count")),
            conntrack_max: fs.num(&format!("{ct}_max")),
            wed_enabled: fs.text("/sys/module/mt7996e/parameters/wed_enable").map(|v| v == "Y" || v == "1"),
            wed_units: weds.len(),
            ppe_units: ppes.len(),
            ppe: if deep { ppes.iter().filter_map(|n| Some(parse_ppe(n, &fs.text(&format!("{dbg}/{n}/bind"))?))).collect() } else { vec![] },
            wed: if deep { weds.iter().filter_map(|n| Some(parse_wed(n, &fs.text(&format!("{dbg}/{n}/txinfo"))?))).collect() } else { vec![] },
            crypto,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::fs::fixture::Tree;
    use super::*;

    #[test]
    fn conntrack_paths_and_top_flows() {
        let f = parse_conntrack(
            "ipv4     2 tcp      6 src=192.168.1.10 dst=1.1.1.1 sport=5000 dport=443 packets=10 bytes=1000 src=1.1.1.1 dst=9.9.9.9 sport=443 dport=5000 packets=20 bytes=90000 [HW_OFFLOAD] mark=0 use=3\n\
             ipv4     2 udp      17 src=192.168.1.11 dst=8.8.8.8 sport=53 dport=53 packets=1 bytes=60 [UNREPLIED] src=8.8.8.8 dst=9.9.9.9 sport=53 dport=53 packets=0 bytes=0 mark=0 use=2\n\
             ipv6     10 tcp      6 src=fd00::1 dst=2001:db8::1 sport=1 dport=2 packets=1 bytes=5 src=2001:db8::1 dst=fd00::1 sport=2 dport=1 packets=1 bytes=5 [OFFLOAD] mark=0 use=2\n",
        );
        assert_eq!((f.total, f.hw, f.sw, f.slow, f.accounting), (3, 1, 1, 1, true));
        let c = &f.conns;
        assert_eq!((c[0].bytes, c[0].packets, c[0].path, c[0].dst.as_str()), (Some(91000), Some(30), Path::Hw, "1.1.1.1:443"));
        assert_eq!((c[0].state.as_deref(), c[1].state.as_deref(), c[2].src.as_str()), (None, Some("UNREPLIED"), "[fd00::1]:1"));
        assert_eq!(f.by_proto["tcp"], 2);
    }

    #[test]
    fn connections_the_ppe_carries_one_way() {
        let line = |src: &str, peer: &str, bytes: u64, flag: &str| format!("ipv4 2 tcp 6 src={src} dst=1.1.1.1 sport=1 dport=443 packets=1 bytes={bytes} src={peer} dst=9.9.9.9 sport=443 dport=1 packets=1 bytes=0 {flag} mark=0 use=1\n");
        let table = |b: u64| line("192.168.200.10", "1.1.1.1", b, "[HW_OFFLOAD]") + &line("192.168.200.11", "1.1.1.1", b, "[HW_OFFLOAD]") + &line("192.168.200.10", "1.1.1.2", b, "[OFFLOAD]")
            // published port: the host behind the switch is the one that replies
            + &line("8.8.8.8", "192.168.200.10", b, "[HW_OFFLOAD]")
            + "ipv6 10 udp 17 src=fd20:0020:0000:0000:0000:0000:0000:0010 dst=2001:db8::1 sport=1 dport=443 packets=1 bytes=5 src=2001:db8::1 dst=fd20:0020:0000:0000:0000:0000:0000:0010 sport=443 dport=1 packets=1 bytes=5 [HW_OFFLOAD] mark=0 use=1\n";
        let far: HashSet<IpAddr> = ["192.168.200.10", "fd20:20::10"].iter().map(|a| a.parse().unwrap()).collect();
        let mut m = PathMeter::default();
        let mut step = |t, b| {
            let mut f = parse_conntrack(&table(b));
            f.split(&far);
            let r = m.step(&mut f, t);
            (f, r)
        };
        step(0.0, 0);
        let (f, r) = step(10.0, 1_250_000);
        assert_eq!((f.total, f.hw, f.part, f.sw, f.slow), (5, 1, 3, 1, 0));
        assert_eq!(r.unwrap(), PathRates { hw: 1.0, part: 2.0, sw: 1.0, slow: 0.0 });
        assert!(connections_json(&f.conns, Some(Path::Part), "", 9, None).contains(r#""path":"part""#));
    }

    #[test]
    fn connection_list_works_without_accounting() {
        let f = parse_conntrack(
            "ipv4     2 tcp      6 431999 ESTABLISHED src=192.168.1.9 dst=10.0.0.1 sport=50000 dport=22 src=10.0.0.1 dst=192.168.1.9 sport=22 dport=50000 [ASSURED] mark=0 use=1\n\
             ipv4     2 tcp      6 src=192.168.1.10 dst=1.1.1.1 sport=5000 dport=443 src=1.1.1.1 dst=9.9.9.9 sport=443 dport=5000 [HW_OFFLOAD] mark=0 use=3\n\
             ipv4     2 icmp     1 29 src=192.168.1.10 dst=8.8.8.8 type=8 code=0 id=7 src=8.8.8.8 dst=192.168.1.10 type=0 code=0 id=7 mark=0 use=1\n",
        );
        let get = |p, q: &str, n| serde_json::from_str::<serde_json::Value>(&connections_json(&f.conns, p, q, n, None)).unwrap();
        assert_eq!(get(None, "", 2)["matching"], 3);
        assert_eq!(get(None, "", 2)["items"].as_array().unwrap().len(), 2);
        let hw = get(Some(Path::Hw), "", 9);
        assert_eq!((&hw["matching"], &hw["items"][0]["dst"], &hw["items"][0]["path"]), (&1.into(), &"1.1.1.1:443".into(), &"hw".into()));
        assert!(hw["items"][0]["bytes"].is_null() && hw["items"][0]["state"].is_null());
        assert_eq!(get(Some(Path::Slow), "established", 9)["items"][0]["state"], "ESTABLISHED");
        assert_eq!(get(None, "192.168.1.10", 9)["matching"], 2);
    }

    #[test]
    fn connections_are_found_by_name() {
        let line = |dst: &str| format!("ipv4 2 tcp 6 src=192.168.1.9 dst={dst} sport=5 dport=443 src={dst} dst=9.9.9.9 sport=443 dport=5 mark=0 use=1\n");
        let f = parse_conntrack(&["203.0.113.5", "198.51.100.5", "10.0.0.1"].map(line).concat());
        let names = Names::demo();
        let get = |q: &str, n| serde_json::from_str::<serde_json::Value>(&connections_json(&f.conns, None, q, 9, n)).unwrap();
        let r = get("WWW5.example", Some(&names));
        assert_eq!((&r["matching"], &r["items"][0]["dst"], &r["items"][0]["dst_name"], &r["items"][0]["dst_name_reverse"]), (&1.into(), &"203.0.113.5:443".into(), &"www5.example.com".into(), &false.into()));
        assert_eq!(get("deploy.static", Some(&names))["items"][0]["dst_name_reverse"], true);
        assert!(get("10.0.0.1", Some(&names))["items"][0].get("dst_name").is_none());
        assert_eq!((&get("www5", None)["matching"], &get("", None)["names"]), (&0.into(), &false.into()));
    }

    #[test]
    fn throughput_by_path() {
        let line = |port: u32, bytes: u64, flag: &str| format!("ipv4     2 tcp      6 src=10.0.0.2 dst=1.1.1.1 sport={port} dport=443 packets=1 bytes={bytes} src=1.1.1.1 dst=9.9.9.9 sport=443 dport={port} packets=1 bytes=0 {flag}mark=0 use=3\n");
        let mut m = PathMeter::default();
        let step = |m: &mut PathMeter, t: f64, s: String| m.step(&mut parse_conntrack(&s), t);
        assert_eq!(step(&mut m, 0.0, line(1, 5_000_000_000, "[HW_OFFLOAD] ") + &line(2, 1000, "") + &line(3, 9_000_000, "")), None, "old volume is not a rate");
        // 1 grew by 125 MB in hardware, 2 closed, 3 is a new connection on the same tuple, 4 is new
        let r = step(&mut m, 10.0, line(1, 5_125_000_000, "[HW_OFFLOAD] ") + &line(3, 1_250_000, "") + &line(4, 2_500_000, "[OFFLOAD] ")).unwrap();
        assert_eq!(r, PathRates { hw: 100.0, part: 0.0, sw: 2.0, slow: 1.0 });
        // without accounting there is nothing to say, which is not the same as zero
        assert_eq!(step(&mut m, 20.0, "ipv4 2 tcp 6 src=a dst=b sport=1 dport=2 src=b dst=a sport=2 dport=1 mark=0 use=1\n".into()), None);
        assert_eq!(parse_pending("wq_add   wq_del   wq_stats\n       1        0        3\n       2        0       -1\n"), Some((3, 0, 2)));
    }

    #[test]
    fn the_counting_debugfs_files_stay_closed_by_default() {
        let t = Tree::new("offload");
        t.file("sys/kernel/debug/ppe0/bind", "0012a BND IPv4 5T orig=10.0.0.2:1->1.1.1.1:2 new=9.9.9.9:1->1.1.1.1:2 eth=.. packets=1 bytes=2\n00200 BND IPv6 5T orig=fd00::1:1->fd00::2:2 eth=.. packets=1 bytes=2\n");
        t.file("sys/kernel/debug/wed0/txinfo", "======== WED TX:\nWED_TX_MIB(0)                    00000010\nWED_RING_TX(0) BASE              4a000000\nWED_RING_TX(0) CNT               00000800\nWED_RING_TX(0) CIDX              00000012\nWED_RING_TX(0) DIDX              00000010\n");
        t.file("sys/kernel/debug/wed1/txinfo", "").file("sys/module/mt7996e/parameters/wed_enable", "N\n");
        let o = OffloadReader::default().read(&t.fs(), false, None, 1.0);
        assert!(o.ppe.is_empty() && o.wed.is_empty());
        assert_eq!((o.ppe_units, o.wed_units, o.wed_enabled), (1, 2, Some(false)));
        let o = OffloadReader::default().read(&t.fs(), true, None, 1.0);
        assert_eq!((o.ppe[0].bound, o.ppe[0].by_type["IPv4 5T"]), (2, 1));
        assert_eq!(o.wed[0].rings, [Ring { name: "WED_RING_TX(0)".into(), size: 2048, cidx: 18, didx: 16 }]);
        assert!(o.wed[0].attached && !o.wed[1].attached);
    }

    #[test]
    fn crypto_engine_use_and_preference() {
        let b = |n: &str, d: &str, p: u32, r: u32| format!("name         : {n}\ndriver       : {d}\nmodule       : m\npriority     : {p}\nrefcnt       : {r}\nselftest     : passed\ninternal     : no\ntype         : aead\n");
        let c = parse_crypto(&[b("rfc4106(gcm(aes))", "safexcel-rfc4106-gcm-aes", 300, 3), b("rfc4106(gcm(aes))", "rfc4106-gcm-aes-ce", 200, 1), b("cbc(aes)", "safexcel-cbc-aes", 300, 1)].join("\n"));
        assert_eq!((c.algs, c.in_use.clone()), (2, vec!["rfc4106(gcm(aes))".to_string()]));
        assert_eq!(c.preferred, [("rfc4106(gcm(aes))".to_string(), "safexcel-rfc4106-gcm-aes".to_string())]);
    }
}
