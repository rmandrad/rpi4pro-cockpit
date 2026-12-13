//! PCIe slots, USB, storage, RTC and watchdog.
use super::fs::Fs;
use super::soc::Mux;
use serde::Serialize;
use std::collections::HashMap;

#[derive(Serialize, Clone, Default, Debug, PartialEq)]
pub struct Slot {
    pub title: String,
    pub controller: String,
    /// the root port was probed (the controller is enabled and trained or at least registered)
    pub enabled: bool,
    pub devices: Vec<PciDev>,
    /// link as the root port sees it, and the best both ends can do
    pub speed_gt: Option<f64>,
    pub width: Option<u32>,
    pub best_speed_gt: Option<f64>,
    pub best_width: Option<u32>,
    pub degraded: bool,
    pub aer_correctable: u64,
    pub aer_fatal: u64,
}

#[derive(Serialize, Clone, Default, Debug, PartialEq)]
pub struct PciDev {
    pub addr: String,
    pub id: String,
    pub class: String,
    pub driver: Option<String>,
}

/// Controller address -> connector. The addresses identify the slot; the PCI domain numbers do
/// not follow the node names (pcie2 @11280000 is domain 3, pcie3 @11290000 domain 2).
fn slot_title(ctrl: &str, mux: &Mux) -> Option<String> {
    let m2 = |cn: &Option<String>, m: (&str, &str), b: (&str, &str)| match cn.as_deref() {
        Some(c) if c == m.0 => format!("M.2 {} key-M ({})", m.0, m.1),
        Some(c) if c == b.0 => format!("M.2 {} key-B ({})", b.0, b.1),
        _ => format!("M.2 {} key-M / {} key-B", m.0, b.0),
    };
    Some(match ctrl {
        "11300000" => "mPCIe (SIM2 side)".into(),
        "11310000" => "mPCIe (SIM3 side)".into(),
        "11280000" => m2(&mux.m2_a, ("CN13", "SSD1"), ("CN15", "SIM1")),
        "11290000" => m2(&mux.m2_b, ("CN14", "SSD2"), ("CN18", "SIM2")),
        _ => return None,
    })
}

fn class_name(c: &str) -> &'static str {
    match c.trim_start_matches("0x").get(..4).unwrap_or("") {
        "0108" => "NVMe SSD",
        "0280" | "0d80" | "0002" | "0000" => "wireless / network",
        "0200" => "Ethernet",
        "0106" => "SATA",
        "0c03" => "USB controller",
        x if x.starts_with("ff") => "modem / vendor specific",
        _ => "device",
    }
}

/// "8.0 GT/s PCIe" -> 8.0
fn gts(t: &str) -> Option<f64> {
    t.split_whitespace().next()?.parse().ok()
}

fn aer(fs: &Fs, d: &str, f: &str) -> u64 {
    fs.text(&format!("{d}/{f}"))
        .and_then(|t| t.lines().find(|l| l.starts_with("TOTAL_ERR"))?.split_whitespace().nth(1)?.parse().ok())
        .unwrap_or(0)
}

pub fn slots(fs: &Fs, mux: &Mux) -> Vec<Slot> {
    let base = "/sys/bus/pci/devices";
    let mut out: Vec<Slot> = ["11300000", "11310000", "11280000", "11290000"]
        .iter()
        .map(|c| Slot { title: slot_title(c, mux).unwrap(), controller: format!("pcie@{c}"), ..Default::default() })
        .collect();
    let mut best: HashMap<usize, (f64, u32)> = HashMap::new();
    for a in fs.list(base) {
        let d = format!("{base}/{a}");
        let Some(real) = fs.real(&d) else { continue };
        let Some(i) = out.iter().position(|s| real.contains(&format!("{}.pcie", &s.controller[5..]))) else { continue };
        let s = &mut out[i];
        s.enabled = true;
        let class = fs.text(&format!("{d}/class")).unwrap_or_default();
        let cap = (
            fs.text(&format!("{d}/max_link_speed")).and_then(|t| gts(&t)),
            fs.num::<u32>(&format!("{d}/max_link_width")).filter(|w| *w > 0 && *w < 255),
        );
        if let (Some(sp), Some(w)) = cap {
            let b = best.entry(i).or_insert((sp, w));
            *b = (b.0.min(sp), b.1.min(w));
        }
        s.aer_correctable += aer(fs, &d, "aer_dev_correctable");
        s.aer_fatal += aer(fs, &d, "aer_dev_fatal") + aer(fs, &d, "aer_dev_nonfatal");
        if class.starts_with("0x0604") {
            continue; // the root port itself
        }
        s.speed_gt = fs.text(&format!("{d}/current_link_speed")).and_then(|t| gts(&t));
        s.width = fs.num(&format!("{d}/current_link_width"));
        let id = |f: &str| fs.text(&format!("{d}/{f}")).unwrap_or_default().trim_start_matches("0x").to_string();
        s.devices.push(PciDev { addr: a, id: format!("{}:{}", id("vendor"), id("device")), class: class_name(&class).into(), driver: fs.link_name(&format!("{d}/driver")) });
    }
    for (i, s) in out.iter_mut().enumerate() {
        if let Some((sp, w)) = best.get(&i).filter(|_| !s.devices.is_empty()) {
            (s.best_speed_gt, s.best_width) = (Some(*sp), Some(*w));
            s.degraded = s.speed_gt.is_some_and(|x| x < *sp) || s.width.is_some_and(|x| x < *w);
        }
    }
    out
}

#[derive(Serialize, Clone, Default, Debug, PartialEq)]
pub struct Usb {
    pub port: String,
    pub name: String,
    pub mbps: Option<f64>,
}

pub fn usb(fs: &Fs) -> Vec<Usb> {
    let base = "/sys/bus/usb/devices";
    fs.list(base)
        .into_iter()
        .filter(|n| !n.contains(':') && !n.starts_with("usb"))
        .map(|n| {
            let g = |f: &str| fs.text(&format!("{base}/{n}/{f}")).unwrap_or_default();
            let name = format!("{} {}", g("manufacturer"), g("product")).trim().to_string();
            let name = if name.is_empty() { format!("{}:{}", g("idVendor"), g("idProduct")) } else { name };
            Usb { name, mbps: g("speed").parse().ok(), port: n }
        })
        .collect()
}

#[derive(Serialize, Clone, Default, Debug, PartialEq)]
pub struct Disk {
    pub name: String,
    pub model: String,
    pub size_gb: f64,
    pub mb_s_read: Option<f64>,
    pub mb_s_write: Option<f64>,
    /// eMMC: used share of the rated life in % (upper bound of the reported 10 % step)
    pub life_used_pct: Option<u32>,
    /// eMMC: 1 normal, 2 = 80 % of the spare blocks used, 3 = urgent
    pub pre_eol: Option<u32>,
}

#[derive(Serialize, Clone, Default, Debug, PartialEq)]
pub struct Ubi {
    pub name: String,
    pub total_blocks: u64,
    pub free_blocks: u64,
    pub bad_blocks: u64,
    pub reserved_for_bad: u64,
    pub max_erase_count: u64,
}

#[derive(Serialize, Clone, Default, Debug, PartialEq)]
pub struct Mount {
    pub at: String,
    pub dev: String,
    pub fs: String,
    pub size_mb: u64,
    pub used_pct: f64,
    pub read_only: bool,
}

#[derive(Default)]
pub struct DiskReader {
    prev: HashMap<String, (f64, u64, u64)>,
}

impl DiskReader {
    pub fn read(&mut self, fs: &Fs, now: f64) -> Vec<Disk> {
        let base = "/sys/block";
        let mut out = vec![];
        for n in fs.list(base) {
            if !["mmcblk", "nvme", "sd"].iter().any(|p| n.starts_with(p)) || n.contains("boot") || n.contains("rpmb") {
                continue;
            }
            let d = format!("{base}/{n}");
            let sectors: u64 = fs.num(&format!("{d}/size")).unwrap_or(0);
            if sectors == 0 {
                continue; // an empty card reader
            }
            // sectors read / written are fields 3 and 7, always in 512 byte units
            let st: Vec<u64> = fs.text(&format!("{d}/stat")).unwrap_or_default().split_whitespace().filter_map(|x| x.parse().ok()).collect();
            let (rd, wr) = (st.get(2).copied().unwrap_or(0), st.get(6).copied().unwrap_or(0));
            let prev = self.prev.insert(n.clone(), (now, rd, wr)).filter(|p| now > p.0);
            let rate = |c: u64, p: u64, t: f64| c.checked_sub(p).map(|x| (x as f64 * 512.0 / (now - t) / 1e4).round() / 100.0);
            // "0x02 0x01": type A and B area, in steps of 10 %
            let life = fs.text(&format!("{d}/device/life_time")).and_then(|t| t.split_whitespace().filter_map(|x| u32::from_str_radix(x.trim_start_matches("0x"), 16).ok()).max());
            out.push(Disk {
                model: fs.text(&format!("{d}/device/model")).or_else(|| fs.text(&format!("{d}/device/name"))).unwrap_or_default(),
                size_gb: (sectors as f64 * 512.0 / 1e8).round() / 10.0,
                mb_s_read: prev.and_then(|p| rate(rd, p.1, p.0)),
                mb_s_write: prev.and_then(|p| rate(wr, p.2, p.0)),
                life_used_pct: life.filter(|l| (1..=11).contains(l)).map(|l| l * 10),
                pre_eol: fs.text(&format!("{d}/device/pre_eol_info")).and_then(|t| u32::from_str_radix(t.trim_start_matches("0x"), 16).ok()).filter(|x| *x > 0),
                name: n,
            });
        }
        out
    }
}

pub fn ubi(fs: &Fs) -> Vec<Ubi> {
    let base = "/sys/class/ubi";
    fs.list(base)
        .into_iter()
        .filter(|n| n.starts_with("ubi") && !n.contains('_'))
        .filter_map(|n| {
            let g = |f: &str| fs.num::<u64>(&format!("{base}/{n}/{f}"));
            Some(Ubi {
                total_blocks: g("total_eraseblocks")?,
                free_blocks: g("avail_eraseblocks").unwrap_or(0),
                bad_blocks: g("bad_peb_count").unwrap_or(0),
                reserved_for_bad: g("reserved_for_bad").unwrap_or(0),
                max_erase_count: g("max_ec").unwrap_or(0),
                name: n,
            })
        })
        .collect()
}

/// (device, mount point, type, read-only) of the file systems that sit on storage, one per device.
pub fn parse_mounts(t: &str) -> Vec<(String, String, String, bool)> {
    let mut seen = std::collections::HashSet::new();
    t.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let (dev, at, ty, opts) = (*f.first()?, *f.get(1)?, *f.get(2)?, *f.get(3)?);
            let real = dev.starts_with("/dev/") || dev.starts_with("ubi") || ty == "overlay";
            if !real || ty == "squashfs" || (ty != "overlay" && !seen.insert(dev.to_string())) {
                return None;
            }
            Some((dev.to_string(), at.replace("\\040", " "), ty.to_string(), opts.split(',').any(|o| o == "ro")))
        })
        .collect()
}

pub fn mounts(fs: &Fs) -> Vec<Mount> {
    parse_mounts(&fs.text("/proc/self/mounts").unwrap_or_default())
        .into_iter()
        .filter_map(|(dev, at, ty, read_only)| {
            let c = std::ffi::CString::new(at.as_str()).ok()?;
            let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
            if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 || s.f_blocks == 0 {
                return None;
            }
            let (total, free, avail) = (s.f_blocks as f64, s.f_bfree as f64, s.f_bavail as f64);
            let used = total - free;
            Some(Mount { size_mb: (total * s.f_frsize as f64 / 1048576.0) as u64, used_pct: (used * 1000.0 / (used + avail).max(1.0)).round() / 10.0, at, dev, fs: ty, read_only })
        })
        .collect()
}

#[derive(Serialize, Clone, Default, Debug, PartialEq)]
pub struct Clock {
    pub rtc: Option<String>,
    /// RTC minus system clock
    pub rtc_offset_s: Option<f64>,
    pub watchdog: Option<String>,
    pub watchdog_timeout_s: Option<u32>,
}

pub fn clock(fs: &Fs, now: f64) -> Clock {
    let r = "/sys/class/rtc/rtc0";
    let w = "/sys/class/watchdog/watchdog0";
    Clock {
        rtc: fs.text(&format!("{r}/name")),
        rtc_offset_s: fs.num::<f64>(&format!("{r}/since_epoch")).map(|t| (t - now).round()),
        watchdog: fs.text(&format!("{w}/state")),
        watchdog_timeout_s: fs.num(&format!("{w}/timeout")),
    }
}

#[cfg(test)]
mod tests {
    use super::super::fs::fixture::Tree;
    use super::*;

    #[test]
    fn slots_follow_the_controller_address_not_the_domain() {
        let t = Tree::new("pcie");
        let add = |ctrl: &str, addr: &str, class: &str, cur: (&str, &str), max: (&str, &str)| {
            let d = format!("sys/devices/platform/soc/{ctrl}.pcie/{addr}");
            t.file(&format!("{d}/class"), class).file(&format!("{d}/vendor"), "0x144d\n").file(&format!("{d}/device"), "0xa80d\n");
            t.file(&format!("{d}/current_link_speed"), cur.0).file(&format!("{d}/current_link_width"), cur.1);
            t.file(&format!("{d}/max_link_speed"), max.0).file(&format!("{d}/max_link_width"), max.1);
            t.link(&format!("sys/bus/pci/devices/{addr}"), &format!("../../../devices/platform/soc/{ctrl}.pcie/{addr}"));
        };
        // pcie2 is linux,pci-domain 3
        add("11280000", "0003:00:00.0", "0x060400\n", ("5.0 GT/s PCIe\n", "1\n"), ("8.0 GT/s PCIe\n", "1\n"));
        add("11280000", "0003:01:00.0", "0x010802\n", ("5.0 GT/s PCIe\n", "1\n"), ("16.0 GT/s PCIe\n", "4\n"));
        t.file("sys/devices/platform/soc/11280000.pcie/0003:01:00.0/aer_dev_correctable", "RxErr 4\nTOTAL_ERR_COR 4\n");
        let s = slots(&t.fs(), &Mux { m2_a: Some("CN13".into()), ..Default::default() });
        assert_eq!(s[2].title, "M.2 CN13 key-M (SSD1)");
        assert_eq!((s[2].devices.len(), s[2].devices[0].class.as_str(), s[2].devices[0].id.as_str()), (1, "NVMe SSD", "144d:a80d"));
        // gen4 x4 drive on a gen3 x1 slot: the slot is the limit, and the link runs below even that
        assert_eq!((s[2].best_speed_gt, s[2].best_width, s[2].degraded, s[2].aer_correctable), (Some(8.0), Some(1), true, 4));
        assert_eq!((s[3].title.as_str(), s[3].enabled), ("M.2 CN14 key-M / CN18 key-B", false));
    }

    #[test]
    fn disks_rates_and_wear() {
        let t = Tree::new("disk");
        let d = "sys/block/mmcblk0";
        t.file(&format!("{d}/size"), "15269888\n").file(&format!("{d}/stat"), "1 0 1000 0 1 0 2000 0 0 0 0\n").file(&format!("{d}/device/name"), "8GTF4R\n");
        t.file(&format!("{d}/device/life_time"), "0x02 0x01\n").file(&format!("{d}/device/pre_eol_info"), "0x01\n");
        t.file("sys/block/mmcblk0boot0/size", "8192\n");
        let mut r = DiskReader::default();
        r.read(&t.fs(), 10.0);
        t.file(&format!("{d}/stat"), "1 0 1000 0 1 0 41062 0 0 0 0\n");
        let v = r.read(&t.fs(), 12.0);
        assert_eq!(v.len(), 1);
        assert_eq!((v[0].size_gb, v[0].mb_s_read, v[0].mb_s_write), (7.8, Some(0.0), Some(10.0)));
        assert_eq!((v[0].life_used_pct, v[0].pre_eol), (Some(20), Some(1)));
    }

    #[test]
    fn mount_list_keeps_storage_once() {
        let m = parse_mounts("proc /proc proc rw 0 0\n/dev/root /rom squashfs ro 0 0\nubi0:rootfs_data /overlay ubifs rw,noatime 0 0\noverlayfs:/overlay / overlay rw 0 0\n/dev/nvme0n1p1 /mnt/my\\040disk ext4 ro,relatime 0 0\n/dev/nvme0n1p1 /mnt/bind ext4 rw 0 0\n");
        assert_eq!(m.iter().map(|x| x.1.as_str()).collect::<Vec<_>>(), ["/overlay", "/", "/mnt/my disk"]);
        assert!(m[2].3 && !m[0].3);
    }
}
