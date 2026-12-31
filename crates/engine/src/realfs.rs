//! The disk, on Unix. Every path is opened one directory at a time from the folder's own handle, and
//! links are never followed, so nothing planted in a folder can lead out of it.

use crate::fs::{Cloud, FileKind, Fs, Listed, Meta, Stat, split};
use rustix::{
    fd::OwnedFd,
    fs::{self as rfs, AtFlags, Mode, OFlags, RenameFlags, Timespec, Timestamps},
    io::Errno,
};
use std::{
    fs::File,
    io,
    os::fd::AsFd,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};
use trove_core::hash::Content;

pub struct RealFs {
    root: PathBuf,
    dir: OwnedFd,
    readers: AtomicUsize,
}

const DIR: OFlags = OFlags::RDONLY.union(OFlags::DIRECTORY).union(OFlags::NOFOLLOW).union(OFlags::CLOEXEC);

/// What tells one directory from another, even if it is mounted in the same place: disk and file.
pub fn identity(dir: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(dir)?;
    Ok((m.dev(), m.ino()))
}

/// The name already hides it.
pub fn hide(_: &Path) {}

impl RealFs {
    pub fn open(root: &Path) -> io::Result<RealFs> {
        let dir = rfs::open(root, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())?;
        Ok(RealFs { root: root.into(), dir, readers: AtomicUsize::new(1) })
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn set_readers(&self, n: usize) {
        self.readers.store(n.max(1), Ordering::Relaxed);
    }

    /// The directory that is open, as [`identity`] tells it.
    pub fn place(&self) -> io::Result<(u64, u64)> {
        let s = rfs::fstat(&self.dir)?;
        #[allow(clippy::useless_conversion, reason = "the types differ between systems")]
        Ok((s.st_dev.into(), s.st_ino.into()))
    }
    // Folders for everybody on a computer are only there on Windows so far (docs/client.md §3).
    pub fn share(&mut self, _: bool) -> io::Result<()> {
        Ok(())
    }
    pub fn open_up_all(&self, _: &std::sync::atomic::AtomicBool) -> io::Result<()> {
        Ok(())
    }

    // On-demand files are only there on Windows so far (docs/client.md §7).
    pub fn set_on_demand(&self, _: bool) {}
    pub fn fill(&self, _: &str) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    pub fn freeable(&self) -> Vec<(i64, u64, String)> {
        vec![]
    }

    fn open_dir(&self, path: &str) -> io::Result<OwnedFd> {
        if path.split('/').any(|p| p == "..") {
            // Never out of the folder, whatever a database or a server says.
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut at = rfs::openat(&self.dir, ".", DIR, Mode::empty())?;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            at = rfs::openat(&at, part, DIR, Mode::empty()).map_err(|e| match e {
                // A link or a file where a directory should be: the path does not exist.
                Errno::LOOP | Errno::NOTDIR => Errno::NOENT,
                e => e,
            })?;
        }
        Ok(at)
    }
    fn parent<'p>(&self, path: &'p str) -> io::Result<(OwnedFd, &'p str)> {
        let (dir, name) = split(path);
        if name == ".." {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok((self.open_dir(dir)?, name))
    }
    pub fn open_file(&self, path: &str) -> io::Result<File> {
        let (d, n) = self.parent(path)?;
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        Ok(rfs::openat(d, n, flags, Mode::empty())?.into())
    }
    /// The same, for reading that nobody asked for. On Windows, the file does not count as used.
    pub fn open_unnoticed(&self, path: &str) -> io::Result<File> {
        self.open_file(path)
    }
    /// Opens for writing at any place, creating the file if needed.
    pub fn open_write(&self, path: &str) -> io::Result<File> {
        let (d, n) = self.parent(path)?;
        let flags = OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        Ok(rfs::openat(d, n, flags, Mode::from_raw_mode(0o600))?.into())
    }
    pub fn free_bytes(&self) -> io::Result<(u64, u64)> {
        let s = rfs::fstatvfs(&self.dir)?;
        Ok((s.f_bavail * s.f_frsize, s.f_blocks * s.f_frsize))
    }
}

#[cfg(target_os = "linux")]
fn meta_at(dir: impl AsFd, name: &str) -> rustix::io::Result<Meta> {
    use rustix::fs::{FileType, StatxFlags};
    let want = StatxFlags::BASIC_STATS | StatxFlags::BTIME;
    let s = match rfs::statx(&dir, name, AtFlags::SYMLINK_NOFOLLOW, want) {
        Ok(s) => s,
        Err(Errno::NOSYS) => return meta_plain(dir, name),
        Err(e) => return Err(e),
    };
    let ns = |t: rfs::StatxTimestamp| t.tv_sec.saturating_mul(1_000_000_000).saturating_add(t.tv_nsec as i64);
    let mut file_id = s.stx_ino.to_le_bytes().to_vec();
    if s.stx_mask & StatxFlags::BTIME.bits() != 0 && s.stx_btime.tv_sec != 0 {
        file_id.extend(ns(s.stx_btime).to_le_bytes());
    }
    let kind = kind(FileType::from_raw_mode(s.stx_mode as _));
    let stat = Stat { size: s.stx_size, mtime_ns: ns(s.stx_mtime), change_ns: ns(s.stx_ctime), file_id };
    Ok(Meta { kind, stat, cloud: Cloud::default() })
}
#[cfg(not(target_os = "linux"))]
fn meta_at(dir: impl AsFd, name: &str) -> rustix::io::Result<Meta> {
    meta_plain(dir, name)
}

fn kind(t: rfs::FileType) -> FileKind {
    match t {
        rfs::FileType::RegularFile => FileKind::File,
        rfs::FileType::Directory => FileKind::Dir,
        _ => FileKind::Other,
    }
}

#[allow(clippy::unnecessary_cast)] // Field types differ between platforms.
fn meta_plain(dir: impl AsFd, name: &str) -> rustix::io::Result<Meta> {
    let s = rfs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
    let ns = |sec: i64, nsec: i64| sec.saturating_mul(1_000_000_000).saturating_add(nsec);
    #[allow(unused_mut)]
    let mut file_id = (s.st_ino as u64).to_le_bytes().to_vec();
    #[cfg(target_vendor = "apple")]
    file_id.extend(ns(s.st_birthtime as i64, s.st_birthtime_nsec as i64).to_le_bytes());
    let stat = Stat {
        size: s.st_size as u64,
        mtime_ns: ns(s.st_mtime as i64, s.st_mtime_nsec as i64),
        change_ns: ns(s.st_ctime as i64, s.st_ctime_nsec as i64),
        file_id,
    };
    Ok(Meta { kind: kind(rfs::FileType::from_raw_mode(s.st_mode as _)), stat, cloud: Cloud::default() })
}

fn raw_names(d: &OwnedFd) -> io::Result<Vec<Result<String, String>>> {
    let mut out = Vec::new();
    for e in rfs::Dir::read_from(d)? {
        let e = e?;
        let n = e.file_name().to_bytes();
        if n != b"." && n != b".." {
            out.push(match std::str::from_utf8(n) {
                Ok(s) => Ok(s.into()),
                Err(_) => Err(String::from_utf8_lossy(n).into()),
            });
        }
    }
    Ok(out)
}

impl Fs for RealFs {
    fn stat(&self, path: &str) -> io::Result<Option<Meta>> {
        let found = self.parent(path).and_then(|(d, n)| Ok(meta_at(d, if n.is_empty() { "." } else { n })?));
        match found {
            Ok(m) => Ok(Some(m)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
    fn list(&self, dir: &str) -> io::Result<Vec<Listed>> {
        let d = self.open_dir(dir)?;
        let names = raw_names(&d)?;
        let meta = |n: &Result<String, String>| match n {
            Ok(n) => meta_at(&d, n).map_err(io::Error::from),
            Err(_) => Err(io::ErrorKind::InvalidFilename.into()),
        };
        Ok(names.into_iter().map(|name| Listed { meta: meta(&name), name }).collect())
    }
    fn names(&self, dir: &str) -> io::Result<Vec<String>> {
        Ok(raw_names(&self.open_dir(dir)?)?.into_iter().flatten().collect())
    }
    fn read(&self, path: &str) -> io::Result<Content> {
        let f = self.open_file(path)?;
        #[cfg(target_os = "linux")]
        let _ = rfs::fadvise(&f, 0, None, rfs::Advice::Sequential);
        let c = Content::read(&f)?;
        // Verification reads whole libraries. Do not push everything else out of memory for that.
        #[cfg(target_os = "linux")]
        if c.size > 64 << 20 {
            let _ = rfs::fadvise(&f, 0, None, rfs::Advice::DontNeed);
        }
        Ok(c)
    }
    fn mkdir(&self, path: &str) -> io::Result<()> {
        let (d, n) = self.parent(path)?;
        rfs::mkdirat(&d, n, Mode::from_raw_mode(0o755))?;
        // New directories take the owner and mode of the one they are in, where that is allowed.
        let p = rfs::fstat(&d)?;
        let new = rfs::openat(&d, n, DIR, Mode::empty())?;
        let _ = rfs::fchown(&new, None, Some(rfs::Gid::from_raw(p.st_gid)));
        let _ = rfs::fchmod(&new, Mode::from_raw_mode(p.st_mode as _));
        Ok(())
    }
    fn rmdir(&self, path: &str) -> io::Result<()> {
        let (d, n) = self.parent(path)?;
        Ok(rfs::unlinkat(d, n, AtFlags::REMOVEDIR)?)
    }
    fn remove(&self, path: &str) -> io::Result<()> {
        let (d, n) = self.parent(path)?;
        Ok(rfs::unlinkat(d, n, AtFlags::empty())?)
    }
    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let ((fd, f), (td, t)) = (self.parent(from)?, self.parent(to)?);
        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
        match rfs::renameat_with(&fd, f, &td, t, RenameFlags::NOREPLACE) {
            Err(Errno::INVAL | Errno::NOSYS | Errno::NOTSUP) => {}
            r => return Ok(r?),
        }
        // Some file systems cannot promise it. Checking first leaves a window of microseconds.
        if meta_at(&td, t).is_ok() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        Ok(rfs::renameat(fd, f, td, t)?)
    }
    fn copy(&self, from: &str, to: &str) -> io::Result<()> {
        let src = self.open_file(from)?;
        let _ = self.remove(to);
        let dst = self.open_write(to)?;
        #[cfg(target_os = "linux")]
        let cloned = rfs::ioctl_ficlone(&dst, &src).is_ok();
        #[cfg(not(target_os = "linux"))]
        let cloned = false;
        if !cloned {
            io::copy(&mut &src, &mut &dst)?;
        }
        dst.sync_all()
    }
    fn prepare(&self, path: &str, mtime_ms: i64, dir: &str, like: Option<&str>) -> io::Result<()> {
        let f = self.open_write(path)?;
        let (gid, mode) = match like
            .map(|l| self.parent(l).and_then(|(d, n)| Ok(rfs::statat(d, n, AtFlags::SYMLINK_NOFOLLOW)?)))
        {
            Some(Ok(s)) => (s.st_gid, s.st_mode & 0o7777),
            _ => {
                let s = rfs::fstat(self.open_dir(dir)?)?;
                (s.st_gid, s.st_mode & 0o666)
            }
        };
        let _ = rfs::fchown(&f, None, Some(rfs::Gid::from_raw(gid)));
        let _ = rfs::fchmod(&f, Mode::from_raw_mode(mode as _));
        let t = Timespec {
            tv_sec: mtime_ms.div_euclid(1000) as _,
            tv_nsec: (mtime_ms.rem_euclid(1000) * 1_000_000) as _,
        };
        Ok(rfs::futimens(&f, &Timestamps { last_access: t, last_modification: t })?)
    }
    fn sync_dir(&self, dir: &str) -> io::Result<()> {
        match rfs::fsync(self.open_dir(dir)?) {
            // Not every file system can flush a directory.
            Err(Errno::INVAL | Errno::NOTSUP) => Ok(()),
            r => Ok(r?),
        }
    }
    fn readers(&self) -> usize {
        self.readers.load(Ordering::Relaxed)
    }
}
