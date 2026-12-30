//! What is mounted where: the disks and shares that this machine, or this container, was given.

use crate::{app::App, app::lock, machine};
use std::{
    fs,
    path::{Path, PathBuf},
};

const FOR_FILES: [&str; 21] = [
    "ext2",
    "ext3",
    "ext4",
    "xfs",
    "btrfs",
    "zfs",
    "f2fs",
    "bcachefs",
    "ntfs3",
    "exfat",
    "nfs",
    "nfs4",
    "cifs",
    "smb3",
    "fuse.shfs",
    "fuseblk",
    "fuse.mergerfs",
    "9p",
    "virtiofs",
    "jfs",
    "reiserfs",
];

#[derive(Clone, Debug, PartialEq)]
struct Mount {
    /// The device number, as text.
    disk: String,
    /// The directory of that disk which is mounted, such as /photos.
    root: PathBuf,
    at: PathBuf,
    kind: String,
}

fn parse(text: &str) -> Vec<Mount> {
    let path = |s: &str| {
        PathBuf::from(
            s.replace("\\040", " ").replace("\\011", "\t").replace("\\012", "\n").replace("\\134", "\\"),
        )
    };
    let line = |l: &str| {
        let (left, right) = l.split_once(" - ")?;
        let f: Vec<&str> = left.split(' ').collect();
        Some(Mount {
            disk: f.get(2)?.to_string(),
            root: path(f.get(3)?),
            at: path(f.get(4)?),
            kind: right.split(' ').next()?.into(),
        })
    };
    text.lines().filter_map(line).collect()
}

fn all() -> Vec<Mount> {
    parse(&fs::read_to_string("/proc/self/mountinfo").unwrap_or_default())
}

/// Disks and shares that were mounted for keeping files.
pub fn for_files() -> Vec<PathBuf> {
    let system =
        ["/", "/boot", "/etc", "/proc", "/sys", "/dev", "/run", "/tmp", "/var/lib", "/usr", "/snap", "/nix"];
    // In a container, files such as /etc/hosts are mounted too. Systems mount what is plugged in below /run/media.
    let fits = |m: &Path| {
        m.starts_with("/run/media")
            || !system.iter().any(|s| m == Path::new(s) || (*s != "/" && m.starts_with(s)))
    };
    let kind = |k: &str| FOR_FILES.contains(&k);
    all().into_iter().filter(|m| kind(&m.kind)).map(|m| m.at).filter(|m| m.is_dir() && fits(m)).collect()
}

/// Directories that somebody gave the container outside the library, such as /media. Mounting one can only be
/// done on the server itself, so it says as much as putting it in the library does.
pub fn given(app: &App) -> Vec<PathBuf> {
    if !machine::in_container() {
        return Vec::new();
    }
    let extra = lock(&app.backup.extra).clone();
    let backup = |m: &Path| {
        m.starts_with("/backup")
            || extra.as_ref().is_some_and(|e| e.starts_with(m) || m.starts_with(e))
            || ["trove-backup", "trove-backup-encrypted"].iter().any(|d| m.join(d).exists())
    };
    for_files()
        .into_iter()
        .filter(|m| !m.starts_with(&app.data) && !app.data.starts_with(m) && !backup(m))
        .collect()
}

/// The disk that `path` is on, and where it is there. The same directory can be mounted at several places.
fn origin(mounts: &[Mount], path: &Path) -> Option<(String, PathBuf)> {
    // Of two at the same place, the later one hides the other.
    let m = mounts.iter().filter(|m| path.starts_with(&m.at)).max_by_key(|m| m.at.components().count())?;
    let rest = path.strip_prefix(&m.at).ok()?;
    Some((m.disk.clone(), if rest.as_os_str().is_empty() { m.root.clone() } else { m.root.join(rest) }))
}

fn contains(mounts: &[Mount], outer: &Path, inner: &Path) -> bool {
    match (origin(mounts, outer), origin(mounts, inner)) {
        (Some(a), Some(b)) => a.0 == b.0 && b.1.starts_with(a.1),
        _ => false,
    }
}

/// Whether `inner` is `outer` or in it, even if they were mounted separately.
pub fn holds(outer: &Path, inner: &Path) -> bool {
    contains(&all(), outer, inner)
}

fn share_name(mounts: &[Mount], dir: &Path) -> Option<String> {
    let number = dir.file_name()?.to_str()?.strip_prefix("Share ")?;
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) || !mounts.iter().any(|m| m.at == dir)
    {
        return None;
    }
    Some(origin(mounts, dir)?.1.file_name()?.to_str()?.to_string())
}

/// What to call a directory. The Unraid template has places called "Share 1" and so on, which say nothing about
/// what was put there, so those get the name of the share.
pub fn name(dir: &Path) -> Option<String> {
    share_name(&all(), dir).or_else(|| Some(dir.file_name()?.to_str()?.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const UNRAID: &str = r"
700 600 0:98 / / rw,relatime - overlay overlay rw
701 700 0:44 /appdata/trove /data rw,relatime - fuse.shfs shfs rw
702 701 0:44 /trove /data/files rw,relatime - fuse.shfs shfs rw
703 702 0:44 /personal\040cloud /data/files/Share\0401 rw,relatime - fuse.shfs shfs rw
704 702 0:44 /media/films /data/files/Films rw,relatime master:1 - fuse.shfs shfs rw
705 700 0:44 /media /elsewhere rw,relatime - fuse.shfs shfs rw
706 700 0:44 / /everything rw,relatime - fuse.shfs shfs rw
707 702 0:51 / /data/files/Share\0402 rw,relatime - zfs pool/photos rw
";

    #[test]
    fn shares_are_named_after_themselves() {
        let m = parse(UNRAID);
        let name = |p: &str| share_name(&m, p.as_ref());
        assert_eq!(name("/data/files/Share 1").as_deref(), Some("personal cloud"));
        // Its own name was chosen by somebody, a disk of its own has none, and the last is not mounted.
        for p in ["/data/files/Films", "/data/files/Share 2", "/data/files/Share 3"] {
            assert_eq!(name(p), None, "{p}");
        }
    }

    #[test]
    fn the_same_place_mounted_twice() {
        let m = parse(UNRAID);
        let holds = |a: &str, b: &str| contains(&m, a.as_ref(), b.as_ref());
        assert!(holds("/elsewhere", "/data/files/Films"));
        assert!(!holds("/data/files/Films", "/elsewhere"));
        assert!(holds("/everything", "/data"), "Trove's own data is in there");
        assert!(holds("/everything/media", "/elsewhere"));
        assert!(!holds("/data/files", "/data/files/Share 1"), "only mounted there");
        assert!(!holds("/everything", "/data/files/Share 2"), "another disk");
    }
}
