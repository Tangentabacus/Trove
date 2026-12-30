//! Where a backup is kept: a directory on another disk or a network share, or a bucket of cloud storage.
//! Paths are inside the backup, with `/` between their parts.

use super::s3::S3;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
use trove_core::{
    hash::{BLOCK_SIZE, Hash, block_hash, content_hash},
    name,
};

/// The directory that holds a backup, so that it can share a disk with other things.
pub const TOP: &str = "trove-backup";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Target {
    Directory {
        path: PathBuf,
    },
    S3 {
        endpoint: String,
        region: String,
        bucket: String,
        #[serde(default)]
        prefix: String,
        access_key: String,
    },
}

impl Target {
    /// For people, without anything secret.
    pub fn words(&self) -> String {
        match self {
            Target::Directory { path } => path.display().to_string(),
            Target::S3 { endpoint, bucket, .. } => {
                let host = endpoint.split("://").last().unwrap_or(endpoint);
                format!("the bucket {bucket} at {}", host.trim_end_matches('/'))
            }
        }
    }
    pub fn is_cloud(&self) -> bool {
        matches!(self, Target::S3 { .. })
    }
}

pub enum Place {
    Dir(PathBuf),
    S3(S3),
}

pub fn failed(text: impl Into<String>) -> io::Error {
    io::Error::other(text.into())
}

impl Place {
    pub fn open(target: &Target, secret: &str) -> io::Result<Place> {
        Ok(match target {
            // Looked at first, so that a disk that is not mounted is not taken for an empty one.
            Target::Directory { path } if !path.is_dir() => {
                return Err(failed(format!("{} is not there", path.display())));
            }
            Target::Directory { path } => Place::Dir(path.join(TOP)),
            Target::S3 { endpoint, region, bucket, prefix, access_key } => {
                Place::S3(S3::new(endpoint, region, bucket, prefix, access_key, secret)?)
            }
        })
    }

    /// Stores what `from` gives, all of it or nothing. An error of `from` is passed on.
    pub fn put(&self, at: &str, size: u64, mtime_ms: i64, from: &mut dyn Read) -> io::Result<()> {
        match self {
            Place::S3(s) => s.put(at, size, from),
            Place::Dir(root) => {
                static N: AtomicU64 = AtomicU64::new(0);
                let new = root.join("Incoming").join(N.fetch_add(1, Ordering::Relaxed).to_string());
                let done = (|| {
                    make_parent(&new)?;
                    let mut f = File::create(&new)?;
                    let mut buf = vec![0; (size as usize).clamp(1, 1 << 20)];
                    loop {
                        match from.read(&mut buf)? {
                            0 => break,
                            n => io::Write::write_all(&mut f, &buf[..n])?,
                        }
                    }
                    // Some network shares do not take times.
                    let time = std::time::UNIX_EPOCH
                        .checked_add(std::time::Duration::from_millis(mtime_ms.max(0) as u64));
                    let _ = time.map(|t| f.set_modified(t));
                    f.sync_all()?;
                    drop(f);
                    let to = root.join(at);
                    make_parent(&to)?;
                    fs::rename(&new, &to)
                })();
                if done.is_err() {
                    let _ = fs::remove_file(&new);
                }
                done
            }
        }
    }

    pub fn put_file(&self, at: &str, path: &Path) -> io::Result<()> {
        let mut f = File::open(path)?;
        self.put(at, f.metadata()?.len(), trove_core::time::now_ms(), &mut f)
    }

    /// `None` if there is nothing of that name.
    pub fn get(&self, at: &str) -> io::Result<Option<Box<dyn Read + Send + '_>>> {
        match self {
            Place::S3(s) => s.get(at),
            Place::Dir(root) => match File::open(root.join(at)) {
                Ok(f) => Ok(Some(Box::new(f))),
                Err(e) if absent(&e) => Ok(None),
                Err(e) => Err(e),
            },
        }
    }

    /// `false` if it was not there.
    pub fn rename(&self, from: &str, to: &str, size: u64) -> io::Result<bool> {
        match self {
            Place::S3(s) => s.rename(from, to, size),
            Place::Dir(root) => {
                let (a, b) = (root.join(from), root.join(to));
                for n in 0.. {
                    match make_parent(&b).and_then(|()| fs::rename(&a, &b)) {
                        Ok(()) => break,
                        Err(e) if absent(&e) && fs::symlink_metadata(&a).is_err_and(|e| absent(&e)) => {
                            return Ok(false);
                        }
                        // Another file left that directory just now, and it was tidied away.
                        Err(e) if absent(&e) && n < 20 => {}
                        Err(e) => return Err(e),
                    }
                }
                self.tidy(from);
                Ok(true)
            }
        }
    }

    pub fn remove(&self, at: &str) -> io::Result<()> {
        match self {
            Place::S3(s) => s.remove(at),
            Place::Dir(root) => fs::remove_file(root.join(at)),
        }
    }

    /// Removes directories that have become empty.
    fn tidy(&self, at: &str) {
        let Place::Dir(root) = self else { return };
        let mut at = Path::new(at);
        while let Some(up) = at.parent().filter(|p| p.components().count() > 1) {
            if fs::remove_dir(root.join(up)).is_err() {
                return;
            }
            at = up;
        }
    }

    /// Every file below a directory, with its size, in pieces.
    pub fn list(
        &self,
        under: &str,
        f: &mut dyn FnMut(Vec<(String, u64)>) -> io::Result<()>,
    ) -> io::Result<()> {
        match self {
            Place::S3(s) => s.list(&format!("{under}/"), f),
            Place::Dir(root) => {
                let mut todo = vec![under.to_string()];
                let mut some = Vec::new();
                while let Some(dir) = todo.pop() {
                    let items = match fs::read_dir(root.join(&dir)) {
                        Ok(i) => i,
                        Err(e) if absent(&e) && dir == under => return Ok(()),
                        Err(e) => return Err(e),
                    };
                    for e in items {
                        let e = e?;
                        let Some(n) = e.file_name().to_str().map(|n| format!("{dir}/{n}")) else { continue };
                        let t = e.file_type()?;
                        if t.is_dir() {
                            todo.push(n);
                        } else if t.is_file() {
                            some.push((n, e.metadata()?.len()));
                        }
                    }
                    if some.len() >= 1000 {
                        f(std::mem::take(&mut some))?;
                    }
                }
                f(some)
            }
        }
    }

    /// The names directly below a directory that have something in them.
    pub fn names(&self, dir: &str) -> io::Result<Vec<String>> {
        match self {
            Place::S3(s) => s.names(dir),
            Place::Dir(root) => match fs::read_dir(root.join(dir)) {
                Ok(d) => Ok(d.flatten().filter_map(|e| e.file_name().into_string().ok()).collect()),
                Err(e) if absent(&e) => Ok(vec![]),
                Err(e) => Err(e),
            },
        }
    }

    pub fn remove_all(&self, dir: &str) -> io::Result<()> {
        match self {
            Place::S3(s) => s.remove_all(dir),
            Place::Dir(root) => match fs::remove_dir_all(root.join(dir)) {
                Err(e) if !absent(&e) => Err(e),
                _ => Ok(()),
            },
        }
    }

    /// Free and total bytes, where there is a limit.
    pub fn space(&self) -> Option<(u64, u64)> {
        match self {
            Place::S3(_) => None,
            Place::Dir(root) => crate::status::space(root).or_else(|| crate::status::space(root.parent()?)),
        }
    }

    /// Whether files can be written, moved, read and removed here.
    pub fn probe(&self) -> io::Result<()> {
        let (a, b, text) = ("Incoming/probe", "Incoming/probe-moved", b"Trove was here");
        self.put(a, text.len() as u64, 0, &mut &text[..])?;
        self.rename(a, b, text.len() as u64)?;
        let mut back = Vec::new();
        self.get(b)?.ok_or_else(|| failed("What was written there is gone"))?.read_to_end(&mut back)?;
        self.remove(b)?;
        if back == text { Ok(()) } else { Err(failed("What was written there came back different")) }
    }
}

fn absent(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory)
}

fn make_parent(p: &Path) -> io::Result<()> {
    fs::create_dir_all(p.parent().expect("inside the backup"))
}

const LONGEST: usize = 800;

/// The name a file gets in the backup: its own, unless some disk or cloud storage could not store that.
pub fn stored(path: &str) -> String {
    let short = |s: &str| block_hash(s.as_bytes()).to_string()[..10].to_string();
    let parts: Vec<String> = path
        .split('/')
        .map(|p| {
            // Different names must stay different, so what was changed gets a mark of its own.
            if name::windows_ok(p) && p.len() <= name::MAX_NAME {
                p.into()
            } else {
                marked(&name::tidy(p), &short(p))
            }
        })
        .collect();
    let out = parts.join("/");
    if out.len() <= LONGEST {
        return format!("Files/{out}");
    }
    let last = parts.last().expect("a path has a name");
    format!("Files/Long names/{}", marked(last, &block_hash(path.as_bytes()).to_string()[..32]))
}

fn marked(name: &str, mark: &str) -> String {
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 && name.len() - i <= 20 => name.split_at(i),
        _ => (name, ""),
    };
    let mut end = stem.len().min(name::MAX_NAME - ext.len() - mark.len() - 1);
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}~{mark}{ext}", &stem[..end])
}

/// Passes a file on and fails at its end if it was not the one that was meant.
pub struct Verified<R> {
    from: R,
    want: Hash,
    buf: Vec<u8>,
    at: usize,
    size: u64,
    blocks: Vec<Hash>,
    ended: bool,
    /// Whether the fault is on this side, and not where the bytes go.
    pub bad: bool,
}

impl<R: Read> Verified<R> {
    pub fn new(from: R, want: Hash) -> Verified<R> {
        Verified { from, want, buf: vec![], at: 0, size: 0, blocks: vec![], ended: false, bad: false }
    }

    fn more(&mut self) -> io::Result<()> {
        self.buf.clear();
        self.at = 0;
        (&mut self.from).take(BLOCK_SIZE as u64).read_to_end(&mut self.buf)?;
        if !self.buf.is_empty() {
            self.blocks.push(block_hash(&self.buf));
            self.size += self.buf.len() as u64;
        }
        if self.buf.len() < BLOCK_SIZE {
            self.ended = true;
            if content_hash(self.size, &self.blocks) != self.want {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "The file is not what it should be"));
            }
        }
        Ok(())
    }
}

impl<R: Read> Read for Verified<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.at == self.buf.len() && !self.ended {
            self.more().inspect_err(|_| self.bad = true)?;
        }
        let n = out.len().min(self.buf.len() - self.at);
        out[..n].copy_from_slice(&self.buf[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use trove_core::hash::Content;

    #[test]
    fn names_that_every_disk_can_store() {
        assert_eq!(stored("Family/Taxes/2026.pdf"), "Files/Family/Taxes/2026.pdf");
        let (a, b) = (stored("Family/a:b.txt"), stored("Family/a?b.txt"));
        assert!(a != b && a.starts_with("Files/Family/a-b~") && a.ends_with(".txt"), "{a} {b}");
        let deep = format!("Family/{}/x.txt", vec!["é".repeat(100); 20].join("/"));
        assert!(stored(&deep).starts_with("Files/Long names/x~") && stored(&deep).len() < 100);
        for p in ["Family/CON", "Family/dot.", &format!("F/{}", "ü".repeat(127))] {
            assert!(stored(p).split('/').all(name::windows_ok), "{}", stored(p));
        }
    }

    #[test]
    fn a_wrong_file_is_noticed() {
        let data: Vec<u8> = (0..9_000_000u32).map(|n| (n % 251) as u8).collect();
        for d in [&data[..], &data[..BLOCK_SIZE], &data[..1], &[]] {
            let hash = Content::of(d).hash;
            let mut out = Vec::new();
            Verified::new(d, hash).read_to_end(&mut out).unwrap();
            assert_eq!(out, d);
            let mut other = d.to_vec();
            other.push(1);
            let mut v = Verified::new(&other[..], hash);
            assert!(v.read_to_end(&mut vec![]).is_err() && v.bad);
        }
    }
}
