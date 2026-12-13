//! Rooted access to sysfs / procfs / debugfs. Everything the board readers touch goes through
//! `Fs`, so the tests can point them at a directory of fixture files. Read-only by construction.
use std::path::{Path, PathBuf};
use std::str::FromStr;

pub struct Fs {
    root: PathBuf,
}

impl Fs {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// False for a fixture directory: programs of this host say nothing about it.
    pub fn is_live(&self) -> bool {
        self.root == std::path::Path::new("/")
    }

    pub fn path(&self, p: &str) -> PathBuf {
        self.root.join(p.trim_start_matches('/'))
    }

    pub fn exists(&self, p: &str) -> bool {
        self.path(p).exists()
    }

    /// File contents without surrounding white space and the NULs of device tree strings.
    pub fn text(&self, p: &str) -> Option<String> {
        let b = std::fs::read(self.path(p)).ok()?;
        Some(String::from_utf8_lossy(&b).trim_matches(|c: char| c == '\0' || c.is_whitespace()).to_string())
    }

    pub fn num<T: FromStr>(&self, p: &str) -> Option<T> {
        self.text(p)?.parse().ok()
    }

    /// A binary sysfs table of fixed-size records. Read in whole records: the kernel refuses other offsets.
    pub fn records(&self, p: &str, size: usize) -> Vec<u8> {
        use std::io::Read;
        let (mut out, mut buf) = (vec![], vec![0; 256 * size]);
        if let Ok(mut f) = std::fs::File::open(self.path(p)) {
            while let Ok(n @ 1..) = f.read(&mut buf) {
                out.extend_from_slice(&buf[..n]);
            }
        }
        out
    }

    /// Sorted names in a directory; `hwmon2` sorts before `hwmon10`.
    pub fn list(&self, p: &str) -> Vec<String> {
        let mut v: Vec<String> =
            std::fs::read_dir(self.path(p)).map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
        v.sort_by_key(|s| {
            let stem = s.trim_end_matches(|c: char| c.is_ascii_digit()).to_string();
            let n: u64 = s[stem.len()..].parse().unwrap_or(0);
            (stem, n)
        });
        v
    }

    pub fn link(&self, p: &str) -> Option<String> {
        std::fs::read_link(self.path(p)).ok().map(|l| l.to_string_lossy().into_owned())
    }

    pub fn link_name(&self, p: &str) -> Option<String> {
        self.link(p).and_then(|l| Path::new(&l).file_name().map(|n| n.to_string_lossy().into_owned()))
    }

    pub fn real(&self, p: &str) -> Option<String> {
        std::fs::canonicalize(self.path(p)).ok().map(|l| l.to_string_lossy().into_owned())
    }

    /// Device tree path of a sysfs device (`/soc/ethernet@15100000/mac@1`).
    pub fn of_node(&self, dev: &str) -> Option<String> {
        let l = self.link(&format!("{dev}/of_node"))?;
        l.split_once("devicetree/base").map(|x| x.1.to_string())
    }
}

#[cfg(test)]
pub mod fixture {
    //! A throw-away directory tree that stands in for `/`.
    use super::Fs;
    use std::path::PathBuf;

    pub struct Tree {
        pub dir: PathBuf,
    }

    impl Tree {
        pub fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("r4pro-cockpit-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self { dir }
        }
        pub fn file(&self, p: &str, text: &str) -> &Self {
            let f = self.dir.join(p.trim_start_matches('/'));
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, text).unwrap();
            self
        }
        pub fn link(&self, p: &str, to: &str) -> &Self {
            let f = self.dir.join(p.trim_start_matches('/'));
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(to, f).unwrap();
            self
        }
        pub fn fs(&self) -> Fs {
            Fs::new(&self.dir)
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}
