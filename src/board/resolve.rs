//! Names for the far end of connections (`--resolve`), all from systemd-resolved.
//!
//! Its monitor socket reports every lookup it answers, which gives the name that was asked for:
//! more useful than the reverse name, which for a CDN only says whose server it is. The monitor
//! does not say who asked, so when names share an address the latest lookup wins. Lookups from
//! before the start come from a dump of its cache. Addresses without a name get a reverse lookup,
//! on threads of their own: a request never waits for DNS.
use crate::events::EventLog;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, BufReader, Write};
use std::net::IpAddr;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const MONITOR: &str = "/run/systemd/resolve/io.systemd.Resolve.Monitor";
const RESOLVE: &str = "/run/systemd/resolve/io.systemd.Resolve";
const TIMEOUT: Duration = Duration::from_secs(15);
const RETRY: Duration = Duration::from_secs(30);
/// Addresses kept per table; the oldest quarter goes when it is full.
const MAX: usize = 20_000;
/// Reverse lookups: waiting at most, and how long a name and the lack of one are kept.
const QUEUE: usize = 256;
const WORKERS: usize = 4;
const KEEP: Duration = Duration::from_secs(24 * 3600);
const KEEP_NONE: Duration = Duration::from_secs(600);

// DNS record types
const A: u64 = 1;
const CNAME: u64 = 5;
const AAAA: u64 = 28;

#[derive(Clone, Debug, PartialEq)]
pub struct Name {
    pub name: String,
    /// from a reverse lookup, not a name somebody asked for
    pub reverse: bool,
}

#[derive(Default)]
struct Tables {
    asked: HashMap<IpAddr, (String, Instant)>,
    reverse: HashMap<IpAddr, (Option<String>, Instant)>,
    /// reverse lookups under way
    pending: HashSet<IpAddr>,
}

pub struct Names {
    t: Mutex<Tables>,
    queue: Option<SyncSender<IpAddr>>,
}

fn insert<T>(m: &mut HashMap<IpAddr, (T, Instant)>, ip: IpAddr, v: T) {
    if m.len() >= MAX && !m.contains_key(&ip) {
        let mut at: Vec<Instant> = m.values().map(|x| x.1).collect();
        at.sort_unstable();
        let cut = at[MAX / 4];
        m.retain(|_, x| x.1 > cut);
    }
    m.insert(ip, (v, Instant::now()));
}

/// Worth a reverse lookup: the DNS has nothing on private addresses.
fn is_public(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => {
            let o = a.octets();
            !(a.is_private() || a.is_loopback() || a.is_link_local() || o[0] == 0 || o[0] >= 224 || (o[0] == 100 && o[1] & 0xc0 == 64))
        }
        IpAddr::V6(a) => a.segments()[0] & 0xe000 == 0x2000,
    }
}

fn host(v: &Value) -> Option<String> {
    let s = v.as_str()?.trim_end_matches('.').to_lowercase();
    (!s.is_empty()).then_some(s)
}

fn address(rr: &Value) -> Option<IpAddr> {
    if !matches!(rr["key"]["type"].as_u64()?, A | AAAA) {
        return None;
    }
    let b = rr["address"].as_array()?.iter().map(|x| x.as_u64()?.try_into().ok()).collect::<Option<Vec<u8>>>()?;
    <[u8; 4]>::try_from(&b[..]).map(IpAddr::from).or_else(|_| <[u8; 16]>::try_from(&b[..]).map(IpAddr::from)).ok()
}

/// Alias target -> the name that points to it.
fn aliases<'a>(rrs: impl Iterator<Item = &'a Value>) -> HashMap<String, String> {
    rrs.filter(|r| r["key"]["type"] == CNAME).filter_map(|r| Some((host(&r["name"])?, host(&r["key"]["name"])?))).collect()
}

/// One message of `SubscribeQueryResults`: the addresses found and the name asked for. When
/// resolved followed an alias with a query of its own, `collectedQuestions` has the earlier names.
fn parse_lookup(p: &Value) -> Option<(String, Vec<IpAddr>)> {
    if p["state"] != "success" {
        return None;
    }
    let rrs: Vec<&Value> = p["answer"].as_array()?.iter().map(|a| &a["rr"]).collect();
    let alias = aliases(rrs.iter().copied());
    let asked = ["collectedQuestions", "question"].iter().filter_map(|k| p[*k].as_array()).flatten();
    let mut names = asked.filter(|q| matches!(q["type"].as_u64(), Some(A | AAAA))).filter_map(|q| host(&q["name"]));
    let first = names.next()?;
    let name = if alias.contains_key(&first) { names.find(|n| !alias.contains_key(n)).unwrap_or(first) } else { first };
    Some((name, rrs.iter().filter_map(|r| address(r)).collect()))
}

/// `DumpCache`: each address with the name at the start of its alias chain.
fn parse_cache(p: &Value) -> Vec<(IpAddr, String)> {
    let arr = |v: &'_ Value| v.as_array().cloned().unwrap_or_default();
    let rrs: Vec<Value> = arr(&p["dump"]).iter().flat_map(|s| arr(&s["cache"])).flat_map(|e| arr(&e["rrs"])).map(|r| r["rr"].clone()).collect();
    let alias = aliases(rrs.iter());
    rrs.iter()
        .filter_map(|r| {
            let (ip, mut name) = (address(r)?, host(&r["key"]["name"])?);
            // bounded, as aliases can form a loop
            for _ in 0..16 {
                let Some(n) = alias.get(&name) else { break };
                name = n.clone();
            }
            Some((ip, name))
        })
        .collect()
}

/// A varlink call; replies end with a NUL byte.
fn call(path: &str, method: &str, params: Value, more: bool) -> io::Result<BufReader<UnixStream>> {
    let mut s = UnixStream::connect(path)?;
    s.set_read_timeout(Some(TIMEOUT))?;
    s.set_write_timeout(Some(TIMEOUT))?;
    let mut m = json!({"method": method, "parameters": params});
    if more {
        m["more"] = true.into();
    }
    s.write_all(format!("{m}\0").as_bytes())?;
    Ok(BufReader::new(s))
}

/// The parameters of the next reply.
fn reply(r: &mut BufReader<UnixStream>) -> io::Result<Value> {
    let mut b = vec![];
    r.read_until(0, &mut b)?;
    if b.pop() != Some(0) {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "systemd-resolved closed the connection"));
    }
    let mut v: Value = serde_json::from_slice(&b)?;
    match v["error"].as_str() {
        Some(e) if e.ends_with("InteractiveAuthenticationRequired") => Err(io::Error::other("permission denied (run as root)")),
        Some(e) => Err(io::Error::other(e.to_string())),
        None => Ok(v["parameters"].take()),
    }
}

fn subscribe(path: &str) -> io::Result<BufReader<UnixStream>> {
    let mut r = call(path, "io.systemd.Resolve.Monitor.SubscribeQueryResults", json!({}), true)?;
    // the first reply only says that the subscription stands
    reply(&mut r)?;
    // the next lookup can be hours away
    r.get_ref().set_read_timeout(None)?;
    Ok(r)
}

/// For `--check`.
pub fn probe() -> Result<(), String> {
    subscribe(MONITOR).map(|_| ()).map_err(|e| e.to_string())
}

fn reverse(path: &str, ip: IpAddr) -> Option<String> {
    let (family, bytes) = match ip {
        IpAddr::V4(a) => (libc::AF_INET, a.octets().to_vec()),
        IpAddr::V6(a) => (libc::AF_INET6, a.octets().to_vec()),
    };
    let mut r = call(path, "io.systemd.Resolve.ResolveAddress", json!({"family": family, "address": bytes}), false).ok()?;
    host(&reply(&mut r).ok()?["names"][0]["name"])
}

impl Names {
    pub fn start(log: Arc<EventLog>) -> Arc<Self> {
        let (tx, rx) = sync_channel(QUEUE);
        let me = Arc::new(Self { t: Default::default(), queue: Some(tx) });
        let rx = Arc::new(Mutex::new(rx));
        for _ in 0..WORKERS {
            let (me, rx) = (me.clone(), rx.clone());
            std::thread::Builder::new().name("rdns".into()).spawn(move || me.reverse_loop(&rx)).expect("spawn reverse lookups");
        }
        let out = me.clone();
        std::thread::Builder::new()
            .name("names".into())
            .spawn(move || {
                let mut said = String::new();
                loop {
                    let mut up = false;
                    let e = out.follow(MONITOR, || up = true).to_string();
                    // once per reason, not at every try
                    if up || e != said {
                        log.push("warn", "system", format!("connection names: {MONITOR}: {e}; trying again every {} s", RETRY.as_secs()));
                        said = e;
                    }
                    std::thread::sleep(RETRY);
                }
            })
            .expect("spawn name monitor");
        me
    }

    /// Names for some of the addresses of the demo.
    pub fn demo() -> Arc<Self> {
        let me = Self { t: Default::default(), queue: None };
        {
            let mut t = me.lock();
            for i in (1..=250u8).filter(|i| i % 6 != 0) {
                let site = ["www", "video", "mail", "cloud", "updates"][i as usize % 5];
                insert(&mut t.asked, [203, 0, 113, i].into(), format!("{site}{i}.example.com"));
                insert(&mut t.reverse, [198, 51, 100, i].into(), Some(format!("a198-51-100-{i}.deploy.static.example.net")));
            }
        }
        Arc::new(me)
    }

    fn lock(&self) -> MutexGuard<'_, Tables> {
        self.t.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Takes in lookups until the connection ends; returns why.
    fn follow(&self, path: &str, up: impl FnOnce()) -> io::Error {
        let mut sub = match subscribe(path) {
            Ok(s) => s,
            Err(e) => return e,
        };
        up();
        // older versions have no DumpCache: then names only come with new lookups
        if let Ok(v) = call(path, "io.systemd.Resolve.Monitor.DumpCache", json!({}), false).and_then(|mut r| reply(&mut r)) {
            let mut t = self.lock();
            for (ip, name) in parse_cache(&v) {
                insert(&mut t.asked, ip, name);
            }
        }
        loop {
            match reply(&mut sub) {
                Ok(v) => {
                    if let Some((name, ips)) = parse_lookup(&v) {
                        let mut t = self.lock();
                        for ip in ips {
                            insert(&mut t.asked, ip, name.clone());
                        }
                    }
                }
                Err(e) => return e,
            }
        }
    }

    fn reverse_loop(&self, rx: &Mutex<Receiver<IpAddr>>) {
        loop {
            let next = rx.lock().unwrap_or_else(|e| e.into_inner()).recv();
            let Ok(ip) = next else { return };
            let name = reverse(RESOLVE, ip);
            let mut t = self.lock();
            insert(&mut t.reverse, ip, name);
            t.pending.remove(&ip);
        }
    }

    pub fn get(&self, ip: &IpAddr) -> Option<Name> {
        let t = self.lock();
        if let Some((n, _)) = t.asked.get(ip) {
            return Some(Name { name: n.clone(), reverse: false });
        }
        t.reverse.get(ip)?.0.clone().map(|name| Name { name, reverse: true })
    }

    /// Start reverse lookups for those without a name; what does not fit in the queue waits for
    /// the next call.
    pub fn want(&self, ips: impl Iterator<Item = IpAddr>) {
        let Some(q) = &self.queue else { return };
        let mut t = self.lock();
        for ip in ips.filter(is_public) {
            let fresh = t.reverse.get(&ip).is_some_and(|(n, at)| at.elapsed() < if n.is_some() { KEEP } else { KEEP_NONE });
            if fresh || t.asked.contains_key(&ip) || t.pending.contains(&ip) {
                continue;
            }
            if q.try_send(ip).is_err() {
                return;
            }
            t.pending.insert(ip);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(owner: &str, ip: [u8; 4]) -> Value {
        json!({"rr": {"key": {"class": 1, "type": 1, "name": owner}, "address": ip}, "raw": ""})
    }
    fn cname(owner: &str, to: &str) -> Value {
        json!({"rr": {"key": {"class": 1, "type": 5, "name": owner}, "name": to}, "raw": ""})
    }
    fn q(name: &str, ty: u64) -> Value {
        json!({"class": 1, "type": ty, "name": name})
    }

    #[test]
    fn a_lookup_gives_the_name_asked_for() {
        let ip: IpAddr = [88, 221, 87, 193].into();
        let whole = json!({"state": "success", "question": [q("WWW.example.com", 1)], "answer": [cname("www.example.com", "e1.akamai.net"), a("e1.akamai.net", [88, 221, 87, 193])]});
        assert_eq!(parse_lookup(&whole), Some(("www.example.com".into(), vec![ip])));
        let followed = json!({"state": "success", "question": [q("e1.akamai.net", 1)], "collectedQuestions": [q("www.example.com", 1)], "answer": [a("e1.akamai.net", [88, 221, 87, 193])]});
        assert_eq!(parse_lookup(&followed), Some(("www.example.com".into(), vec![ip])));
        let v6 = json!({"state": "success", "question": [q("six.example.com", 28)], "answer": [{"rr": {"key": {"type": 28, "name": "six.example.com"}, "address": [0x20, 1, 0xd, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]}}]});
        assert_eq!(parse_lookup(&v6), Some(("six.example.com".into(), vec!["2001:db8::1".parse().unwrap()])));
        for other in [json!({"ready": true}), json!({"state": "rcode-failure", "rcode": 3, "question": [q("no.example.com", 1)]}), json!({"state": "success", "question": [q("193.87.221.88.in-addr.arpa", 12)], "answer": []})] {
            assert_eq!(parse_lookup(&other), None);
        }
    }

    #[test]
    fn the_cache_follows_aliases_back() {
        let entry = |r: Value| json!({"key": {}, "rrs": [r], "until": 1});
        let v = json!({"dump": [{"protocol": "dns", "cache": [
            entry(a("e1.akamai.net", [1, 1, 1, 1])), entry(cname("www.example.com", "edge.example.net")), entry(cname("edge.example.net", "e1.akamai.net")),
            entry(a("loop.example", [2, 2, 2, 2])), entry(cname("loop.example", "loop.example")), {"key": {}, "type": "nxdomain", "until": 1}]}, {"protocol": "mdns", "cache": []}]});
        assert_eq!(parse_cache(&v), [([1, 1, 1, 1].into(), "www.example.com".to_string()), ([2, 2, 2, 2].into(), "loop.example".to_string())]);
    }

    #[test]
    fn only_public_addresses_are_looked_up_once() {
        let (tx, rx) = sync_channel(QUEUE);
        let n = Names { t: Default::default(), queue: Some(tx) };
        insert(&mut n.lock().asked, [9, 9, 9, 9].into(), "dns.example".into());
        insert(&mut n.lock().reverse, [8, 8, 4, 4].into(), None);
        let ips = || ["1.1.1.1", "1.1.1.1", "9.9.9.9", "8.8.4.4", "192.168.1.1", "100.64.0.1", "224.0.0.1", "fd00::1", "fe80::1", "ff02::1", "2a00::1"].iter().map(|a| a.parse().unwrap());
        n.want(ips());
        n.want(ips());
        assert_eq!(rx.try_iter().collect::<Vec<IpAddr>>(), ["1.1.1.1".parse::<IpAddr>().unwrap(), "2a00::1".parse().unwrap()]);
        assert_eq!(n.get(&[9, 9, 9, 9].into()), Some(Name { name: "dns.example".into(), reverse: false }));
        assert_eq!(n.get(&[8, 8, 4, 4].into()), None);
    }

    #[test]
    fn tables_stay_bounded() {
        let mut m = HashMap::new();
        for i in 0..MAX as u32 + 10 {
            insert(&mut m, IpAddr::from(i.to_be_bytes()), ());
        }
        assert!(m.len() <= MAX && m.contains_key(&IpAddr::from((MAX as u32 + 9).to_be_bytes())));
    }

    /// `cargo test -- --ignored real_resolved`, as root and with a working DNS
    #[test]
    #[ignore]
    fn real_resolved() {
        let host_lookup = || {
            let mut r = call(RESOLVE, "io.systemd.Resolve.ResolveHostname", json!({"name": "www.microsoft.com", "family": 2}), false).unwrap();
            let v = reply(&mut r).unwrap();
            <[u8; 4]>::try_from(serde_json::from_value::<Vec<u8>>(v["addresses"][0]["address"].clone()).unwrap()).map(IpAddr::from).unwrap()
        };
        let until = |n: &Names, ip: IpAddr| (0..50).find_map(|_| { std::thread::sleep(Duration::from_millis(100)); n.get(&ip) });
        let want = Some(Name { name: "www.microsoft.com".into(), reverse: false });
        // seen live
        let n = Names::start(EventLog::new());
        std::thread::sleep(Duration::from_secs(1));
        let ip = host_lookup();
        assert_eq!(until(&n, ip), want, "{ip}");
        // a second start finds it in the cache
        assert_eq!(until(&Names::start(EventLog::new()), ip), want, "{ip}");
        n.want([[8, 8, 8, 8].into()].into_iter());
        assert_eq!(until(&n, [8, 8, 8, 8].into()), Some(Name { name: "dns.google".into(), reverse: true }));
    }
}
