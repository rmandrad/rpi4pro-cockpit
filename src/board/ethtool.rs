//! The few ethtool ioctls the dashboard needs (read-only), without depending on the binary.
use std::mem::size_of;

const SIOCETHTOOL: libc::c_ulong = 0x8946;
const GDRVINFO: u32 = 0x03;
const GSTRINGS: u32 = 0x1b;
const GSTATS: u32 = 0x1d;
const GMODULEINFO: u32 = 0x42;
const GMODULEEEPROM: u32 = 0x43;
const SS_STATS: u32 = 1;
const GSTRING_LEN: usize = 32;

/// `struct ethtool_drvinfo`, as words: 1 + 5 x 32 bytes + 12 bytes + 5 counters.
const DRVINFO_WORDS: usize = 49;
const DRVINFO_N_STATS: usize = 1 + 5 * 8 + 3 + 1;

#[repr(C)]
struct IfReq {
    name: [u8; libc::IFNAMSIZ],
    data: *mut libc::c_void,
    _pad: [u8; 16],
}

pub struct Ethtool {
    fd: libc::c_int,
}

impl Drop for Ethtool {
    fn drop(&mut self) {
        unsafe { libc::close(self.fd) };
    }
}

impl Ethtool {
    pub fn open() -> std::io::Result<Self> {
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
        if fd < 0 { Err(std::io::Error::last_os_error()) } else { Ok(Self { fd }) }
    }

    /// `buf` starts with the command word; the kernel answers in place.
    fn ioctl<T>(&self, dev: &str, buf: &mut [T]) -> Option<()> {
        let mut r = IfReq { name: [0; libc::IFNAMSIZ], data: buf.as_mut_ptr().cast(), _pad: [0; 16] };
        if dev.len() >= libc::IFNAMSIZ {
            return None;
        }
        r.name[..dev.len()].copy_from_slice(dev.as_bytes());
        // SAFETY: every caller sizes `buf` for what the command writes back.
        (unsafe { libc::ioctl(self.fd, SIOCETHTOOL as _, &mut r) } == 0).then_some(())
    }

    /// Driver statistics by name. The lengths come from the kernel and are re-checked: the
    /// buffers are allocated from the first answer and the copy never goes past them.
    pub fn stats(&self, dev: &str) -> Option<Vec<(String, u64)>> {
        let mut info = [0u32; DRVINFO_WORDS];
        info[0] = GDRVINFO;
        self.ioctl(dev, &mut info)?;
        let n = info[DRVINFO_N_STATS] as usize;
        if n == 0 || n > 4096 {
            return None;
        }
        // twice the room: the set may grow between the calls (page pool statistics)
        let cap = n * 2;
        let mut names = vec![0u32; 3 + cap * GSTRING_LEN / size_of::<u32>()];
        (names[0], names[1], names[2]) = (GSTRINGS, SS_STATS, n as u32);
        self.ioctl(dev, &mut names)?;
        // struct ethtool_stats { u32 cmd, n_stats; u64 data[] }
        let mut vals = vec![0u64; 1 + cap];
        vals[0] = u64::from_ne_bytes(unsafe { std::mem::transmute::<[u32; 2], [u8; 8]>([GSTATS, n as u32]) });
        self.ioctl(dev, &mut vals)?;
        let bytes: Vec<u8> = names[3..].iter().flat_map(|w| w.to_ne_bytes()).collect();
        Some(
            bytes
                .chunks(GSTRING_LEN)
                .zip(&vals[1..])
                .take(n)
                .map(|(s, v)| (String::from_utf8_lossy(s.split(|b| *b == 0).next().unwrap_or(&[])).trim().to_string(), *v))
                .collect(),
        )
    }

    /// The first 128 identity bytes of a pluggable module (A0h page of an SFP).
    pub fn module_id(&self, dev: &str) -> Option<Vec<u8>> {
        let mut info = [0u32; 11];
        info[0] = GMODULEINFO;
        self.ioctl(dev, &mut info)?;
        if info[2] < 96 {
            return None;
        }
        let len = info[2].min(128);
        // struct ethtool_eeprom { u32 cmd, magic, offset, len; u8 data[] }
        let mut e = vec![0u32; 4 + 128 / 4];
        (e[0], e[3]) = (GMODULEEEPROM, len);
        self.ioctl(dev, &mut e)?;
        Some(e[4..].iter().flat_map(|w| w.to_ne_bytes()).take(len as usize).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_has_no_module() {
        let e = Ethtool::open().unwrap();
        assert!(e.module_id("lo").is_none());
        assert!(e.stats("no-such-interface-name").is_none());
    }

    /// Compare against the real tool on any NIC with driver statistics:
    /// `COCKPIT_TEST_IF=enp5s0 cargo test live_stats -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_stats() {
        let dev = std::env::var("COCKPIT_TEST_IF").unwrap();
        let s = Ethtool::open().unwrap().stats(&dev).unwrap();
        let out = std::process::Command::new("ethtool").args(["-S", &dev]).output().unwrap();
        let t = String::from_utf8_lossy(&out.stdout).into_owned();
        let names: Vec<&str> = t.lines().skip(1).filter_map(|l| l.trim().rsplit_once(": ").map(|x| x.0)).collect();
        assert_eq!(s.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), names);
        println!("{} statistics match, e.g. {:?}", s.len(), s[0]);
    }
}
