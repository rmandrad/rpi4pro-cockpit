//! CPU, clocks, memory, interrupts and the identity of the board.
use super::fs::Fs;
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Serialize, Clone, Default, Debug)]
pub struct Identity {
    pub model: String,
    pub is_r4pro: bool,
    pub is_8x: bool,
    pub kernel: String,
    /// which way the board's muxes are switched, from the GPIO hogs of the applied DT overlays
    pub mux: Mux,
}

/// `None` = no overlay selected it (the mux keeps whatever the boot loader left).
#[derive(Serialize, Clone, Default, Debug, PartialEq)]
pub struct Mux {
    /// "phy" (RJ45) or "sfp"
    pub wan: Option<String>,
    pub lan: Option<String>,
    /// "CN13" / "CN15"
    pub m2_a: Option<String>,
    /// "CN14" / "CN18"
    pub m2_b: Option<String>,
}

const PINCTRL: &str = "/proc/device-tree/soc/pinctrl@1001f000";

pub fn mux(fs: &Fs) -> Mux {
    let pick = |side: &str| {
        ["phy", "sfp"].iter().find(|k| fs.exists(&format!("{PINCTRL}/{side}-{k}-hog"))).map(|k| k.to_string())
    };
    // "pcie2-cn13-hog"
    let m2 = |node: &str| {
        let t = fs.text(&format!("{PINCTRL}/{node}/line-name"))?;
        t.split('-').find(|p| p.starts_with("cn")).map(str::to_uppercase)
    };
    Mux { wan: pick("wan"), lan: pick("lan"), m2_a: m2("pcie-2-hog"), m2_b: m2("pcie-3-hog") }
}

pub fn identity(fs: &Fs) -> Identity {
    let compat = fs.text("/proc/device-tree/compatible").unwrap_or_default();
    Identity {
        model: fs.text("/proc/device-tree/model").unwrap_or_else(|| "unknown board".into()),
        is_r4pro: compat.contains("bananapi,bpi-r4-pro"),
        is_8x: compat.contains("bananapi,bpi-r4-pro-8x"),
        kernel: fs.text("/proc/sys/kernel/osrelease").unwrap_or_default(),
        mux: mux(fs),
    }
}

/// Jiffies of one `/proc/stat` cpu line.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct CpuTicks {
    pub total: u64,
    pub idle: u64,
    pub softirq: u64,
}

pub fn parse_stat(t: &str) -> BTreeMap<String, CpuTicks> {
    t.lines()
        .filter(|l| l.starts_with("cpu"))
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let name = it.next()?.to_string();
            // user nice system idle iowait irq softirq steal (guest time is already in user)
            let v: Vec<u64> = it.take(8).filter_map(|x| x.parse().ok()).collect();
            (v.len() >= 7).then(|| (name, CpuTicks { total: v.iter().sum(), idle: v[3] + v[4], softirq: v[6] }))
        })
        .collect()
}

#[derive(Serialize, Clone, Default, Debug)]
pub struct Cpu {
    /// overall and per-core busy %, and the softirq (packet processing) part of it
    pub busy_pct: Option<f64>,
    pub softirq_pct: Option<f64>,
    pub cores: Vec<Core>,
    pub load: Vec<f64>,
    pub freq_mhz: Option<u32>,
    pub freq_max_mhz: Option<u32>,
    pub governor: Option<String>,
    /// other clock domains under devfreq (the CCI interconnect)
    pub devfreq: Vec<(String, u32)>,
    pub uptime_s: Option<f64>,
}

#[derive(Serialize, Clone, Default, Debug)]
pub struct Core {
    pub busy_pct: f64,
    pub softirq_pct: f64,
    /// packets dropped / polls cut short since boot (softnet_stat)
    pub drops: u64,
    pub squeezed: u64,
}

fn pct(cur: CpuTicks, prev: CpuTicks) -> Option<(f64, f64)> {
    let total = cur.total.checked_sub(prev.total).filter(|t| *t > 0)? as f64;
    let idle = cur.idle.saturating_sub(prev.idle) as f64;
    let soft = cur.softirq.saturating_sub(prev.softirq) as f64;
    let r = |x: f64| (x * 1000.0 / total).round() / 10.0;
    Some((r((total - idle).max(0.0)), r(soft)))
}

/// (dropped, time_squeeze) per online CPU; hex columns, see `softnet_seq_show()`.
pub fn parse_softnet(t: &str) -> Vec<(u64, u64)> {
    t.lines()
        .map(|l| {
            let c: Vec<u64> = l.split_whitespace().map(|x| u64::from_str_radix(x, 16).unwrap_or(0)).collect();
            (c.get(1).copied().unwrap_or(0), c.get(2).copied().unwrap_or(0))
        })
        .collect()
}

#[derive(Default)]
pub struct CpuReader {
    prev: BTreeMap<String, CpuTicks>,
}

impl CpuReader {
    pub fn read(&mut self, fs: &Fs) -> Cpu {
        let cur = parse_stat(&fs.text("/proc/stat").unwrap_or_default());
        let soft = parse_softnet(&fs.text("/proc/net/softnet_stat").unwrap_or_default());
        let rate = |k: &str| pct(*cur.get(k)?, *self.prev.get(k)?);
        let all = rate("cpu");
        let mut cores = vec![];
        for n in 0.. {
            let k = format!("cpu{n}");
            if !cur.contains_key(&k) {
                break;
            }
            let (busy_pct, softirq_pct) = rate(&k).unwrap_or_default();
            let (drops, squeezed) = soft.get(n).copied().unwrap_or_default();
            cores.push(Core { busy_pct, softirq_pct, drops, squeezed });
        }
        self.prev = cur;
        let p = "/sys/devices/system/cpu/cpufreq/policy0";
        let mhz = |f: &str| fs.num::<u64>(&format!("{p}/{f}")).map(|k| (k / 1000) as u32);
        Cpu {
            busy_pct: all.map(|x| x.0),
            softirq_pct: all.map(|x| x.1),
            cores,
            load: fs.text("/proc/loadavg").unwrap_or_default().split_whitespace().take(3).filter_map(|x| x.parse().ok()).collect(),
            freq_mhz: mhz("scaling_cur_freq"),
            freq_max_mhz: mhz("cpuinfo_max_freq"),
            governor: fs.text(&format!("{p}/scaling_governor")),
            devfreq: fs
                .list("/sys/class/devfreq")
                .into_iter()
                .filter_map(|d| fs.num::<u64>(&format!("/sys/class/devfreq/{d}/cur_freq")).map(|f| (d, (f / 1_000_000) as u32)))
                .collect(),
            uptime_s: fs.text("/proc/uptime").and_then(|t| t.split_whitespace().next()?.parse().ok()),
        }
    }
}

#[derive(Serialize, Clone, Default, Debug, PartialEq)]
pub struct Mem {
    pub total_mb: u64,
    pub available_mb: u64,
    pub cached_mb: u64,
    pub slab_mb: u64,
    pub used_pct: f64,
}

pub fn parse_meminfo(t: &str) -> Option<Mem> {
    let kb = |k: &str| t.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix(':')?.split_whitespace().next()?.parse::<u64>().ok());
    let (total, avail) = (kb("MemTotal").filter(|t| *t > 0)?, kb("MemAvailable")?);
    Some(Mem {
        total_mb: total / 1024,
        available_mb: avail / 1024,
        cached_mb: kb("Cached").unwrap_or(0) / 1024,
        slab_mb: kb("Slab").unwrap_or(0) / 1024,
        used_pct: ((total.saturating_sub(avail)) as f64 * 1000.0 / total as f64).round() / 10.0,
    })
}

/// Total count of every `/proc/interrupts` line whose action name contains `name`.
pub fn irq_count(t: &str, name: &str) -> Option<u64> {
    let ncpu = t.lines().next()?.split_whitespace().count();
    let mut sum = None;
    for l in t.lines().skip(1).filter(|l| l.contains(name)) {
        let n: u64 = l.split_whitespace().skip(1).take(ncpu).filter_map(|x| x.parse::<u64>().ok()).sum();
        *sum.get_or_insert(0) += n;
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::super::fs::fixture::Tree;
    use super::*;

    #[test]
    fn cpu_percentages_come_from_deltas() {
        let t = Tree::new("cpu");
        t.file("proc/stat", "cpu  100 0 100 800 0 0 0 0 0 0\ncpu0 100 0 100 800 0 0 0 0 0 0\nintr 5\n");
        t.file("proc/net/softnet_stat", "0000a1b2 00000003 0000000f 00000000\n");
        t.file("sys/devices/system/cpu/cpufreq/policy0/scaling_cur_freq", "1800000\n");
        t.file("sys/class/devfreq/cci/cur_freq", "1080000000\n");
        let mut r = CpuReader::default();
        let a = r.read(&t.fs());
        assert_eq!((a.busy_pct, a.freq_mhz), (None, Some(1800)), "no rate from a single sample");
        assert_eq!((a.cores[0].drops, a.cores[0].squeezed), (3, 15), "softnet_stat is hex");
        assert_eq!(a.devfreq, vec![("cci".to_string(), 1080)]);
        t.file("proc/stat", "cpu  150 0 100 820 0 0 30 0 0 0\ncpu0 150 0 100 820 0 0 30 0 0 0\n");
        let b = r.read(&t.fs());
        assert_eq!((b.busy_pct, b.softirq_pct), (Some(80.0), Some(30.0)));
    }

    #[test]
    fn mux_positions_from_overlay_hogs() {
        let t = Tree::new("mux");
        let p = "proc/device-tree/soc/pinctrl@1001f000";
        t.file("proc/device-tree/model", "Bananapi BPI-R4 Pro 8X\0");
        t.file("proc/device-tree/compatible", "bananapi,bpi-r4-pro-8x\0bananapi,bpi-r4-pro\0mediatek,mt7988a\0");
        t.file(&format!("{p}/wan-sfp-hog/line-name"), "wan-sfp-hog\0");
        t.file(&format!("{p}/pcie-2-hog/line-name"), "pcie2-cn13-hog\0");
        t.file(&format!("{p}/pcie-3-hog/gpio-hog"), "");
        let i = identity(&t.fs());
        assert_eq!((i.model.as_str(), i.is_8x, i.is_r4pro), ("Bananapi BPI-R4 Pro 8X", true, true));
        assert_eq!(i.mux, Mux { wan: Some("sfp".into()), lan: None, m2_a: Some("CN13".into()), m2_b: None });
    }

    #[test]
    fn interrupts_and_memory() {
        let t = "           CPU0       CPU1\n 120:       1000         20     GICv3 148 Level     15600000.crypto\n 121:          5          5     GICv3 149 Level     15600000.crypto\n 130: 7 7 GICv3 9 Level 15100000.ethernet TX\n";
        assert_eq!(irq_count(t, "15600000.crypto"), Some(1030));
        assert_eq!(irq_count(t, "nothing"), None);
        let m = parse_meminfo("MemTotal:        8000000 kB\nMemFree: 1 kB\nMemAvailable:    6000000 kB\nCached: 1024000 kB\nSlab: 204800 kB\n").unwrap();
        assert_eq!((m.used_pct, m.cached_mb, m.slab_mb), (25.0, 1000, 200));
    }
}
