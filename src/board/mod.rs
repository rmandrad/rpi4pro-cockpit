//! Everything on the BPI-R4 Pro 8X that is not the Wi-Fi radio: SoC, sensors, ports, SFP cages,
//! PCIe slots, storage and the offload engines.
//!
//! Sampled on its own thread: some sources are slow (SFP modules over I2C, PHYs and the MxL switch
//! over MDIO) and must not delay the Wi-Fi collector. The time series go into the collector's
//! history, so they share its tiers and its file.
pub mod check;
pub mod connlog;
mod demo;
pub mod ethtool;
pub mod fs;
pub mod health;
pub mod io;
pub mod nft;
pub mod offload;
pub mod ports;
pub mod reach;
pub mod resolve;
pub mod sensors;
pub mod soc;
pub mod tc;

use crate::collector::{now_ts, Collector};
use crate::events::EventLog;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Period of the slow sources (I2C, MDIO, conntrack, storage).
const SLOW_SECS: f64 = 10.0;
/// A finding that went away and came back is logged again after this long at the earliest.
const RELOG_SECS: f64 = 1800.0;

#[derive(Serialize, Clone, Default, Debug)]
pub struct BoardState {
    pub ts: f64,
    pub demo: bool,
    pub identity: soc::Identity,
    pub cpu: soc::Cpu,
    pub mem: Option<soc::Mem>,
    pub zones: Vec<sensors::Zone>,
    pub fan: Option<sensors::Fan>,
    pub chips: Vec<sensors::Chip>,
    pub power: Option<sensors::Power>,
    /// the INA226 is in the device tree but does not answer
    pub power_silent: bool,
    pub regulators: Vec<(String, f64)>,
    pub ports: Vec<ports::Port>,
    pub cages: Vec<ports::Cage>,
    pub slots: Vec<io::Slot>,
    pub usb: Vec<io::Usb>,
    pub disks: Vec<io::Disk>,
    pub ubi: Vec<io::Ubi>,
    pub mounts: Vec<io::Mount>,
    pub clock: io::Clock,
    pub offload: offload::Offload,
    /// queues, classes and filters; `None` with `tc_error` when tc does not answer
    pub tc: Option<tc::Tc>,
    pub tc_error: Option<String>,
    pub offload_debugfs: bool,
    pub health: Vec<health::Finding>,
    /// kept out of `offload.flows` so that copying a sample does not copy every connection
    #[serde(skip)]
    pub conns: Arc<Vec<offload::Conn>>,
}

#[derive(Clone, Default)]
pub struct BoardCfg {
    pub demo: bool,
    pub offload_debugfs: bool,
    pub shunt_mohm: Option<f64>,
    /// name the far end of connections, see `resolve`
    pub resolve: bool,
    /// keep finished connections, see `connlog`
    pub conn_log: Option<Arc<connlog::ConnLog>>,
}

/// Reads the real hardware; keeps the results of the slow sources between their turns.
struct Sampler {
    cfg: BoardCfg,
    fs: fs::Fs,
    et: Option<ethtool::Ethtool>,
    cpu: soc::CpuReader,
    ports: ports::PortReader,
    cages: ports::CageReader,
    disks: io::DiskReader,
    offload: offload::OffloadReader,
    tc: tc::TcReader,
    last_slow: Option<f64>,
    cur: BoardState,
}

impl Sampler {
    fn new(cfg: BoardCfg, fs: fs::Fs) -> Self {
        let identity = soc::identity(&fs);
        let cur = BoardState { identity, offload_debugfs: cfg.offload_debugfs, ..Default::default() };
        Self {
            cfg,
            fs,
            et: ethtool::Ethtool::open().ok(),
            cpu: Default::default(),
            ports: Default::default(),
            cages: Default::default(),
            disks: Default::default(),
            offload: Default::default(),
            tc: Default::default(),
            last_slow: None,
            cur,
        }
    }

    fn sample(&mut self, now: f64) -> BoardState {
        let (fs, s) = (&self.fs, &mut self.cur);
        s.ts = now;
        s.cpu = self.cpu.read(fs);
        s.mem = soc::parse_meminfo(&fs.text("/proc/meminfo").unwrap_or_default());
        s.zones = sensors::zones(fs);
        s.fan = sensors::fan(fs);
        s.power = sensors::power(fs, self.cfg.shunt_mohm);
        s.ports = self.ports.read(fs, &s.identity.mux, now);
        // a clock step backwards must not stop the slow sources
        if self.last_slow.is_none_or(|t| now - t >= SLOW_SECS || now < t) {
            self.last_slow = Some(now);
            s.chips = sensors::chips(fs);
            s.regulators = sensors::regulators(fs);
            s.power_silent = sensors::power_monitor_silent(fs);
            if let Some(et) = &self.et {
                self.ports.read_counters(et, &s.ports);
            }
            s.cages = self.cages.read(fs, self.et.as_ref(), &s.ports, &s.identity.mux);
            s.slots = io::slots(fs, &s.identity.mux);
            s.usb = io::usb(fs);
            s.disks = self.disks.read(fs, now);
            s.ubi = io::ubi(fs);
            s.mounts = io::mounts(fs);
            s.clock = io::clock(fs, now);
            s.offload = self.offload.read(fs, self.cfg.offload_debugfs, s.tc.as_ref(), now);
            (s.tc, s.tc_error) = match self.tc.read(fs, now) {
                Ok(t) => (t, None),
                Err(e) => (None, Some(e)),
            };
            s.conns = Arc::new(s.offload.flows.as_mut().map(|f| std::mem::take(&mut f.conns)).unwrap_or_default());
        }
        s.health = health::judge(s);
        s.clone()
    }
}

/// History series of a sample. Slow values repeat until their next reading, so that their lines
/// have no holes at the poll interval.
fn series(s: &BoardState) -> Vec<(String, f64)> {
    let mut v = vec![];
    let mut put = |k: String, x: Option<f64>| {
        if let Some(x) = x {
            v.push((k, x));
        }
    };
    put("board:cpu:busy".into(), s.cpu.busy_pct);
    put("board:cpu:softirq".into(), s.cpu.softirq_pct);
    put("board:cpu:mhz".into(), s.cpu.freq_mhz.map(f64::from));
    put("board:mem".into(), s.mem.as_ref().map(|m| m.used_pct));
    put("board:fan".into(), s.fan.as_ref().and_then(|f| f.duty_pct));
    put("board:watts".into(), s.power.as_ref().map(|p| p.watts));
    put("board:volts".into(), s.power.as_ref().map(|p| p.volts));
    for z in &s.zones {
        put(format!("board:temp:{}", z.name), Some(z.temp));
    }
    for c in &s.chips {
        put(format!("board:temp:{}", c.id), c.temp);
        put(format!("board:optical:{}:tx", c.id), c.tx_dbm);
        put(format!("board:optical:{}:rx", c.id), c.rx_dbm);
    }
    for p in s.ports.iter().filter(|p| p.max_mbps.is_some()) {
        put(format!("port:{}:rx", p.name), p.mbps_rx);
        put(format!("port:{}:tx", p.name), p.mbps_tx);
    }
    if let Some(f) = &s.offload.flows {
        put("flows:hw".into(), Some(f.hw as f64));
        // only where a switch is out of the PPE's reach
        put("flows:part".into(), Some(f.part as f64).filter(|_| !s.offload.limited.is_empty()));
        put("flows:sw".into(), Some(f.sw as f64));
        put("flows:slow".into(), Some(f.slow as f64));
    }
    // a flowtable without `counter` leaves offloaded bytes out: no line is better than a wrong zero
    if let Some(r) = s.offload.rates {
        let counted = s.offload.counted != Some(false);
        put("path:hw".into(), Some(r.hw).filter(|_| counted));
        put("path:part".into(), Some(r.part).filter(|_| counted && !s.offload.limited.is_empty()));
        put("path:sw".into(), Some(r.sw).filter(|_| counted));
        put("path:slow".into(), Some(r.slow));
    }
    v
}

/// Series only the history views show.
fn long_series(s: &BoardState) -> Vec<(String, f64)> {
    let mut v = vec![];
    for p in s.ports.iter().filter(|p| p.max_mbps.is_some()) {
        v.push((format!("port:{}:up", p.name), f64::from(u8::from(p.up))));
        v.extend(p.err_pm.map(|x| (format!("port:{}:err", p.name), x)));
        v.extend(p.drop_pm.map(|x| (format!("port:{}:drop", p.name), x)));
    }
    for d in &s.disks {
        v.extend(d.mb_s_read.map(|x| (format!("disk:{}:read", d.name), x)));
        v.extend(d.mb_s_write.map(|x| (format!("disk:{}:write", d.name), x)));
    }
    if let (Some(n), Some(max)) = (s.offload.conntrack_count, s.offload.conntrack_max.filter(|m| *m > 0)) {
        v.push(("flows:fill".into(), n as f64 * 100.0 / max as f64));
    }
    if let Some(n) = &s.offload.nft {
        v.extend(nft::history(n));
    }
    if let Some(t) = &s.tc {
        v.extend(tc::history(t));
    }
    v
}

/// What the previous sample looked like, to log changes.
#[derive(Default)]
struct View {
    started: bool,
    links: HashMap<String, (bool, Option<u32>)>,
    modules: HashMap<String, bool>,
    findings: HashSet<String>,
    /// when a finding was last logged: one that comes and goes must not flood the event log
    logged: HashMap<String, f64>,
}

impl View {
    fn diff(&mut self, s: &BoardState, log: &EventLog) {
        let first = !self.started;
        self.started = true;
        for p in s.ports.iter().filter(|p| p.max_mbps.is_some()) {
            let cur = (p.up, p.speed);
            let old = self.links.insert(p.name.clone(), cur);
            if first || old.is_none_or(|o| o == cur) {
                continue;
            }
            let what = match (p.up, p.speed) {
                (false, _) => "link down".to_string(),
                (true, Some(m)) => format!("link up, {m} Mb/s"),
                _ => "link up".to_string(),
            };
            log.push(if p.up { "info" } else { "warn" }, "port", format!("{} ({}): {what}", p.title, p.name));
        }
        for c in &s.cages {
            if self.modules.insert(c.cage.clone(), c.present).is_some_and(|o| o != c.present) {
                let m = c.module.as_ref().map(|m| format!(": {} {} ({})", m.vendor, m.part, m.kind)).unwrap_or_default();
                log.push("info", "port", format!("{}: module {}{m}", c.title, if c.present { "inserted" } else { "removed" }));
            }
        }
        let now: HashSet<String> = s.health.iter().map(|f| f.id.clone()).collect();
        for f in s.health.iter().filter(|f| f.level != "info" && !self.findings.contains(&f.id)) {
            if self.logged.get(&f.id).is_some_and(|t| (s.ts - t).abs() < RELOG_SECS) {
                continue;
            }
            self.logged.insert(f.id.clone(), s.ts);
            log.push(if f.level == "bad" { "error" } else { "warn" }, "health", format!("{}{}{}", f.title, if f.detail.is_empty() { "" } else { ": " }, f.detail));
        }
        self.findings = now;
    }
}

pub struct Board {
    json: Mutex<Arc<String>>,
    conns: Mutex<Arc<Vec<offload::Conn>>>,
    names: Option<Arc<resolve::Names>>,
    pub conn_log: Option<Arc<connlog::ConnLog>>,
}

enum Feed {
    Real(Box<Sampler>),
    Demo(demo::Demo),
}

impl Feed {
    fn new(cfg: BoardCfg) -> Self {
        if cfg.demo { Feed::Demo(Default::default()) } else { Feed::Real(Box::new(Sampler::new(cfg, fs::Fs::new("/")))) }
    }
    fn sample(&mut self, now: f64) -> BoardState {
        match self {
            Feed::Real(s) => s.sample(now),
            Feed::Demo(d) => {
                let mut s = d.sample(now);
                s.health = health::judge(&s);
                s
            }
        }
    }
}

/// Two samples `gap` apart, for `--once` and `--check`.
pub fn sample_twice(cfg: BoardCfg, gap: Duration) -> BoardState {
    let mut f = Feed::new(cfg);
    f.sample(now_ts());
    std::thread::sleep(gap);
    f.sample(now_ts())
}

impl Board {
    pub fn start(cfg: BoardCfg, interval: f64, col: Arc<Collector>, log: Arc<EventLog>) -> Arc<Self> {
        let names = cfg.resolve.then(|| if cfg.demo { resolve::Names::demo() } else { resolve::Names::start(log.clone()) });
        let me = Arc::new(Self { json: Mutex::new(Arc::new("{}".into())), conns: Default::default(), names, conn_log: cfg.conn_log.clone() });
        let out = me.clone();
        std::thread::Builder::new()
            .name("board".into())
            .spawn(move || {
                let (mut feed, mut view) = (Feed::new(cfg.clone()), View::default());
                loop {
                    let t0 = Instant::now();
                    let now = now_ts();
                    // a parser bug must not take the panel down for good
                    match catch_unwind(AssertUnwindSafe(|| feed.sample(now))) {
                        Ok(s) => {
                            view.diff(&s, &log);
                            col.record(now, series(&s));
                            col.record_long(now, long_series(&s));
                            let old = std::mem::replace(&mut *out.conns.lock().unwrap_or_else(|e| e.into_inner()), s.conns.clone());
                            // once per reading; a table that cannot be read is not an empty one
                            if let Some(l) = cfg.conn_log.as_ref().filter(|_| s.offload.flows.is_some() && !Arc::ptr_eq(&old, &s.conns)) {
                                let step = || {
                                    let lan = if cfg.demo { connlog::Lan::demo() } else { connlog::Lan::read(&fs::Fs::new("/")) };
                                    l.step(&s.conns, &lan, out.names.as_deref(), &col.station_names(), now);
                                };
                                if catch_unwind(AssertUnwindSafe(step)).is_err() {
                                    log.push("error", "system", "connection log panicked; this reading is not in it");
                                }
                            }
                            let j = serde_json::to_string(&s).unwrap_or_else(|_| "{}".into());
                            *out.json.lock().unwrap_or_else(|e| e.into_inner()) = Arc::new(j);
                        }
                        Err(_) => {
                            log.push("error", "system", "board sampler panicked; restarted");
                            feed = Feed::new(cfg.clone());
                        }
                    }
                    let wait = Duration::from_secs_f64(interval).saturating_sub(t0.elapsed());
                    std::thread::sleep(wait.max(Duration::from_millis(200)));
                }
            })
            .expect("spawn board sampler");
        me
    }

    pub fn connections(&self, path: Option<offload::Path>, query: &str, limit: usize) -> String {
        let c = self.conns.lock().unwrap_or_else(|e| e.into_inner()).clone();
        offload::connections_json(&c, path, query, limit, self.names.as_deref())
    }

    pub fn json(&self) -> Arc<String> {
        self.json.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

pub fn text_summary(s: &BoardState) -> String {
    let mut o = vec![format!("{}  (kernel {})", s.identity.model, s.identity.kernel)];
    let f = |v: Option<f64>, u: &str| v.map_or("-".into(), |x| format!("{x}{u}"));
    o.push(format!(
        "cpu {}  {} MHz  mem {}  fan {}  power {}",
        f(s.cpu.busy_pct, "%"),
        s.cpu.freq_mhz.unwrap_or(0),
        f(s.mem.as_ref().map(|m| m.used_pct), "%"),
        f(s.fan.as_ref().and_then(|x| x.duty_pct), "%"),
        f(s.power.as_ref().map(|p| p.watts), " W")
    ));
    o.extend(s.zones.iter().map(|z| format!("temp {:<28} {:.1} C", z.name, z.temp)));
    o.extend(s.chips.iter().filter_map(|c| Some(format!("temp {:<28} {:.1} C", c.label, c.temp?))));
    for p in s.ports.iter().filter(|p| p.max_mbps.is_some()) {
        let link = if p.up { p.speed.map_or("up".into(), |m| format!("{m} Mb/s")) } else { "down".into() };
        o.push(format!("port {:<10} {:<30} {:<11} in {} out {} Mb/s", p.name, p.title, link, f(p.mbps_rx, ""), f(p.mbps_tx, "")));
    }
    o.extend(s.health.iter().map(|h| format!("{} {}: {}", if h.level == "info" { "i" } else { "!" }, h.title, h.detail)));
    o.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_changes_are_logged_once_and_not_on_the_first_sample() {
        let log = EventLog::default();
        let mut v = View::default();
        let mut s = demo::Demo::default().sample(1_700_000_000.0);
        let n = |l: &EventLog| l.all().iter().filter(|e| e.kind == "port").count();
        v.diff(&s, &log);
        assert_eq!(n(&log), 0);
        let i = s.ports.iter().position(|p| p.up).unwrap();
        (s.ports[i].up, s.ports[i].speed) = (false, None);
        v.diff(&s, &log);
        v.diff(&s, &log);
        assert_eq!(n(&log), 1);
        assert!(log.all().iter().any(|e| e.msg.ends_with("link down")));
    }

    #[test]
    fn long_series_of_a_sample() {
        let mut d = demo::Demo::default();
        d.sample(1_700_000_000.0);
        let v: HashMap<String, f64> = long_series(&d.sample(1_700_000_002.0)).into_iter().collect();
        assert_eq!((v["port:eth1:up"], v["port:lan4:up"]), (1.0, 0.0));
        for k in ["port:eth1:err", "port:lan3:drop", "disk:mmcblk0:write", "disk:nvme0n1:read", "flows:fill", "tc:eth1:drop", "tc:eth2:backlog", "nft:inet fw4|guest_in", "nft:inet fw4/input_wan|syn flood"] {
            assert!(v.contains_key(k), "{k} missing: {:?}", v.keys());
        }
        assert!(v["flows:fill"] > 0.0 && v["flows:fill"] < 100.0);
    }

    #[test]
    fn a_flapping_finding_is_logged_once() {
        let (log, mut v) = (EventLog::default(), View::default());
        let f = health::Finding { level: "warn", id: "err:lan1".into(), title: "LAN 1: 3 new errors".into(), detail: String::new() };
        for i in 0..10 {
            let health = if i % 2 == 0 { vec![f.clone()] } else { vec![] };
            v.diff(&BoardState { ts: 100.0 + i as f64 * 2.0, health, ..Default::default() }, &log);
        }
        assert_eq!(log.all().len(), 1);
    }

    #[test]
    fn an_empty_system_samples_without_panicking() {
        let t = fs::fixture::Tree::new("empty");
        let mut s = Sampler::new(BoardCfg::default(), t.fs());
        let b = s.sample(1.0);
        assert!(b.ports.is_empty() && b.power.is_none());
        assert_eq!(b.slots.len(), 4, "the board's slots are listed even when nothing was probed");
        serde_json::to_string(&b).unwrap();
    }
}
