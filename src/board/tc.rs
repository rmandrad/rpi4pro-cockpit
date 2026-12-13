//! Traffic control: the queues in front of each interface, shaping classes and filters (`tc -s -j`).
//!
//! Only what the CPU sends passes here. The PPE hands packets of offloaded connections straight to
//! the Ethernet DMA or the Wi-Fi chip, past the qdiscs and past software filters. So the rate of a
//! port's queue against the rate of the port is the part of its traffic that the CPU forwarded.
use super::fs::Fs;
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::time::Duration;

/// Interfaces with a history of drops and backlog.
const MAX_TRACKED: usize = 16;
/// Qdiscs whose classes are configuration. Others (fq_codel, cake, mq) invent theirs per flow or queue.
const CLASSFUL: [&str; 7] = ["htb", "hfsc", "drr", "qfq", "ets", "prio", "cbq"];

#[derive(Serialize, Clone, Default, Debug)]
pub struct Tc {
    /// without `noqueue`
    pub qdiscs: Vec<Qdisc>,
    pub classes: Vec<Class>,
    pub filters: Vec<Filter>,
}

#[derive(Serialize, Clone, Default, Debug, PartialEq)]
pub struct Stats {
    pub bytes: u64,
    pub packets: u64,
    pub drops: u64,
    pub overlimits: u64,
    pub requeues: u64,
    /// waiting now: bytes and packets
    pub backlog: u64,
    pub qlen: u64,
    pub mbps: Option<f64>,
    pub drop_pm: Option<f64>,
}

#[derive(Serialize, Clone, Default, Debug)]
pub struct Qdisc {
    pub dev: String,
    pub kind: String,
    pub handle: String,
    pub parent: Option<String>,
    pub root: bool,
    /// the settings that matter, in words
    pub setup: String,
    /// root only: what the interface has sent in all, hardware forwarding included, and its rate over
    /// the same interval as the queue's own
    pub dev_bytes: Option<u64>,
    pub dev_mbps: Option<f64>,
    /// packets marked instead of dropped (ECN)
    pub marked: Option<u64>,
    #[serde(flatten)]
    pub st: Stats,
}

#[derive(Serialize, Clone, Default, Debug)]
pub struct Class {
    pub dev: String,
    pub kind: String,
    pub handle: String,
    pub parent: Option<String>,
    pub rate_mbps: Option<f64>,
    pub ceil_mbps: Option<f64>,
    #[serde(flatten)]
    pub st: Stats,
}

#[derive(Serialize, Clone, Default, Debug)]
pub struct Filter {
    pub dev: String,
    /// "ingress", "egress" or the qdisc it belongs to
    pub hook: String,
    pub kind: String,
    pub pref: u64,
    pub protocol: String,
    pub matches: String,
    pub action: String,
    /// `None` = the filter type does not say
    pub in_hw: Option<bool>,
    /// `None` = it has no action that counts
    pub st: Option<Stats>,
}

fn s(v: &Value, k: &str) -> String {
    v[k].as_str().unwrap_or("").to_string()
}

fn stats(v: &Value) -> Stats {
    let n = |k: &str| v[k].as_u64().unwrap_or(0);
    Stats { bytes: n("bytes"), packets: n("packets"), drops: n("drops"), overlimits: n("overlimits"), requeues: n("requeues"), backlog: n("backlog"), qlen: n("qlen"), ..Default::default() }
}

fn list(t: &str) -> Result<Vec<Value>, String> {
    if t.trim().is_empty() {
        return Ok(vec![]);
    }
    serde_json::from_str(t).map_err(|e| format!("tc answered with invalid JSON: {e}"))
}

/// tc prints rates in bytes per second.
fn mbit(v: &Value) -> Option<f64> {
    v.as_f64().map(|b| (b * 8.0 / 1e3).round() / 1e3)
}

fn setup(kind: &str, o: &Value) -> String {
    let mut w = vec![];
    if let Some(r) = mbit(&o["bandwidth"]).or_else(|| mbit(&o["rate"])) {
        w.push(format!("{r} Mb/s"));
    } else if o["bandwidth"] == "unlimited" {
        w.push("no rate limit".into());
    }
    if kind == "cake" {
        w.extend([s(o, "diffserv"), s(o, "flowmode")].into_iter().filter(|x| !x.is_empty()));
    }
    // in microseconds; the kernel's 5 ms comes back as 4999
    if let Some(t) = o["target"].as_f64() {
        w.push(format!("target {} ms", (t / 100.0).round() / 10.0));
    }
    if let Some(l) = o["limit"].as_u64() {
        w.push(format!("limit {l} packets"));
    }
    if let Some(d) = o["default"].as_str() {
        w.push(format!("default class {}", d.trim_start_matches("0x")));
    }
    w.join(", ")
}

pub fn parse_qdiscs(t: &str) -> Result<Vec<Qdisc>, String> {
    let one = |v: &Value| Qdisc {
        dev: s(v, "dev"),
        kind: s(v, "kind"),
        handle: s(v, "handle"),
        parent: v["parent"].as_str().map(String::from),
        root: v["root"] == true,
        setup: setup(&s(v, "kind"), &v["options"]),
        marked: v["ecn_mark"].as_u64().or_else(|| Some(v["tins"].as_array()?.iter().filter_map(|t| t["ecn_mark"].as_u64()).sum())),
        st: stats(v),
        ..Default::default()
    };
    Ok(list(t)?.iter().map(one).filter(|q| q.kind != "noqueue").collect())
}

pub fn parse_classes(dev: &str, t: &str) -> Result<Vec<Class>, String> {
    let one = |v: &Value| Class {
        dev: dev.into(),
        kind: s(v, "class"),
        handle: s(v, "handle"),
        parent: v["parent"].as_str().map(String::from),
        rate_mbps: mbit(&v["rate"]),
        ceil_mbps: mbit(&v["ceil"]),
        st: stats(&v["stats"]),
    };
    Ok(list(t)?.iter().map(one).filter(|c| CLASSFUL.contains(&c.kind.as_str())).collect())
}

/// "ip_proto udp, dst_port 53"
fn words(v: &Value) -> String {
    let plain = |x: &Value| x.as_str().map_or_else(|| x.to_string(), String::from);
    v.as_object().map_or(String::new(), |o| o.iter().filter(|x| x.1 != "").map(|(k, x)| format!("{k} {}", plain(x))).collect::<Vec<_>>().join(", "))
}

pub fn parse_filters(dev: &str, hook: &str, t: &str) -> Result<Vec<Filter>, String> {
    let mut out = vec![];
    for v in list(t)? {
        let o = &v["options"];
        let acts: Vec<&Value> = o["actions"].as_array().into_iter().flatten().collect();
        // the first entry of each filter is only its header, as are u32's hash tables
        if o.is_null() || (acts.is_empty() && o["flowid"].is_null() && o["classid"].is_null() && o["bpf_name"].is_null()) {
            continue;
        }
        let act = |a: &&Value| match a["control_action"]["type"].as_str() {
            Some(c) if a["kind"] == "gact" => c.to_string(),
            _ => [s(a, "kind"), s(a, "mirred_action"), s(a, "direction"), s(a, "to_dev")].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" "),
        };
        let mut action: Vec<String> = acts.iter().map(act).collect();
        action.extend(o["flowid"].as_str().or(o["classid"].as_str()).map(|c| format!("class {c}")));
        let name = s(o, "bpf_name");
        // u32 compares raw header bytes
        let m = &o["match"];
        let raw = if m["off"].is_null() { words(m) } else { format!("{}/{} at byte {}", s(m, "value"), s(m, "mask"), m["off"]) };
        let keys = words(&o["keys"]);
        let matches = [name, keys, raw].into_iter().find(|x| !x.is_empty()).unwrap_or_else(|| if v["kind"] == "matchall" { "everything".into() } else { String::new() });
        out.push(Filter {
            dev: dev.into(),
            hook: if hook.is_empty() { v["parent"].as_str().unwrap_or("root").to_string() } else { hook.into() },
            kind: s(&v, "kind"),
            pref: v["pref"].as_u64().unwrap_or(0),
            protocol: s(&v, "protocol"),
            matches,
            action: action.join(", then "),
            in_hw: if o["in_hw"] == true { Some(true) } else if o["not_in_hw"] == true { Some(false) } else { None },
            st: acts.iter().find(|a| a["stats"].is_object()).map(|a| stats(&a["stats"])),
        });
    }
    Ok(out)
}

#[derive(Default)]
pub struct TcReader {
    prev: HashMap<String, (u64, u64)>,
    at: f64,
}

impl TcReader {
    pub fn read(&mut self, fs: &Fs, now: f64) -> Result<Option<Tc>, String> {
        if !fs.is_live() {
            return Ok(None);
        }
        let tc = |args: &[&str]| crate::util::run_strs("tc", &[&["-s", "-j"], args].concat(), Duration::from_secs(5));
        let mut t = Tc { qdiscs: parse_qdiscs(&tc(&["qdisc", "show"])?)?, ..Default::default() };
        for q in t.qdiscs.iter_mut().filter(|q| q.root) {
            q.dev_bytes = fs.num(&format!("/sys/class/net/{}/statistics/tx_bytes", q.dev));
        }
        let mut devs: Vec<(String, bool, bool)> = vec![]; // name, has classes, has the ingress / egress hooks
        for q in &t.qdiscs {
            let (classes, hooks) = (CLASSFUL.contains(&q.kind.as_str()), q.kind == "clsact" || q.kind == "ingress");
            match devs.iter_mut().find(|d| d.0 == q.dev) {
                Some(d) => (d.1, d.2) = (d.1 || classes, d.2 || hooks),
                None => devs.push((q.dev.clone(), classes, hooks)),
            }
        }
        // an interface can go away between two commands: leave out what it had, keep the rest
        for (d, classes, hooks) in &devs {
            if *classes {
                t.classes.extend(tc(&["class", "show", "dev", d]).and_then(|x| parse_classes(d, &x)).unwrap_or_default());
                t.filters.extend(tc(&["filter", "show", "dev", d]).and_then(|x| parse_filters(d, "", &x)).unwrap_or_default());
            }
            for h in ["ingress", "egress"].iter().filter(|_| *hooks) {
                t.filters.extend(tc(&["filter", "show", "dev", d, h]).and_then(|x| parse_filters(d, h, &x)).unwrap_or_default());
            }
        }
        self.rates(&mut t, now);
        Ok(Some(t))
    }

    fn rates(&mut self, t: &mut Tc, now: f64) {
        let dt = now - self.at;
        let (mut cur, prev) = (HashMap::new(), std::mem::take(&mut self.prev));
        let mut step = |key: String, st: &mut Stats| {
            // equal filters have nothing to tell them apart but their order
            let key = (0..).map(|i| format!("{key}|{i}")).find(|k| !cur.contains_key(k)).unwrap();
            let old = prev.get(&key).filter(|_| dt > 0.0);
            st.mbps = old.and_then(|p| st.bytes.checked_sub(p.0)).map(|d| (d as f64 * 8.0 / dt / 1e3).round() / 1e3);
            st.drop_pm = old.and_then(|p| st.drops.checked_sub(p.1)).map(|d| (d as f64 * 600.0 / dt).round() / 10.0);
            cur.insert(key, (st.bytes, st.drops));
        };
        for q in &mut t.qdiscs {
            step(format!("q|{}|{}|{:?}|{}", q.dev, q.kind, q.parent, q.handle), &mut q.st);
            if let Some(bytes) = q.dev_bytes {
                let mut dev = Stats { bytes, ..Default::default() };
                step(format!("d|{}", q.dev), &mut dev);
                q.dev_mbps = dev.mbps;
            }
        }
        for c in &mut t.classes {
            step(format!("c|{}|{}", c.dev, c.handle), &mut c.st);
        }
        for f in &mut t.filters {
            let key = format!("f|{}|{}|{}|{}|{}", f.dev, f.hook, f.pref, f.matches, f.action);
            if let Some(st) = &mut f.st {
                step(key, st);
            }
        }
        (self.prev, self.at) = (cur, now);
    }
}

/// `tc:<dev>:drop` (per minute) and `tc:<dev>:backlog` (kB) of each interface's root queue, which
/// includes the queues below it. Not for the interfaces of containers: their names come and go.
pub fn history(t: &Tc) -> Vec<(String, f64)> {
    let mut v = vec![];
    for q in t.qdiscs.iter().filter(|q| q.root && !q.dev.starts_with("veth")).take(MAX_TRACKED) {
        v.extend(q.st.drop_pm.map(|d| (format!("tc:{}:drop", q.dev), d)));
        v.push((format!("tc:{}:backlog", q.dev), q.st.backlog as f64 / 1e3));
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    // printed by iproute2 7.3.0 for a setup in a network namespace, shortened
    const QDISCS: &str = r#"[{"kind":"noqueue","handle":"0:","dev":"d1","root":true,"options":{},"bytes":0,"packets":0,"drops":0,"overlimits":0,"requeues":0,"backlog":0,"qlen":0},
        {"kind":"htb","handle":"1:","dev":"d0","root":true,"refcnt":5,"options":{"r2q":10,"default":"0x20","direct_packets_stat":0,"direct_qlen":1000},"bytes":510,"packets":7,"drops":2,"overlimits":0,"requeues":0,"backlog":3000,"qlen":2},
        {"kind":"fq_codel","handle":"20:","dev":"d0","parent":"1:20","options":{"limit":10240,"flows":1024,"quantum":1514,"target":4999,"interval":99999,"ecn":true},"bytes":510,"packets":7,"drops":2,"overlimits":0,"requeues":0,"backlog":0,"qlen":0,"ecn_mark":3},
        {"kind":"cake","handle":"8001:","dev":"d2","root":true,"options":{"bandwidth":6250000,"diffserv":"diffserv3","flowmode":"triple-isolate"},"bytes":0,"packets":0,"drops":0,"tins":[{"ecn_mark":1},{"ecn_mark":4}]}]"#;
    const CLASSES: &str = r#"[{"class":"htb","handle":"1:10","parent":"1:1","leaf":"0x10","prio":0,"rate":7500000,"ceil":12500000,"stats":{"bytes":9,"packets":1,"drops":0}},
        {"class":"fq_codel","handle":"20:3f4","parent":"20:","stats":{"drops":0,"deficit":1424}}]"#;
    const U32: &str = r#"[{"parent":"1:","protocol":"ip","pref":1,"kind":"u32","chain":0},{"parent":"1:","protocol":"ip","pref":1,"kind":"u32","chain":0,"options":{"fh":"800:","ht_divisor":1}},
        {"parent":"1:","protocol":"ip","pref":1,"kind":"u32","chain":0,"options":{"fh":"800::800","order":2048,"key_ht":"800","bkt":"0","flowid":"1:10","not_in_hw":true,"rule_hit":0,"success":0,"match":{"value":"35","mask":"ffff","offmask":"","off":20},"success":0}}]"#;
    const FLOWER: &str = r#"[{"protocol":"ip","pref":5,"kind":"flower","chain":0},{"protocol":"ip","pref":5,"kind":"flower","chain":0,"options":{"handle":1,"keys":{"eth_type":"ipv4","ip_proto":"udp","dst_port":53},"in_hw":true,
        "actions":[{"order":1,"kind":"gact","control_action":{"type":"drop"},"stats":{"bytes":600,"packets":10,"drops":10}}]}}]"#;

    #[test]
    fn queues_and_classes() {
        let q = parse_qdiscs(QDISCS).unwrap();
        assert_eq!(q.iter().map(|q| q.kind.as_str()).collect::<Vec<_>>(), ["htb", "fq_codel", "cake"]);
        assert_eq!((q[0].root, q[0].st.backlog, q[0].setup.as_str()), (true, 3000, "default class 20"));
        assert_eq!((q[1].parent.as_deref(), q[1].marked, q[1].setup.as_str()), (Some("1:20"), Some(3), "target 5 ms, limit 10240 packets"));
        assert_eq!((q[2].marked, q[2].setup.as_str()), (Some(5), "50 Mb/s, diffserv3, triple-isolate"));
        let c = parse_classes("d0", CLASSES).unwrap();
        assert_eq!((c.len(), c[0].rate_mbps, c[0].ceil_mbps, c[0].st.bytes), (1, Some(60.0), Some(100.0), 9), "fq_codel's flows are no classes to show");
        assert!(parse_qdiscs("").unwrap().is_empty() && parse_qdiscs("[{").is_err());
    }

    #[test]
    fn filters() {
        let f = parse_filters("d0", "", U32).unwrap();
        assert_eq!(f[0].matches, "35/ffff at byte 20");
        assert_eq!((f.len(), f[0].hook.as_str(), f[0].action.as_str(), f[0].in_hw, f[0].st.is_none()), (1, "1:", "class 1:10", Some(false), true));
        let f = parse_filters("d0", "ingress", FLOWER).unwrap();
        assert_eq!((f.len(), f[0].action.as_str(), f[0].in_hw, f[0].st.as_ref().unwrap().drops), (1, "drop", Some(true), 10));
        assert!(f[0].matches.contains("ip_proto udp") && f[0].matches.contains("dst_port 53"), "{}", f[0].matches);
    }

    #[test]
    fn rates_and_history() {
        let mut r = TcReader::default();
        let get = |t: &str| Tc { qdiscs: parse_qdiscs(t).unwrap(), ..Default::default() };
        let mut a = get(QDISCS);
        a.qdiscs[0].dev_bytes = Some(1_000);
        r.rates(&mut a, 10.0);
        assert_eq!(history(&a), [("tc:d0:backlog".to_string(), 3.0), ("tc:d2:backlog".to_string(), 0.0)]);
        let mut b = get(&QDISCS.replace("\"bytes\":510", "\"bytes\":1250510").replace("\"drops\":2", "\"drops\":7"));
        b.qdiscs[0].dev_bytes = Some(12_501_000);
        r.rates(&mut b, 20.0);
        assert_eq!(b.qdiscs[0].dev_mbps, Some(10.0), "nine tenths of this port went past its queue");
        assert_eq!((b.qdiscs[0].st.mbps, b.qdiscs[0].st.drop_pm), (Some(1.0), Some(30.0)));
        // replaced by a new qdisc: its counters start again
        let mut c = get(QDISCS);
        r.rates(&mut c, 30.0);
        assert_eq!((c.qdiscs[0].st.mbps, c.qdiscs[0].st.drop_pm), (None, None));
    }
}
