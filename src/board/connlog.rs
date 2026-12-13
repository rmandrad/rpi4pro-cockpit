//! Finished connections and the traffic per device, on disk (`--conn-log DIR`).
//!
//! Per day, by the router's clock:
//! - `conn-YYYY-MM-DD.log`: one JSON array per connection, see `Entry`. A connection that is still
//!   open at midnight is written to both days, each with its part of the volume.
//! - `totals-YYYY-MM-DD.json`: volume per device and hour, and per device and destination.
//!
//! `open.json` has the connections under way, for a restart. Nothing is ever deleted; when the disk
//! is nearly full no more connections are written, only totals.
//!
//! The connection table is read every 10 s. The kernel keeps an entry at least that long after its
//! last packet (TCP CLOSE 10 s, most others 30 s and up), so next to nothing is missed and the last
//! reading has all bytes. The end of a connection is when it last carried something, not when its
//! entry expired.
use super::fs::Fs;
use super::offload::{Conn, Path};
use super::resolve::Names;
use crate::events::EventLog;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Write};
use std::net::{IpAddr, Ipv6Addr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Destinations of a device in memory, and in a day's file; the rest becomes "".
const DESTS_LIVE: usize = 2000;
const DESTS_SAVED: usize = 100;
/// Unwritten connections kept while the disk refuses them.
const MAX_BUFFER: usize = 200_000;
/// A search gives up after this long and says how far it came.
const SEARCH_TIME: Duration = Duration::from_secs(4);
const ROUTER: &str = "router";

/// Day and hour on the router's clock.
fn local(ts: f64) -> (String, usize) {
    let t = ts as _;
    // SAFETY: localtime_r only writes to `tm`
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        tm
    };
    (format!("{:04}-{:02}-{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday), tm.tm_hour as usize)
}

fn is_day(s: &str) -> bool {
    s.len() == 10 && s.bytes().enumerate().all(|(i, c)| if i == 4 || i == 7 { c == b'-' } else { c.is_ascii_digit() })
}

/// What tells the hosts of this network from the others.
#[derive(Default)]
pub struct Lan {
    macs: HashMap<IpAddr, String>,
    nets6: Vec<(u128, u32)>,
    own: HashSet<IpAddr>,
}

impl Lan {
    pub fn read(fs: &Fs) -> Self {
        let neigh = if fs.is_live() { crate::util::run_strs("ip", &["-j", "neigh", "show"], Duration::from_secs(5)).unwrap_or_default() } else { String::new() };
        Self::parse(&neigh, &fs.text("/proc/net/ipv6_route").unwrap_or_default(), &fs.text("/proc/net/if_inet6").unwrap_or_default(), &fs.text("/proc/net/fib_trie").unwrap_or_default())
    }

    fn parse(neigh: &str, route6: &str, inet6: &str, trie: &str) -> Self {
        let hex = |s: &str| u128::from_str_radix(s, 16).ok();
        let routes: Vec<(u128, u32, u128, &str)> = route6
            .lines()
            .filter_map(|l| {
                let w: Vec<&str> = l.split_whitespace().collect();
                Some((hex(w.first()?)?, u32::from_str_radix(w.get(1)?, 16).ok()?, hex(w.get(4)?)?, *w.get(9)?))
            })
            .collect();
        // an interface with a default route leads out: its own network is not ours
        let out: HashSet<&str> = routes.iter().filter(|r| r.1 == 0 && r.2 != 0).map(|r| r.3).collect();
        let nets6 = routes.iter().filter(|r| (64..128).contains(&r.1) && r.2 == 0 && r.3 != "lo" && !out.contains(r.3)).map(|r| (r.0, r.1)).collect();
        let mut own: HashSet<IpAddr> = inet6.lines().filter_map(|l| Some(IpAddr::V6(Ipv6Addr::from(hex(l.split_whitespace().next()?)?)))).collect();
        let mut last = None;
        for l in trie.lines().map(str::trim) {
            if let Some(a) = l.strip_prefix("|-- ") {
                last = a.parse::<IpAddr>().ok();
            } else if l == "/32 host LOCAL" {
                own.extend(last);
            }
        }
        Self { macs: super::reach::parse_neigh(neigh).into_iter().map(|(ip, _, mac)| (ip, mac)).collect(), nets6, own }
    }

    /// The hosts of the demo, as ten devices: the ones of docs/demo-connlog.py.
    pub fn demo() -> Self {
        let mac = |i: u16| format!("02:00:00:00:00:{:02x}", i % 10);
        let v4 = (0..=255u8).map(|i| (IpAddr::from([192, 168, 1, i]), mac(i.into())));
        let v6 = (0..=255u16).map(|i| (IpAddr::from([0x2001, 0xdb8, 0, 0, 0, 0, 0, i]), mac(i)));
        Self { macs: v4.chain(v6).collect(), nets6: vec![(0x2001_0db8 << 96, 64)], own: HashSet::new() }
    }

    fn is_local(&self, ip: &IpAddr) -> bool {
        match ip {
            IpAddr::V4(a) => a.is_private() || a.is_link_local(),
            IpAddr::V6(a) => {
                let b = u128::from(*a);
                matches!(b >> 120, 0xfc | 0xfd) || b >> 118 == 0x3fa || self.nets6.iter().any(|(n, len)| (b ^ n) >> (128 - len) == 0)
            }
        }
    }

    /// The device a connection belongs to, and whether it was the one called. A MAC address where
    /// the neighbour table has one: the IPv4 and the changing IPv6 addresses of a host are one device.
    fn device(&self, hosts: &[Option<IpAddr>; 2]) -> (String, bool) {
        for (i, h) in hosts.iter().enumerate() {
            let Some(h) = h else { continue };
            if self.own.contains(h) {
                // a client that asks the router is the device, not the router
                if i == 0 || !hosts[0].is_some_and(|c| self.is_local(&c)) {
                    return (ROUTER.into(), i == 1);
                }
            } else if self.is_local(h) {
                return (self.macs.get(h).cloned().unwrap_or_else(|| h.to_string()), i == 1);
            }
        }
        (ROUTER.into(), false)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Open {
    start: f64,
    /// last time it carried something
    last: f64,
    proto: String,
    src: String,
    dst: String,
    state: Option<String>,
    path: Path,
    dev: String,
    inbound: bool,
    /// began on an earlier day
    cont: bool,
    remote: Option<IpAddr>,
    /// name of the other end, and whether it is a reverse name
    name: Option<(String, bool)>,
    /// bytes (original direction, reply) at the start of this part, and now
    base: (u64, u64),
    cur: (u64, u64),
    /// bytes of this part, both directions, by `Path`
    #[serde(default)]
    by_path: [u64; 4],
}

const INBOUND: u8 = 1;
const REVERSE: u8 = 2;
const CONTINUED: u8 = 4;

/// A line of a day's log: start, end, protocol, device, from, to, name, best path, bytes to the
/// device, bytes from it, state, flags, bytes by `Path` (both directions; not in the first files).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct Entry(i64, i64, String, String, String, String, String, Path, u64, u64, String, u8, #[serde(default)] Option<[u64; 4]>);

impl Open {
    /// (to the device, from it)
    fn down_up(&self, orig: u64, reply: u64) -> (u64, u64) {
        if self.inbound { (orig, reply) } else { (reply, orig) }
    }

    fn dest(&self) -> String {
        self.name.as_ref().map(|n| n.0.clone()).or_else(|| Some(self.remote?.to_string())).unwrap_or_default()
    }

    fn entry(&self) -> Entry {
        let (down, up) = self.down_up(self.cur.0 - self.base.0, self.cur.1 - self.base.1);
        let (name, reverse) = self.name.clone().unwrap_or_default();
        let flags = if self.inbound { INBOUND } else { 0 } | if reverse { REVERSE } else { 0 } | if self.cont { CONTINUED } else { 0 };
        Entry(self.start as i64, self.last.max(self.start) as i64, self.proto.clone(), self.dev.clone(), self.src.clone(), self.dst.clone(), name, self.path, down, up, self.state.clone().unwrap_or_default(), flags, Some(self.by_path))
    }
}

impl Entry {
    fn json(&self) -> Value {
        json!({"start": self.0, "end": self.1, "proto": self.2, "device": self.3, "src": self.4, "dst": self.5, "name": Some(&self.6).filter(|n| !n.is_empty()), "path": self.7, "by_path": self.12, "down": self.8, "up": self.9,
            "state": Some(&self.10).filter(|n| !n.is_empty()), "inbound": self.11 & INBOUND != 0, "name_reverse": self.11 & REVERSE != 0, "continued": self.11 & CONTINUED != 0})
    }

    /// `q` in lower case; `devs`: devices whose label has it.
    fn matches(&self, q: &str, devs: &HashSet<&str>, dev: &str, path: Option<Path>) -> bool {
        path.is_none_or(|p| p == self.7) && (dev.is_empty() || self.3 == dev) && (q.is_empty() || devs.contains(self.3.as_str()) || [&self.2, &self.3, &self.4, &self.5, &self.6, &self.10].iter().any(|s| s.to_ascii_lowercase().contains(q)))
    }
}

/// To the devices, from them, connections, and the bytes of both directions by `Path`. The first
/// files do not have those: what they add up to less than the volume is of an unknown path.
#[derive(Serialize, Deserialize, Default, Clone, Copy, Debug, PartialEq)]
struct Sum(u64, u64, u64, #[serde(default)] [u64; 4]);

fn add(a: &mut Sum, b: Sum) {
    *a = Sum(a.0 + b.0, a.1 + b.1, a.2 + b.2, std::array::from_fn(|i| a.3[i] + b.3[i]));
}

#[derive(Serialize, Deserialize, Default, Clone)]
struct Day {
    /// device -> hour -> sum
    hours: BTreeMap<String, BTreeMap<usize, Sum>>,
    /// device -> destination -> sum
    dests: BTreeMap<String, BTreeMap<String, Sum>>,
}

impl Day {
    fn add(&mut self, dev: &str, hour: usize, dest: String, s: Sum) {
        if s == Sum::default() {
            return;
        }
        add(self.hours.entry(dev.into()).or_default().entry(hour).or_default(), s);
        let d = self.dests.entry(dev.into()).or_default();
        let dest = if d.len() >= DESTS_LIVE && !d.contains_key(&dest) { String::new() } else { dest };
        add(d.entry(dest).or_default(), s);
    }

    /// For the file: the largest destinations, the others together.
    fn trimmed(&self) -> Self {
        let mut t = self.clone();
        for d in t.dests.values_mut().filter(|d| d.len() > DESTS_SAVED) {
            let mut v: Vec<_> = std::mem::take(d).into_iter().collect();
            v.sort_by_key(|(k, s)| (k.is_empty(), std::cmp::Reverse(s.0 + s.1)));
            for (i, (k, s)) in v.into_iter().enumerate() {
                add(d.entry(if i < DESTS_SAVED { k } else { String::new() }).or_default(), s);
            }
        }
        t
    }
}

#[derive(Serialize, Deserialize, Default, Clone)]
struct Label {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    ip: Option<String>,
}

/// `open.json`
#[derive(Serialize, Deserialize, Default)]
struct Saved {
    day: String,
    open: Vec<(u64, Open)>,
    labels: BTreeMap<String, Label>,
}

#[derive(Default)]
struct Inner {
    day: String,
    totals: Day,
    open: HashMap<u64, Open>,
    labels: BTreeMap<String, Label>,
    /// finished, not yet on disk: (day, line)
    buffer: Vec<(String, Entry)>,
    /// false until the first reading of a new log: what was open before has an unknown past
    started: bool,
    trouble: String,
}

pub struct ConnLog {
    dir: PathBuf,
    log: Arc<EventLog>,
    inner: Mutex<Inner>,
    /// one save at a time
    saving: Mutex<()>,
}

fn write_atomically(path: PathBuf, body: String) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    private(&tmp, false)?.write_all(body.as_bytes())?;
    std::fs::rename(tmp, path)
}

/// Who talks to whom is nobody else's business.
fn private(path: &std::path::Path, append: bool) -> io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new().create(true).write(true).append(append).truncate(!append).mode(0o600).open(path)
}

/// Less than 1 GB, or 10 % of a smaller disk, is free.
fn nearly_full(dir: &std::path::Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(p) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else { return false };
    // SAFETY: `p` ends with NUL, statvfs fills `s`
    let s = unsafe {
        let mut s: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(p.as_ptr(), &mut s) != 0 {
            return false;
        }
        s
    };
    let (free, all) = (s.f_bavail as u64 * s.f_frsize as u64, s.f_blocks as u64 * s.f_frsize as u64);
    free < (all / 10).min(1 << 30)
}

impl ConnLog {
    pub fn open(dir: &str, log: Arc<EventLog>) -> io::Result<Arc<Self>> {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let me = Self { dir: dir.into(), log, inner: Default::default(), saving: Mutex::new(()) };
        match std::fs::read_to_string(me.dir.join("open.json")) {
            Ok(t) => {
                let mut i = me.lock();
                match serde_json::from_str::<Saved>(&t) {
                    Ok(s) if is_day(&s.day) => {
                        i.totals = me.load(&s.day);
                        (i.day, i.labels, i.open) = (s.day, s.labels, s.open.into_iter().collect());
                        // without any, what is open now could be older than the log
                        i.started = !i.open.is_empty();
                    }
                    _ => me.log.push("warn", "system", format!("{dir}/open.json is damaged: connections open at the last stop are lost")),
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        Ok(Arc::new(me))
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn load(&self, day: &str) -> Day {
        std::fs::read_to_string(self.dir.join(format!("totals-{day}.json"))).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }

    /// Takes in a reading of the connection table. `label`: host name of a MAC address.
    pub fn step(&self, conns: &[Conn], lan: &Lan, names: Option<&Names>, label: &HashMap<String, String>, now: f64) {
        let (day, hour) = local(now);
        let mut guard = self.lock();
        let i = &mut *guard;
        if i.day != day {
            if !i.day.is_empty() {
                let old = std::mem::replace(&mut i.day, day.clone());
                for o in i.open.values_mut() {
                    i.buffer.push((old.clone(), o.entry()));
                    (o.start, o.last, o.base, o.cont, o.by_path) = (now, now, o.cur, true, [0; 4]);
                }
                let body = serde_json::to_string(&i.totals.trimmed()).unwrap_or_default();
                if let Err(e) = write_atomically(self.dir.join(format!("totals-{old}.json")), body) {
                    self.log.push("warn", "system", format!("connection log: totals of {old} not saved: {e}"));
                }
            }
            // not empty when the clock was set back
            i.totals = self.load(&day);
            i.day = day;
        }
        let mut seen = HashSet::with_capacity(conns.len());
        for c in conns {
            if c.hosts[0].is_some_and(|h| h.is_loopback()) || !seen.insert(c.key) {
                continue;
            }
            let bytes = c.both.unwrap_or_default();
            // fewer bytes: the same addresses and ports again, for another connection
            if i.open.get(&c.key).is_some_and(|o| bytes.0 < o.cur.0 || bytes.1 < o.cur.1) {
                let o = i.open.remove(&c.key).unwrap();
                i.buffer.push((i.day.clone(), o.entry()));
            }
            let mut new = 0;
            let started = i.started;
            let labels = &mut i.labels;
            let o = i.open.entry(c.key).or_insert_with(|| {
                new = 1;
                let (dev, inbound) = lan.device(&c.hosts);
                if dev.contains(':') || dev.contains('.') {
                    let l = labels.entry(dev.clone()).or_default();
                    l.name = label.get(&dev).cloned().or(l.name.take());
                    l.ip = c.hosts[usize::from(inbound)].filter(|h| h.is_ipv4()).map(|h| h.to_string()).or(l.ip.take());
                }
                let remote = if inbound { c.hosts[0] } else { c.dst_ip };
                let base = if started { (0, 0) } else { bytes };
                Open { start: now, last: now, proto: c.proto.clone(), src: c.src.clone(), dst: c.dst.clone(), state: None, path: c.path, dev, inbound, cont: false, remote, name: None, base, cur: base, by_path: [0; 4] }
            });
            if o.name.as_ref().is_none_or(|n| n.1) {
                if let Some(n) = o.remote.and_then(|r| names?.get(&r)) {
                    o.name = Some((n.name, n.reverse));
                }
            }
            o.state = c.state.clone().or(o.state.take());
            // an offloaded connection goes back to the normal stack before it ends
            if (c.path as usize) < o.path as usize {
                o.path = c.path;
            }
            let grown = (bytes.0 - o.cur.0, bytes.1 - o.cur.1);
            if grown != (0, 0) || c.both.is_none() {
                o.last = now;
            }
            o.cur = bytes;
            let (down, up) = o.down_up(grown.0, grown.1);
            // all of an interval goes to the path at its end, as in `PathMeter`
            let mut by_path = [0; 4];
            by_path[c.path as usize] = down + up;
            o.by_path[c.path as usize] += down + up;
            i.totals.add(&o.dev, hour, o.dest(), Sum(down, up, new, by_path));
        }
        i.started = true;
        let gone: Vec<u64> = i.open.keys().filter(|k| !seen.contains(k)).copied().collect();
        for k in gone {
            let o = i.open.remove(&k).unwrap();
            i.buffer.push((i.day.clone(), o.entry()));
        }
    }

    /// Writes what came in since the last time.
    pub fn save(&self) {
        let _one = self.saving.lock().unwrap_or_else(|e| e.into_inner());
        let (buffer, day, totals, open) = {
            let i = self.lock();
            if i.day.is_empty() {
                return;
            }
            let saved = Saved { day: i.day.clone(), open: i.open.iter().map(|(k, o)| (*k, o.clone())).collect(), labels: i.labels.clone() };
            (i.buffer.clone(), i.day.clone(), i.totals.trimmed(), serde_json::to_string(&saved).unwrap_or_default())
        };
        let full = nearly_full(&self.dir);
        let mut trouble = String::new();
        let mut done = 0;
        if full {
            trouble = format!("{} is nearly full: connections are not written any more, only totals", self.dir.display());
            done = buffer.len();
        }
        for part in buffer[done..].chunk_by(|a, b| a.0 == b.0) {
            let text: String = part.iter().filter_map(|e| serde_json::to_string(&e.1).ok()).map(|l| l + "\n").collect();
            let path = self.dir.join(format!("conn-{}.log", part[0].0));
            let written = private(&path, true).and_then(|mut f| {
                let len = f.metadata()?.len();
                f.write_all(text.as_bytes()).inspect_err(|_| drop(f.set_len(len)))
            });
            if let Err(e) = written {
                trouble = format!("{}: {e}", path.display());
                break;
            }
            done += part.len();
        }
        let files = write_atomically(self.dir.join(format!("totals-{day}.json")), serde_json::to_string(&totals).unwrap_or_default()).and_then(|()| write_atomically(self.dir.join("open.json"), open));
        if let (Err(e), true) = (files, trouble.is_empty()) {
            trouble = format!("{}: {e}", self.dir.display());
        }
        let mut i = self.lock();
        i.buffer.drain(..done);
        let over = i.buffer.len().saturating_sub(MAX_BUFFER);
        i.buffer.drain(..over);
        if trouble != i.trouble {
            if trouble.is_empty() {
                self.log.push("info", "system", "connection log: writing again");
            } else {
                eprintln!("rpi4pro-cockpit: connection log: {trouble}");
                self.log.push("warn", "system", format!("connection log: {trouble}"));
            }
            i.trouble = trouble;
        }
    }

    /// Days with a file of this kind, oldest first, and the size of all files.
    fn days(&self, prefix: &str) -> (Vec<String>, u64) {
        let mut size = 0;
        let mut v: Vec<String> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                size += e.metadata().map_or(0, |m| m.len());
                let n = e.file_name().to_string_lossy().into_owned();
                n.strip_prefix(prefix)?.get(..10).filter(|d| is_day(d)).map(Into::into)
            })
            .collect();
        v.sort();
        (v, size)
    }

    /// Finished connections, latest first.
    pub fn entries_json(&self, p: &Period, query: &str, dev: &str, path: Option<Path>, limit: usize) -> String {
        let t0 = Instant::now();
        let q = query.trim().to_ascii_lowercase();
        let (mut out, mut used, mut more, mut until) = (vec![], HashSet::new(), false, None);
        // the buffer and the files must fit together: no save in between
        let _one = self.saving.lock().unwrap_or_else(|e| e.into_inner());
        let (labels, buffer) = {
            let i = self.lock();
            (i.labels.clone(), i.buffer.clone())
        };
        let devs: HashSet<&str> = labels.iter().filter(|(_, l)| !q.is_empty() && [&l.name, &l.ip].iter().any(|x| x.as_ref().is_some_and(|x| x.to_ascii_lowercase().contains(&q)))).map(|x| x.0.as_str()).collect();
        let (mut days, _) = self.days("conn-");
        days.extend(buffer.iter().map(|b| b.0.clone()));
        days.sort();
        days.dedup();
        'days: for day in days.iter().rev().filter(|d| p.has(d)) {
            if t0.elapsed() > SEARCH_TIME {
                until = Some(day);
                break;
            }
            let text = std::fs::read_to_string(self.dir.join(format!("conn-{day}.log"))).unwrap_or_default();
            let old = text.lines().rev().filter_map(|l| serde_json::from_str::<Entry>(l).ok());
            for e in buffer.iter().rev().filter(|b| b.0 == *day).map(|b| b.1.clone()).chain(old).filter(|e| e.matches(&q, &devs, dev, path)) {
                if out.len() == limit {
                    more = true;
                    break 'days;
                }
                used.insert(e.3.clone());
                out.push(e.json());
            }
        }
        drop(devs);
        let labels: BTreeMap<_, _> = labels.into_iter().filter(|l| used.contains(&l.0)).collect();
        json!({"items": out, "more": more, "searched_until": until, "devices": labels}).to_string()
    }

    /// Volume per device and column (an hour of a single day, else a day), and the largest destinations.
    pub fn totals_json(&self, p: &Period, dev: &str) -> String {
        let (today, live, labels) = {
            let i = self.lock();
            (i.day.clone(), i.totals.clone(), i.labels.clone())
        };
        let (mut all, size) = self.days("totals-");
        if !today.is_empty() && !all.contains(&today) {
            all.push(today.clone());
            all.sort();
        }
        let first = all.first().cloned();
        let days: Vec<String> = all.into_iter().filter(|d| p.has(d)).collect();
        let mut devices: BTreeMap<String, BTreeMap<String, Sum>> = BTreeMap::new();
        let mut dests: HashMap<String, Sum> = HashMap::new();
        for day in &days {
            let d = if *day == today { live.clone() } else { self.load(day) };
            for (k, hours) in d.hours {
                let cols = devices.entry(k).or_default();
                for (h, s) in hours {
                    add(cols.entry(if p.one_day() { h.to_string() } else { day.clone() }).or_default(), s);
                }
            }
            for (k, v) in d.dests.into_iter().filter(|(k, _)| dev.is_empty() || k == dev).flat_map(|x| x.1) {
                add(dests.entry(k).or_default(), v);
            }
        }
        let labels: BTreeMap<_, _> = labels.into_iter().filter(|l| devices.contains_key(&l.0)).collect();
        let mut top: Vec<_> = dests.into_iter().collect();
        top.sort_by(|a, b| (b.1 .0 + b.1 .1).cmp(&(a.1 .0 + a.1 .1)).then_with(|| a.0.cmp(&b.0)));
        let n_dests = top.len();
        top.truncate(50);
        json!({"from": p.0, "to": p.1, "today": today, "first": first, "size": size, "days": days, "series": devices, "devices": labels, "destinations": top, "n_destinations": n_dests}).to_string()
    }
}

/// First and last day.
pub struct Period(String, String);

impl Period {
    /// `day`: a single one; else the last `n` days, 0 = all.
    pub fn new(day: &str, n: u64, now: f64) -> Option<Self> {
        if !day.is_empty() {
            return is_day(day).then(|| Self(day.into(), day.into()));
        }
        // from noon, so that a change of daylight saving time does not skip a day
        let (today, hour) = local(now);
        let from = if n == 0 { "0000-00-00".into() } else { local(now + (12.0 - hour as f64) * 3600.0 - (n.min(100_000) - 1) as f64 * 86400.0).0 };
        Some(Self(from, today))
    }
    fn has(&self, day: &str) -> bool {
        (self.0.as_str()..=self.1.as_str()).contains(&day)
    }
    fn one_day(&self) -> bool {
        self.0 == self.1
    }
}

#[cfg(test)]
mod tests {
    use super::super::offload::parse_conntrack;
    use super::*;

    struct Dir(PathBuf);
    impl Dir {
        fn new(n: &str) -> Self {
            let d = std::env::temp_dir().join(format!("cockpit-connlog-{n}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            Self(d)
        }
        fn open(&self) -> Arc<ConnLog> {
            ConnLog::open(self.0.to_str().unwrap(), EventLog::new()).unwrap()
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Noon of a day, by the local clock.
    const T: f64 = 1_700_000_000.0;
    fn noon() -> f64 {
        T + (12.0 - local(T).1 as f64) * 3600.0
    }

    fn line(src: &str, dst: &str, port: u32, up: u64, down: u64, flag: &str) -> String {
        format!("ipv4 2 tcp 6 src={src} dst={dst} sport={port} dport=443 packets=1 bytes={up} src={dst} dst=203.0.113.99 sport=443 dport={port} packets=1 bytes={down} {flag} mark=0 use=1\n")
    }

    fn lan() -> Lan {
        Lan::parse(
            r#"[{"dst":"192.168.1.20","dev":"br0","lladdr":"AA:00:00:00:00:20","state":["REACHABLE"]},{"dst":"2a00:1:2:3::20","dev":"br0","lladdr":"aa:00:00:00:00:20","state":["STALE"]}]"#,
            "2a000001000200030000000000000000 40 00000000000000000000000000000000 00 00000000000000000000000000000000 00000100 00000001 00000000 00000001 br0\n\
             2a000009000000000000000000000000 40 00000000000000000000000000000000 00 00000000000000000000000000000000 00000100 00000001 00000000 00000001 eth1\n\
             00000000000000000000000000000000 00 00000000000000000000000000000000 00 fe800000000000000000000000000001 00000400 00000001 00000000 00000003 eth1\n",
            "2a000009000000000000000000000001 02 40 00 80 eth1\n",
            "Local:\n  |-- 203.0.113.99\n     /32 host LOCAL\n  |-- 192.168.1.1\n     /32 host LOCAL\n  |-- 192.168.1.0\n     /24 link UNICAST\n",
        )
    }

    fn step(l: &ConnLog, t: f64, table: &str) {
        l.step(&parse_conntrack(table).conns, &lan(), Some(&Names::demo()), &HashMap::from([("aa:00:00:00:00:20".to_string(), "pixel".to_string())]), t);
    }
    fn get(l: &ConnLog, p: (&str, u64, f64), q: &str, dev: &str) -> Vec<Value> {
        let v: Value = serde_json::from_str(&l.entries_json(&Period::new(p.0, p.1, p.2).unwrap(), q, dev, None, 100)).unwrap();
        v["items"].as_array().unwrap().clone()
    }

    #[test]
    fn whose_connection_it_is() {
        let l = lan();
        let d = |a: &str, b: &str| l.device(&[a.parse().ok(), b.parse().ok()]);
        let mac = "aa:00:00:00:00:20".to_string();
        assert_eq!(d("192.168.1.20", "1.1.1.1"), (mac.clone(), false));
        assert_eq!(d("2a00:1:2:3::20", "2606::1"), (mac.clone(), false));
        assert_eq!(d("2a00:1:2:3::21", "2606::1"), ("2a00:1:2:3::21".into(), false));
        assert_eq!(d("8.8.8.8", "192.168.1.20"), (mac.clone(), true), "a published port");
        assert_eq!(d("192.168.1.20", "192.168.1.1"), (mac, false), "asks the router");
        assert_eq!(d("203.0.113.99", "1.1.1.1"), (ROUTER.into(), false));
        assert_eq!(d("8.8.8.8", "203.0.113.99"), (ROUTER.into(), true));
        assert_eq!(d("2a00:9::1", "2606::1"), (ROUTER.into(), false));
        assert!(!l.is_local(&"2a00:9::5".parse().unwrap()), "the provider's network");
    }

    #[test]
    fn a_connection_is_logged_when_it_ends() {
        let (d, t) = (Dir::new("ends"), noon());
        let l = d.open();
        // open before the log began: only what it carries from now on
        let old = |b| line("192.168.1.20", "203.0.113.5", 1, 1000, b, "[HW_OFFLOAD]");
        step(&l, t, &old(5_000_000));
        step(&l, t + 10.0, &(old(5_000_100) + &line("192.168.1.30", "9.9.9.9", 2, 10, 20, "")));
        step(&l, t + 20.0, &old(5_000_300).replace("[HW_OFFLOAD]", ""));
        step(&l, t + 30.0, &old(5_000_300).replace("[HW_OFFLOAD]", ""));
        assert_eq!(get(&l, ("", 1, t), "", "").len(), 1, "not yet on disk");
        // the same ports for a new connection
        step(&l, t + 40.0, &old(7));
        for saved in [false, true] {
            if saved {
                l.save();
                assert!(l.lock().buffer.is_empty());
            }
            let v = get(&l, ("", 1, t), "", "");
            assert_eq!(v.len(), 2);
            let e = &v[0];
            assert_eq!((&e["down"], &e["up"], &e["name"], &e["path"]), (&300.into(), &0.into(), &"www5.example.com".into(), &"hw".into()));
            assert_eq!(e["by_path"], json!([100, 0, 0, 200]));
            let by = |path| serde_json::from_str::<Value>(&l.entries_json(&Period::new("", 1, t).unwrap(), "", "", Some(path), 9)).unwrap()["items"].as_array().unwrap().len();
            assert_eq!((by(Path::Hw), by(Path::Part), by(Path::Slow)), (1, 0, 1));
            assert_eq!((e["start"].as_i64(), e["end"].as_i64()), (Some(t as i64), Some(t as i64 + 20)), "ends with its last packet");
            assert_eq!((&v[1]["device"], &v[1]["down"], &v[1]["up"]), (&"192.168.1.30".into(), &20.into(), &10.into()));
            assert_eq!(get(&l, ("", 1, t), "PIXEL", "").len(), 1, "by the name of the device");
            assert_eq!(get(&l, ("", 1, t), "www5", "192.168.1.30").len(), 0);
            assert_eq!(get(&l, ("", 1, t - 86400.0), "", "").len(), 0);
        }
        let r: Value = serde_json::from_str(&l.totals_json(&Period::new("", 1, t).unwrap(), "")).unwrap();
        let col = local(t).1.to_string();
        assert_eq!(r["series"]["aa:00:00:00:00:20"][&col], json!([307, 1000, 2, [1107, 0, 0, 200]]));
        assert_eq!(r["destinations"], json!([["www5.example.com", [307, 1000, 2, [1107, 0, 0, 200]]], ["9.9.9.9", [20, 10, 1, [0, 0, 0, 30]]]]));
        assert_eq!(r["devices"]["aa:00:00:00:00:20"], json!({"name": "pixel", "ip": "192.168.1.20"}));
    }

    #[test]
    fn restarts_and_midnight_lose_nothing() {
        let (d, t) = (Dir::new("restart"), noon());
        let c = |b| line("192.168.1.20", "203.0.113.5", 1, 0, b, "");
        let l = d.open();
        step(&l, t, "");
        step(&l, t + 10.0, &c(100));
        l.save();
        let l = d.open();
        step(&l, t + 60.0, &c(150));
        let next = t + 86400.0;
        step(&l, next, &c(450));
        step(&l, next + 10.0, "");
        l.save();
        let l = d.open();
        let v = get(&l, ("", 2, next), "", "");
        assert_eq!(v.iter().map(|e| (e["down"].as_u64().unwrap(), e["continued"].as_bool().unwrap())).collect::<Vec<_>>(), [(300, true), (150, false)]);
        assert_eq!(get(&l, (&local(t).0, 0, next), "", "").len(), 1);
        let r: Value = serde_json::from_str(&l.totals_json(&Period::new("", 0, next).unwrap(), "")).unwrap();
        assert_eq!(r["series"]["aa:00:00:00:00:20"], json!({local(t).0: [150, 0, 1, [0, 0, 0, 150]], local(next).0: [300, 0, 0, [0, 0, 0, 300]]}));
        assert_eq!(r["first"], local(t).0);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(d.0.join(format!("conn-{}.log", local(t).0))).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn a_torn_line_does_not_hide_the_others() {
        let (d, t) = (Dir::new("torn"), noon());
        let l = d.open();
        step(&l, t, "");
        step(&l, t + 10.0, &line("192.168.1.20", "203.0.113.5", 1, 5, 5, ""));
        step(&l, t + 20.0, "");
        l.save();
        let p = d.0.join(format!("conn-{}.log", local(t).0));
        let good = std::fs::read_to_string(&p).unwrap();
        std::fs::write(&p, format!("[17,\n{good}")).unwrap();
        assert_eq!(get(&l, ("", 1, t), "", "").len(), 1);
    }

    #[test]
    fn small_destinations_are_put_together() {
        let mut d = Day::default();
        for i in 0..DESTS_LIVE as u64 + 10 {
            d.add("a", 1, format!("d{i}"), Sum(i + 1, 0, 1, [0; 4]));
        }
        let (n, t) = (DESTS_LIVE as u64 + 10, d.trimmed());
        assert_eq!((d.dests["a"].len(), t.dests["a"].len()), (DESTS_LIVE + 1, DESTS_SAVED + 1));
        for x in [&d, &t] {
            assert_eq!(x.dests["a"].values().map(|s| s.0).sum::<u64>(), n * (n + 1) / 2);
        }
    }

    #[test]
    fn files_without_paths_still_load() {
        let e: Entry = serde_json::from_str(r#"[1,2,"tcp","aa","1.1.1.1:1","2.2.2.2:2","","slow",3,4,"",0]"#).unwrap();
        assert_eq!((e.8, e.12), (3, None));
        let d: Day = serde_json::from_str(r#"{"hours":{"aa":{"5":[1,2,3]}},"dests":{"aa":{"x":[1,2,3]}}}"#).unwrap();
        assert_eq!(d.hours["aa"][&5], Sum(1, 2, 3, [0; 4]));
        let o = r#"{"start":1.0,"last":1.0,"proto":"tcp","src":"a","dst":"b","state":null,"path":"hw","dev":"aa","inbound":false,"cont":false,"remote":null,"name":null,"base":[0,0],"cur":[1,1]}"#;
        assert_eq!(serde_json::from_str::<Open>(o).unwrap().by_path, [0; 4]);
    }

    #[test]
    fn periods() {
        assert!(["../../etc", "2026-1-01", "2026-01-011"].iter().all(|d| Period::new(d, 0, T).is_none()));
        let p = Period::new("", 7, noon()).unwrap();
        assert!(p.has(&local(T).0) && p.has(&local(T - 6.0 * 86400.0).0) && !p.has(&local(T - 7.0 * 86400.0).0) && !p.one_day());
    }
}
