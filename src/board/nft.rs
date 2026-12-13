//! nftables: the flowtables that feed the PPE, and the rule / named counters.
//!
//! Parsed from the text of `nft -t list ruleset`: the JSON output (checked with nft 1.1.7) leaves
//! out a flowtable's `offload` and `counter` flags, and those decide what can be counted at all:
//!
//!   PPE counters -> mtk_flow_offload_stats() -> flow_offload_work_stats()
//!     -> conntrack accounting, only `if (flowtable->flags & NF_FLOWTABLE_COUNTER)`
//!
//! Rule counters are something else: offloaded packets bypass the chains, so a rule in `forward`
//! counts what is left to the normal stack. The two must not be added up.
use serde::Serialize;
use std::collections::{HashMap, HashSet};

/// Counters with a history. OpenWrt counts in every rule it writes, and a year of one series takes
/// some 100 kB in the history file; a rule has two.
const MAX_TRACKED: usize = 128;

#[derive(Serialize, Clone, Default, Debug, PartialEq)]
pub struct Nft {
    pub flowtables: Vec<Flowtable>,
    /// rules with an anonymous counter and named counters, in ruleset order
    pub counters: Vec<Counter>,
}

#[derive(Serialize, Clone, Default, Debug, PartialEq)]
pub struct Flowtable {
    /// "inet fw4"
    pub table: String,
    pub name: String,
    pub devices: Vec<String>,
    /// `flags offload`: entries go to the PPE and not only to the software fast path
    pub offload: bool,
    /// `counter`: offloaded bytes are reported back to conntrack
    pub counter: bool,
    /// some rule has `flow add @name`
    pub used: bool,
}

#[derive(Serialize, Clone, Default, Debug, PartialEq)]
pub struct Counter {
    pub table: String,
    /// chain of a rule; `None` = a named counter
    pub chain: Option<String>,
    /// the rule without its counter, or the name of the counter
    pub text: String,
    pub packets: u64,
    pub bytes: u64,
    pub mbps: Option<f64>,
    /// this rule hands connections to a flowtable
    pub offloads: bool,
    /// packets per minute
    pub ppm: Option<f64>,
    /// history series: `nft:<table>|<name>` in kb/s for a named counter, `nft:<table>/<chain>|<comment>`
    /// in packets per minute for a rule, which also has `nftb:...` in kb/s. A rule without a comment
    /// goes by its text: an edit of the rule starts a new series.
    pub series: Option<String>,
}

/// "counter packets 7 bytes 900" or "packets 7 bytes 900" in `s`: (start, end, packets, bytes).
fn find_count(s: &str) -> Option<(usize, usize, u64, u64)> {
    use regex::Regex;
    use std::sync::LazyLock;
    static R: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:counter )?packets (\d+) bytes (\d+) ?").unwrap());
    let c = R.captures(s)?;
    let m = c.get(0)?;
    Some((m.start(), m.end(), c[1].parse().ok()?, c[2].parse().ok()?))
}

pub fn parse(t: &str) -> Nft {
    let mut n = Nft::default();
    let mut used = vec![];
    let (mut table, mut block) = (String::new(), (String::new(), String::new()));
    for raw in t.lines() {
        // nft indents one tab per level: table 0, object 1, contents 2
        let depth = raw.bytes().take_while(|b| *b == b'\t').count();
        let l = raw.trim();
        if l.is_empty() || l == "}" || l.starts_with('#') {
            continue;
        }
        if depth == 0 {
            table = l.strip_prefix("table ").unwrap_or("").split(" {").next().unwrap_or("").to_string();
            continue;
        }
        if depth == 1 {
            let mut w = l.split_whitespace();
            block = (w.next().unwrap_or("").into(), w.next().unwrap_or("").into());
            if block.0 == "flowtable" {
                n.flowtables.push(Flowtable { table: table.clone(), name: block.1.clone(), ..Default::default() });
            }
            continue;
        }
        match block.0.as_str() {
            "flowtable" => {
                let Some(f) = n.flowtables.last_mut() else { continue };
                if let Some(d) = l.strip_prefix("devices = {") {
                    f.devices.extend(d.trim_end_matches([';', ' ', '}']).split(',').map(|x| x.trim().trim_matches('"').to_string()).filter(|x| !x.is_empty()));
                } else if let Some(fl) = l.strip_prefix("flags ") {
                    f.offload |= fl.trim_end_matches(';').split(',').any(|x| x.trim() == "offload");
                } else if l.trim_end_matches(';') == "counter" {
                    f.counter = true;
                }
            }
            "counter" => {
                if let Some((_, _, packets, bytes)) = find_count(l) {
                    n.counters.push(Counter { table: table.clone(), text: block.1.clone(), packets, bytes, ..Default::default() });
                }
            }
            "chain" => {
                let target = ["flow add @", "flow offload @"].iter().find_map(|k| l.split_once(k)).and_then(|x| x.1.split_whitespace().next());
                if let Some(ft) = target {
                    used.push((table.clone(), ft.to_string()));
                }
                if let Some((a, b, packets, bytes)) = find_count(l) {
                    let text = format!("{}{}", &l[..a], &l[b..]).trim().to_string();
                    n.counters.push(Counter { table: table.clone(), chain: Some(block.1.clone()), text: if text.is_empty() { "(every packet)".into() } else { text }, packets, bytes, offloads: target.is_some(), ..Default::default() });
                }
            }
            _ => {}
        }
    }
    for f in &mut n.flowtables {
        f.used = used.iter().any(|u| *u == (f.table.clone(), f.name.clone()));
    }
    n
}

impl Counter {
    /// The comment of a rule.
    fn comment(&self) -> Option<&str> {
        self.text.split_once("comment \"")?.1.split('"').next().filter(|c| !c.is_empty())
    }

    pub(super) fn series_name(&self) -> String {
        match &self.chain {
            None => format!("nft:{}|{}", self.table, self.text),
            Some(chain) => format!("nft:{}/{chain}|{}", self.table, self.comment().unwrap_or(&self.text)),
        }
    }
}

/// Values of the tracked counters. Rules with the same comment or text in a chain (say, one for IPv4 and one for IPv6) add up.
pub fn history(n: &Nft) -> HashMap<String, f64> {
    let mut out = HashMap::new();
    for c in &n.counters {
        let Some(k) = &c.series else { continue };
        let kbps = c.mbps.map(|m| m * 1e3);
        let mut add = |k: String, v: Option<f64>| {
            if let Some(v) = v {
                *out.entry(k).or_default() += v;
            }
        };
        if c.chain.is_none() {
            add(k.clone(), kbps);
        } else {
            add(k.clone(), c.ppm);
            add(k.replacen("nft:", "nftb:", 1), kbps);
        }
    }
    out
}

#[derive(Default)]
pub struct NftReader {
    prev: HashMap<String, (u64, u64)>,
    at: f64,
    tracked: HashSet<String>,
}

impl NftReader {
    /// Choose the counters that get a history: those that have counted something, named ones first,
    /// then rules with a comment, and once chosen they stay.
    fn track(&mut self, n: &mut Nft) {
        let names: Vec<String> = n.counters.iter().map(Counter::series_name).collect();
        self.tracked.retain(|t| names.contains(t));
        let rank = |c: &Counter| if c.chain.is_none() { 0 } else if c.comment().is_some() { 1 } else { 2 };
        for r in 0..3 {
            for (_, k) in n.counters.iter().zip(&names).filter(|(c, _)| rank(c) == r && c.packets > 0) {
                if self.tracked.len() < MAX_TRACKED {
                    self.tracked.insert(k.clone());
                }
            }
        }
        for (c, k) in n.counters.iter_mut().zip(names) {
            c.series = Some(k).filter(|k| self.tracked.contains(k));
        }
    }

    /// Rates against the previous ruleset. Rules have no stable name in the text, so a rule is
    /// known by its chain, its words and how many equal ones came before it.
    pub fn rates(&mut self, n: &mut Nft, now: f64) {
        self.track(n);
        let dt = now - self.at;
        let mut cur = HashMap::new();
        for c in &mut n.counters {
            let base = format!("{}|{:?}|{}", c.table, c.chain, c.text);
            let key = (0..).map(|i| format!("{base}|{i}")).find(|k| !cur.contains_key(k)).unwrap();
            let grown = self.prev.get(&key).filter(|_| dt > 0.0).and_then(|p| Some((c.bytes.checked_sub(p.0)?, c.packets.checked_sub(p.1)?)));
            c.mbps = grown.map(|d| (d.0 as f64 * 8.0 / dt).round() / 1e6);
            c.ppm = grown.map(|d| (d.1 as f64 * 60.0 / dt * 10.0).round() / 10.0);
            cur.insert(key, (c.bytes, c.packets));
        }
        (self.prev, self.at) = (cur, now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Printed by nft 1.1.7 for a ruleset loaded in a network namespace; `flags offload` added by
    /// hand where nft prints it (no driver with hardware offload on the build host).
    const RULES: &str = "table inet fw4 {\n\tcounter wan_in {\n\t\tpackets 5 bytes 500\n\t}\n\n\tset big {\n\t\ttype ipv4_addr\n\t}\n\n\tflowtable ft {\n\t\thook ingress priority filter\n\t\tdevices = { \"eth1\", \"lan1\" }\n\t\tflags offload;\n\t\tcounter\n\t}\n\n\tchain forward {\n\t\ttype filter hook forward priority filter; policy drop;\n\t\tmeta l4proto { tcp, udp } counter packets 7 bytes 900 flow add @ft comment \"offload it\"\n\t\tct state established,related counter packets 11 bytes 1200 accept\n\t\tiifname \"d0\" counter name \"wan_in\" accept\n\t\tct state invalid drop\n\t\tcounter packets 1 bytes 2\n\t\tcounter packets 3 bytes 4\n\t}\n}\ntable ip other {\n\tflowtable ft {\n\t\thook ingress priority filter\n\t\tdevices = { \"lan2\" }\n\t}\n}\n";

    #[test]
    fn flowtable_flags_and_users() {
        let n = parse(RULES);
        assert_eq!(n.flowtables[0], Flowtable { table: "inet fw4".into(), name: "ft".into(), devices: vec!["eth1".into(), "lan1".into()], offload: true, counter: true, used: true });
        let o = &n.flowtables[1];
        assert!(o.table == "ip other" && !o.offload && !o.counter && !o.used, "same name, other table: {o:?}");
    }

    #[test]
    fn rule_and_named_counters() {
        let n = parse(RULES);
        let v: Vec<_> = n.counters.iter().map(|c| (c.chain.as_deref(), c.text.as_str(), c.bytes)).collect();
        assert_eq!(
            v,
            [
                (None, "wan_in", 500),
                (Some("forward"), "meta l4proto { tcp, udp } flow add @ft comment \"offload it\"", 900),
                (Some("forward"), "ct state established,related accept", 1200),
                (Some("forward"), "(every packet)", 2),
                (Some("forward"), "(every packet)", 4),
            ]
        );
        assert!(n.counters[1].offloads && !n.counters[2].offloads);
    }

    #[test]
    fn named_counters_and_rules_have_a_history() {
        let mut r = NftReader::default();
        let twice = RULES.replace("\t\tct state invalid drop\n", "\t\tip6 daddr ::1 counter packets 2 bytes 60 comment \"offload it\"\n\t\ttcp dport 1 counter packets 0 bytes 0 comment \"idle\"\n");
        r.rates(&mut parse(&twice), 10.0);
        let mut b = parse(&twice.replace("packets 7 bytes 900", "packets 17 bytes 1900").replace("packets 2 bytes 60", "packets 3 bytes 90").replace("packets 5 bytes 500", "packets 6 bytes 560"));
        r.rates(&mut b, 20.0);
        let h = history(&b);
        assert_eq!(h.len(), 1 + 3 * 2, "none that never matched: {h:?}");
        assert_eq!((h["nft:inet fw4/forward|ct state established,related accept"], h["nft:inet fw4/forward|(every packet)"]), (0.0, 0.0));
        assert_eq!(h["nft:inet fw4|wan_in"], 0.048, "48 bit/s is not lost");
        assert_eq!(h["nft:inet fw4/forward|offload it"], 66.0, "equal comments add up");
        assert!((h["nftb:inet fw4/forward|offload it"] - 0.824).abs() < 1e-9, "and have a volume");
    }

    #[test]
    fn the_number_of_tracked_counters_is_limited_and_stable() {
        let rules = |from: usize, to: usize| {
            let r: String = (from..to).map(|i| format!("\t\tcounter packets 1 bytes 9 comment \"r{i}\"\n")).collect();
            parse(&format!("table ip t {{\n\tchain c {{\n{r}\t}}\n\tcounter z {{\n\t\tpackets 1 bytes 1\n\t}}\n}}\n"))
        };
        let mut r = NftReader::default();
        let names = |n: &Nft| n.counters.iter().filter_map(|c| c.series.clone()).collect::<HashSet<_>>();
        let mut a = rules(0, 150);
        r.rates(&mut a, 1.0);
        assert!(names(&a).len() == MAX_TRACKED && names(&a).contains("nft:ip t|z"), "named ones come first");
        let mut b = rules(0, 150);
        b.counters.reverse();
        r.rates(&mut b, 2.0);
        assert_eq!(names(&a), names(&b));
        let mut c = rules(10, 150);
        r.rates(&mut c, 3.0);
        assert_eq!(names(&c).len(), MAX_TRACKED, "a removed rule makes room");
    }

    #[test]
    fn rates_survive_equal_rules_and_resets() {
        let mut r = NftReader::default();
        let mut a = parse(RULES);
        r.rates(&mut a, 10.0);
        assert!(a.counters.iter().all(|c| c.mbps.is_none()));
        let mut b = parse(&RULES.replace("packets 3 bytes 4", "packets 9 bytes 1250004").replace("bytes 1200", "bytes 7"));
        r.rates(&mut b, 20.0);
        assert_eq!((b.counters[3].mbps, b.counters[4].mbps), (Some(0.0), Some(1.0)));
        assert_eq!(b.counters[2].mbps, None, "a counter that went backwards was reset");
    }
}
