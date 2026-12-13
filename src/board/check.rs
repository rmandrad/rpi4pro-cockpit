//! Board half of `--check`: says for every source whether it is there and what it read, so that a
//! first run on the hardware shows at once which assumptions about the device tree hold.
use super::{BoardCfg, BoardState};
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum L {
    Ok,
    Info,
    Warn,
    Fail,
}

pub fn judge(s: &BoardState) -> Vec<(L, String)> {
    let mut v = vec![];
    let i = &s.identity;
    v.push(match (i.is_8x, i.is_r4pro) {
        (true, _) => (L::Ok, format!("board: {}", i.model)),
        (_, true) => (L::Warn, format!("board: {}; the port names are the ones of the 8X", i.model)),
        _ => (L::Warn, format!("board: {}; not a BPI-R4 Pro, ports and slots will not be recognised", i.model)),
    });
    let on = |o: &Option<String>| o.clone().unwrap_or_else(|| "not set by an overlay".into());
    v.push((L::Info, format!("muxes: WAN {}, LAN {}, M.2 {} and {}", on(&i.mux.wan), on(&i.mux.lan), on(&i.mux.m2_a), on(&i.mux.m2_b))));

    let titles = |role: &str| s.ports.iter().filter(|p| p.role == role).map(|p| format!("{}={}", p.title, p.name)).collect::<Vec<_>>();
    for (role, want, what) in [("wan", 1, "WAN port"), ("lan", 5, "LAN ports"), ("uplink", 2, "switch uplinks")] {
        let t = titles(role);
        let lvl = if t.len() >= want { L::Ok } else if i.is_8x { L::Fail } else { L::Warn };
        v.push((lvl, format!("{what}: {} found, at least {want} expected{}{}", t.len(), if t.is_empty() { "" } else { ": " }, t.join(", "))));
    }
    let mut need = |ok: bool, good: String, bad: &str| v.push(if ok { (L::Ok, good) } else { (L::Warn, bad.to_string()) });
    need(!s.zones.is_empty(), format!("temperature: {}", s.zones.iter().map(|z| format!("{} {:.1} °C", z.name, z.temp)).collect::<Vec<_>>().join(", ")), "no thermal zone (CONFIG_MTK_LVTS_THERMAL)");
    need(s.fan.is_some(), format!("fan: {:?}", s.fan), "no pwm-fan (CONFIG_SENSORS_PWM_FAN)");
    need(
        s.power.is_some(),
        s.power.as_ref().map_or(String::new(), |p| format!("INA226: {} V, {} A, {} W{}", p.volts, p.amps, p.watts, if p.calibrated { "" } else { " (assumes a 10 mOhm shunt: compare with a power meter, then use --shunt-mohm)" })),
        if s.power_silent {
            "INA226 is in the device tree but its driver failed to start: the chip does not answer, probably not fitted. No power readings"
        } else {
            "no INA226 under /sys/bus/iio/devices (CONFIG_INA2XX_ADC)"
        },
    );
    need(s.chips.iter().any(|c| c.id.starts_with("phy-")), format!("other sensors: {}", s.chips.iter().map(|c| c.label.clone()).collect::<Vec<_>>().join(", ")), "no AS21xxx PHY temperature in hwmon (PHY firmware loaded?)");
    need(!s.cages.is_empty(), format!("SFP cages: {}", s.cages.iter().map(|c| format!("{} {}", c.title, if c.present { "occupied" } else { "empty" })).collect::<Vec<_>>().join(", ")), "no SFP state in debugfs (run as root with debugfs mounted)");
    need(s.slots.iter().any(|s| s.enabled), format!("PCIe: {}", s.slots.iter().filter(|s| s.enabled).map(|s| format!("{} ({} device(s))", s.title, s.devices.len())).collect::<Vec<_>>().join(", ")), "no PCIe controller recognised");
    need(s.offload.flows.is_some(), format!("flow offload: {} hardware, {} partly, {} software, {} normal", s.offload.flows.as_ref().map_or(0, |f| f.hw), s.offload.flows.as_ref().map_or(0, |f| f.part), s.offload.flows.as_ref().map_or(0, |f| f.sw), s.offload.flows.as_ref().map_or(0, |f| f.slow)), "/proc/net/nf_conntrack not readable (run as root, load nf_conntrack)");
    need(s.offload.nft.is_some(), s.offload.nft.as_ref().map_or(String::new(), |n| format!("nftables: {} flowtable(s){}, {} counters", n.flowtables.len(), n.flowtables.iter().map(|f| format!(" [{} @{}: offload {}, counter {}]", f.table, f.name, f.offload, f.counter)).collect::<String>(), n.counters.len())), &format!("nftables not readable: {}", s.offload.nft_error.as_deref().unwrap_or("nft missing")));
    need(s.tc.is_some(), s.tc.as_ref().map_or(String::new(), |t| format!("tc: {} queues, {} classes, {} filters", t.qdiscs.len(), t.classes.len(), t.filters.len())), &format!("tc not readable: {}", s.tc_error.as_deref().unwrap_or("tc missing")));
    need(s.offload.acct == Some(true), "conntrack accounting is on".into(), "net.netfilter.nf_conntrack_acct is not 1: no traffic by path");
    need(s.offload.crypto.bound, format!("EIP-197: {} algorithms", s.offload.crypto.algs), "EIP-197 driver not bound (modprobe crypto_safexcel; firmware?)");
    for h in &s.health {
        v.push((L::Info, format!("finding: {}: {}", h.title, h.detail)));
    }
    v
}

/// Prints the report; returns whether nothing failed.
pub fn run(cfg: BoardCfg) -> bool {
    let names = cfg.resolve.then(super::resolve::probe);
    let mut r = judge(&super::sample_twice(cfg, Duration::from_secs(1)));
    r.extend(names.map(|n| match n {
        Ok(()) => (L::Ok, "connection names: systemd-resolved reports its lookups".into()),
        Err(e) => (L::Warn, format!("connection names: no lookups from systemd-resolved: {e}")),
    }));
    println!("\n== Board ==");
    for (l, t) in &r {
        println!("[{}] {t}", match l { L::Ok => " OK ", L::Info => "INFO", L::Warn => "WARN", L::Fail => "FAIL" });
    }
    !r.iter().any(|x| x.0 == L::Fail)
}

#[cfg(test)]
mod tests {
    use super::super::demo::Demo;
    use super::*;

    #[test]
    fn complete_board_passes_and_missing_ports_fail() {
        let mut s = Demo::default().sample(1.0);
        assert!(judge(&s).iter().all(|x| x.0 != L::Fail && x.0 != L::Warn), "{:?}", judge(&s));
        s.ports.retain(|p| p.role != "wan");
        assert!(judge(&s).iter().any(|x| x.0 == L::Fail && x.1.starts_with("WAN port")));
    }
}
