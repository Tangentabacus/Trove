//! What this machine is, and how much of it to use (docs/platforms.md §1). There are no settings for this.

use std::{
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug)]
pub struct Machine {
    pub cores: usize,
    /// Memory this process may use: the machine's, or the container's limit.
    pub memory: u64,
    pub aes: bool,
}

fn number(path: &str) -> Option<u64> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

impl Machine {
    pub fn look() -> Machine {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        let total = fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|s| {
                s.lines().find(|l| l.starts_with("MemTotal:"))?.split_whitespace().nth(1)?.parse::<u64>().ok()
            })
            .map_or(1 << 30, |k| k * 1024);
        let limit = number("/sys/fs/cgroup/memory.max")
            .or_else(|| number("/sys/fs/cgroup/memory/memory.limit_in_bytes"))
            .unwrap_or(u64::MAX);
        Machine { cores, memory: total.min(limit), aes: has_aes() }
    }

    /// Bytes of file data held in memory for uploads at any one time.
    pub fn transfer_bytes(&self) -> usize {
        (self.memory / 8).clamp(40 << 20, 2 << 30).min(usize::MAX as u64 / 16) as usize
    }
    /// Blocks read ahead of each download.
    pub fn read_ahead(&self) -> usize {
        if self.memory < 2 << 30 { 1 } else { 4 }
    }
    /// SQLite's page cache per connection, in KiB.
    pub fn db_cache(&self) -> i64 {
        (self.memory / 256 / 1024).clamp(2048, 65_536) as i64
    }
    pub fn db_readers(&self) -> usize {
        self.cores.clamp(2, 16)
    }
    /// Threads for work that waits for the disk.
    pub fn blocking_threads(&self) -> usize {
        if self.memory < 1 << 30 { 24 } else { (self.cores * 8).clamp(48, 512) }
    }
    /// Workers for hashing, leaving one core for everything else.
    pub fn hashers(&self) -> usize {
        self.cores.saturating_sub(1).max(1)
    }
    /// How many files to read at once from the disk that holds `path`.
    pub fn readers(&self, path: &Path) -> usize {
        match rotational(path) {
            Some(true) => 1,
            Some(false) => self.hashers(),
            None => 2.min(self.hashers()),
        }
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
fn has_aes() -> bool {
    std::arch::is_x86_feature_detected!("aes") && std::arch::is_x86_feature_detected!("pclmulqdq")
}
#[cfg(target_arch = "aarch64")]
fn has_aes() -> bool {
    std::arch::is_aarch64_feature_detected!("aes")
}
#[cfg(not(any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64")))]
fn has_aes() -> bool {
    false
}

/// Whether the disk under `path` spins. `None` when it cannot be told, as on network and FUSE file systems.
pub fn rotational(path: &Path) -> Option<bool> {
    use std::os::unix::fs::MetadataExt;
    let dev = fs::metadata(path).ok()?.dev();
    let (major, minor) = (rustix::fs::major(dev), rustix::fs::minor(dev));
    let sys = fs::canonicalize(format!("/sys/dev/block/{major}:{minor}")).ok()?;
    // A partition has no queue of its own; its disk is one level up.
    [Some(sys.as_path()), sys.parent()]
        .into_iter()
        .flatten()
        .find_map(|p| number(p.join("queue/rotational").to_str()?))
        .map(|n| n == 1)
}

/// One line of `/proc/self/mountinfo`.
#[derive(Clone, Debug, PartialEq)]
pub struct Mount {
    /// The number of the file system, as text.
    pub disk: String,
    pub at: PathBuf,
    /// Which directory of the file system is mounted there.
    pub root: PathBuf,
    pub kind: String,
}

pub fn mounts() -> Vec<Mount> {
    read_mounts(&fs::read_to_string("/proc/self/mountinfo").unwrap_or_default())
}

pub fn read_mounts(text: &str) -> Vec<Mount> {
    let path = |s: &str| PathBuf::from(s.replace("\\040", " ").replace("\\134", "\\"));
    text.lines()
        .filter_map(|line| {
            let (left, right) = line.split_once(" - ")?;
            let mut left = left.split(' ').skip(2);
            let disk = left.next()?.into();
            let (root, at) = (path(left.next()?), path(left.next()?));
            Some(Mount { disk, at, root, kind: right.split(' ').next()?.into() })
        })
        .collect()
}

/// The mount that a path is on. Of several at one place, the last covers the others.
pub fn mount_of<'a>(mounts: &'a [Mount], path: &Path) -> Option<&'a Mount> {
    mounts.iter().filter(|m| path.starts_with(&m.at)).max_by_key(|m| m.at.components().count())
}

/// The Unraid user share that a path is in. All shares are one file system, but each has its own size and
/// free space: those of the disks and pools that it is on.
pub fn share(mounts: &[Mount], path: &Path) -> Option<String> {
    let m = mount_of(mounts, path).filter(|m| m.kind == "fuse.shfs")?;
    let inside = m.root.join(path.strip_prefix(&m.at).ok()?);
    let first = inside.components().find(|c| matches!(c, std::path::Component::Normal(_)))?;
    Some(first.as_os_str().to_string_lossy().into())
}

/// Bytes on all data disks of an Unraid array, without parity. A container can see this too.
pub fn array_bytes() -> Option<u64> {
    read_array(&fs::read_to_string("/proc/mdstat").ok()?)
}

fn read_array(text: &str) -> Option<u64> {
    let all: std::collections::HashMap<&str, &str> = text.lines().filter_map(|l| l.split_once('=')).collect();
    // Only data disks have a name. Parity and empty slots do not.
    let kib: u64 = all
        .iter()
        .filter(|(_, name)| !name.trim().is_empty())
        .filter_map(|(k, _)| all.get(format!("diskSize.{}", k.strip_prefix("diskName.")?).as_str()))
        .filter_map(|n| n.trim().parse::<u64>().ok())
        .sum();
    (kib > 0).then_some(kib * 1024)
}

/// Where the program is running, for wording advice.
pub fn host() -> &'static str {
    let version = fs::read_to_string("/proc/version").unwrap_or_default().to_lowercase();
    if std::env::var("HOST_OS").is_ok_and(|v| v == "Unraid") || version.contains("unraid") {
        "unraid"
    } else if version.contains("synology") {
        "synology"
    } else if in_container() {
        "docker"
    } else {
        "native"
    }
}

pub fn in_container() -> bool {
    Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists()
}

/// File systems on which SQLite's locking or memory mapping cannot be relied on.
pub fn risky_for_database(path: &Path) -> Option<&'static str> {
    let magic = rustix::fs::statfs(path).ok()?.f_type as u64 & 0xffff_ffff;
    match magic {
        0x6969 => Some("NFS"),
        0xff53_4d42 | 0xfe53_4d42 | 0x517b => Some("SMB"),
        0x6573_5546 => Some("FUSE"),
        0x0102_1997 => Some("9P"),
        _ => None,
    }
}

pub fn hostname() -> String {
    rustix::system::uname().nodename().to_string_lossy().to_string()
}

/// This machine's address on the local network, or its name.
pub fn address() -> String {
    // Nothing is sent: connecting a datagram socket only picks the address to send from.
    let ip = std::net::UdpSocket::bind("0.0.0.0:0").and_then(|s| {
        s.connect("192.0.2.1:9")?;
        s.local_addr()
    });
    match ip {
        Ok(a) if !a.ip().is_loopback() && !a.ip().is_unspecified() => a.ip().to_string(),
        _ => hostname(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shares_of_one_file_system_are_told_apart() {
        let m = read_mounts(
            "1 0 0:50 / / rw - overlay overlay rw\n\
             2 1 0:40 /appdata/trove /data rw shared:1 - fuse.shfs shfs rw\n\
             3 2 0:40 /trove /data/files rw - fuse.shfs shfs rw\n\
             4 3 0:40 /my\\040media/films /data/files/Media rw - fuse.shfs shfs rw\n\
             5 1 8:1 /backup /backup rw - xfs /dev/sda1 rw\n",
        );
        let of = |p: &str| share(&m, Path::new(p));
        assert_eq!(of("/data").as_deref(), Some("appdata"));
        assert_eq!(of("/data/files/Family").as_deref(), Some("trove"));
        assert_eq!(of("/data/files/Media").as_deref(), Some("my media"));
        assert_eq!(of("/backup"), None);
        assert_eq!(of("/other"), None);
        // Outside a container, all shares are below one mount.
        let m = read_mounts("9 1 0:40 / /mnt/user rw - fuse.shfs shfs rw");
        assert_eq!(share(&m, Path::new("/mnt/user/media/a")).as_deref(), Some("media"));
        assert_eq!(share(&m, Path::new("/mnt/user")), None);
    }

    #[test]
    fn the_array_is_counted_without_parity() {
        let text = "mdState=STARTED\ndiskName.0=\ndiskSize.0=15625879500\ndiskName.1=md1p1\n\
                    diskSize.1=2930266532\ndiskName.2=md2p1\ndiskSize.2=7814026532\ndiskName.29=\ndiskSize.29=0\n";
        assert_eq!(read_array(text), Some((2930266532 + 7814026532) * 1024));
        assert_eq!(read_array("Personalities : [raid1]\nmd0 : active raid1 sda1[0]\n"), None);
    }
}
