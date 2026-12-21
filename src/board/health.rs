//! Turns a sample into a short list of things worth a look. Pure function, no thresholds hidden
//! elsewhere.
use super::BoardState;
use serde::Serialize;

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Finding {
    /// "bad" | "warn" | "info"
    pub level: &'static str,
    /// stable id: a finding is logged when its id first appears
    pub id: String,
    pub title: String,
    pub detail: String,
}

pub fn judge(s: &BoardState) -> Vec<Finding> {
    let mut v = vec![];
    let mut add = |level, id: String, title: String, detail: String| v.push(Finding { level, id, title, detail });

    for z in &s.zones {
        let limit = z.trips.iter().find(|t| t.0 == "hot" || t.0 == "critical").map_or(120.0, |t| t.1);
        if z.temp >= limit - 10.0 {
            add("bad", format!("temp:{}", z.name), format!("{} at {:.0} °C", z.name, z.temp), format!("within 10 °C of its {limit:.0} °C limit"));
        } else if z.temp >= 85.0 {
            add("warn", format!("temp:{}", z.name), format!("{} at {:.0} °C", z.name, z.temp), format!("limit is {limit:.0} °C"));
        }
        // the lowest "active" trip starts the fan; give the governor some margin before complaining
        let start = z.trips.iter().find(|t| t.0 == "active").map(|t| t.1);
        if let (Some(start), Some(f)) = (start, &s.fan) {
            if z.temp > start + 5.0 && f.level == Some(0) {
                add("warn", "fan:off".into(), "Fan is off".into(), format!("{} is {:.0} °C and the fan should start at {start:.0} °C", z.name, z.temp));
            }
        }
    }
    for c in &s.chips {
        if !c.alarms.is_empty() {
            add("warn", format!("alarm:{}", c.id), format!("{}: module alarm", c.label), c.alarms.join(", "));
        }
        let hot = if c.id.starts_with("nvme") { 80.0 } else { 100.0 };
        if c.temp.is_some_and(|t| t >= hot) {
            add("warn", format!("temp:{}", c.id), format!("{} at {:.0} °C", c.label, c.temp.unwrap()), String::new());
        }
    }
    for c in s.cages.iter().filter(|c| c.present) {
        if c.tx_fault {
            add("bad", format!("sfp:{}:fault", c.cage), format!("{}: transmitter fault", c.title), "the module reports TX_FAULT".into());
        } else if c.rx_los && !c.tx_disable {
            add("warn", format!("sfp:{}:los", c.cage), format!("{}: no signal", c.title), "module inserted, nothing received (RX_LOS)".into());
        }
    }
    for p in s.ports.iter().filter(|p| p.max_mbps.is_some()) {
        let name = if p.title.is_empty() { &p.name } else { &p.title };
        if p.new_errors > 0 {
            add("warn", format!("err:{}", p.name), format!("{name}: {} new errors", p.new_errors), "since the previous sample; check cable or module".into());
        }
        if p.up && p.duplex.as_deref() == Some("half") {
            add("warn", format!("duplex:{}", p.name), format!("{name} runs half duplex"), "usually a failed autonegotiation".into());
        }
        if p.util_pct.is_some_and(|u| u >= 90.0) {
            let why = if p.role == "uplink" { "all LAN ports of this switch share it" } else { "the link itself is the bottleneck" };
            add("warn", format!("util:{}", p.name), format!("{name} is {:.0} % full", p.util_pct.unwrap()), why.into());
        }
    }
    for s in s.slots.iter().filter(|s| !s.devices.is_empty()) {
        if s.degraded {
            let f = |g: Option<f64>, w: Option<u32>| format!("{} GT/s x{}", g.unwrap_or(0.0), w.unwrap_or(0));
            add("warn", format!("pcie:{}", s.controller), format!("{}: slow PCIe link", s.title), format!("running {}, both ends can do {}", f(s.speed_gt, s.width), f(s.best_speed_gt, s.best_width)));
        }
        if s.aer_fatal > 0 {
            add("warn", format!("aer:{}", s.controller), format!("{}: {} uncorrectable PCIe errors", s.title, s.aer_fatal), "since boot".into());
        }
    }
    // mt7988a_bpi-r4_defconfig boots with the userspace governor: the clock then stays where it is
    if s.cpu.governor.as_deref() == Some("userspace") {
        if let (Some(cur), Some(max)) = (s.cpu.freq_mhz, s.cpu.freq_max_mhz) {
            if cur < max {
                add("warn", "cpufreq".into(), format!("CPU fixed at {cur} MHz of {max}"), "the cpufreq governor is \"userspace\" and nothing raises the clock; try schedutil or performance".into());
            }
        }
    }
    if let (Some(n), Some(max)) = (s.offload.conntrack_count, s.offload.conntrack_max.filter(|m| *m > 0)) {
        if n * 10 >= max * 8 {
            add("warn", "conntrack".into(), "Connection table nearly full".into(), format!("{n} of {max}; new connections are dropped when it is full"));
        }
    }
    if s.mem.as_ref().is_some_and(|m| m.used_pct >= 90.0) {
        add("warn", "mem".into(), format!("Memory {:.0} % used", s.mem.as_ref().unwrap().used_pct), String::new());
    }
    for d in &s.disks {
        if d.pre_eol.is_some_and(|p| p >= 2) || d.life_used_pct.is_some_and(|l| l >= 80) {
            add("warn", format!("wear:{}", d.name), format!("{}: flash is wearing out", d.name), format!("about {} % of the rated life used", d.life_used_pct.unwrap_or(0)));
        }
    }
    for m in s.mounts.iter().filter(|m| !m.read_only && m.used_pct >= 90.0) {
        add("warn", format!("full:{}", m.at), format!("{} is {:.0} % full", m.at, m.used_pct), format!("{} MB, {}", m.size_mb, m.dev));
    }
    if let Some(o) = s.clock.rtc_offset_s.filter(|o| o.abs() > 60.0) {
        add("info", "rtc".into(), "Battery clock is off".into(), format!("the RTC differs from the system time by {o:.0} s; `hwclock -w` sets it"));
    }
    let o = &s.offload;
    for f in o.nft.iter().flat_map(|n| &n.flowtables) {
        let name = format!("{} @{}", f.table, f.name);
        if !f.used {
            add("warn", format!("ft:{name}:unused"), format!("Flowtable {name} is never filled"), format!("no rule has `flow add @{}`, so nothing is offloaded through it", f.name));
        } else if !f.offload && o.ppe_units > 0 {
            add("info", format!("ft:{name}:sw"), format!("Flowtable {name} is software only"), "it has no `flags offload`, so the PPE is not used".into());
        }
        if f.used && !f.counter {
            add("info", format!("ft:{name}:counter"), format!("Flowtable {name} does not count"), "add `counter` to it; until then offloaded traffic is missing from every byte count here".into());
        }
    }
    if o.acct == Some(false) && o.nft.as_ref().is_some_and(|n| !n.flowtables.is_empty()) {
        add("info", "acct".into(), "Connection accounting is off".into(), "traffic by path needs sysctl net.netfilter.nf_conntrack_acct=1 (applies to new connections)".into());
    }
    if o.wed_enabled == Some(false) {
        add("info", "wed".into(), "Wi-Fi offload (WED) is off".into(), "mt7996e runs with wed_enable=N; Wi-Fi traffic goes through the CPU".into());
    }
    v.sort_by_key(|f| ["bad", "warn", "info"].iter().position(|l| *l == f.level));
    v
}

#[cfg(test)]
mod tests {
    use super::super::{demo, *};
    use super::*;

    fn ids(s: &BoardState) -> Vec<String> {
        judge(s).into_iter().filter(|f| f.level != "info").map(|f| f.id).collect()
    }

    #[test]
    fn quiet_board_has_no_findings() {
        assert!(judge(&BoardState::default()).is_empty());
    }

    #[test]
    fn heat_fan_clock_and_links() {
        let mut s = BoardState {
            zones: vec![sensors::Zone { name: "cpu-thermal".into(), temp: 60.0, trips: vec![("active".into(), 40.0), ("hot".into(), 120.0)] }],
            fan: Some(sensors::Fan { level: Some(0), ..Default::default() }),
            ..Default::default()
        };
        assert_eq!(ids(&s), ["fan:off"]);
        s.fan = None;
        s.zones[0].temp = 112.0;
        assert_eq!(judge(&s)[0].level, "bad");
        s.zones.clear();
        (s.cpu.governor, s.cpu.freq_mhz, s.cpu.freq_max_mhz) = (Some("userspace".into()), Some(800), Some(1800));
        assert_eq!(ids(&s), ["cpufreq"]);
        s.cpu.freq_mhz = Some(1800);
        assert!(ids(&s).is_empty());
    }

    #[test]
    fn flowtable_mistakes() {
        let mut s = BoardState::default();
        let ft = |used, offload, counter| nft::Flowtable { table: "inet fw4".into(), name: "ft".into(), used, offload, counter, ..Default::default() };
        let mut got = |f| {
            s.offload.ppe_units = 3;
            s.offload.nft = Some(nft::Nft { flowtables: vec![f], counters: vec![] });
            judge(&s).into_iter().map(|f| f.id.rsplit(':').next().unwrap().to_string()).collect::<Vec<_>>()
        };
        assert!(got(ft(true, true, true)).is_empty());
        assert_eq!(got(ft(false, true, true)), ["unused"]);
        assert_eq!(got(ft(true, false, false)), ["sw", "counter"]);
    }

    #[test]
    fn demo_shows_a_few_findings() {
        let s = demo::Demo::default().sample(1_700_000_000.0);
        assert!(!judge(&s).is_empty());
    }
}
