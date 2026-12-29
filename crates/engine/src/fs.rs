//! What the engine needs from a file system. Paths are relative to the synced folder, separated by `/`.

use serde::{Deserialize, Serialize};
use std::io;
use trove_core::hash::Content;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    File,
    Dir,
    /// Links and special files, which do not sync.
    Other,
    /// A file whose data another sync program keeps elsewhere. Reading it would download it.
    Away,
}

/// What tells whether a file is still the one last seen.
#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Stat {
    pub size: u64,
    pub mtime_ns: i64,
    /// Set by the file system itself on every write.
    pub change_ns: i64,
    /// Inode number, then creation time where the file system has one.
    pub file_id: Vec<u8>,
}

impl Stat {
    /// Inode numbers are reused, and some network and FUSE file systems hand out new ones at will.
    /// Only one paired with a creation time identifies a file.
    pub fn has_identity(&self) -> bool {
        self.file_id.len() > 8
    }
    pub fn same_identity(&self, o: &Stat) -> bool {
        self.has_identity() && self.file_id == o.file_id
    }
    pub fn same_times(&self, o: &Stat) -> bool {
        (self.size, self.mtime_ns, self.change_ns) == (o.size, o.mtime_ns, o.change_ns)
    }
    /// Untouched since `o`. The file ID counts only where it means something.
    pub fn unchanged(&self, o: &Stat) -> bool {
        self.same_times(o) && (!self.has_identity() || !o.has_identity() || self.file_id == o.file_id)
    }
}

#[derive(Clone, Debug)]
pub struct Meta {
    pub kind: FileKind,
    pub stat: Stat,
}

pub struct Listed {
    /// `Err` holds a printable form of a name that is not valid UTF-8.
    pub name: Result<String, String>,
    pub meta: io::Result<Meta>,
}

pub trait Fs: Sync {
    /// Never follows a link. `None` when there is nothing.
    fn stat(&self, path: &str) -> io::Result<Option<Meta>>;
    fn list(&self, dir: &str) -> io::Result<Vec<Listed>>;
    /// Names only, which is much cheaper. Names that are not valid Unicode are left out.
    fn names(&self, dir: &str) -> io::Result<Vec<String>>;
    fn read(&self, path: &str) -> io::Result<Content>;
    fn mkdir(&self, path: &str) -> io::Result<()>;
    /// Fails if the directory is not empty.
    fn rmdir(&self, path: &str) -> io::Result<()>;
    fn remove(&self, path: &str) -> io::Result<()>;
    /// Fails with `AlreadyExists` rather than replacing anything.
    fn rename(&self, from: &str, to: &str) -> io::Result<()>;
    /// Copies a file and flushes it, sharing the data where the file system can.
    fn copy(&self, from: &str, to: &str) -> io::Result<()>;
    /// Sets the modification time, and the permissions a new file in `dir` should have.
    /// If `like` is a file that is being replaced, its permissions are used.
    fn prepare(&self, path: &str, mtime_ms: i64, dir: &str, like: Option<&str>) -> io::Result<()>;
    /// Flushes the directory itself, so that names in it survive a power cut.
    fn sync_dir(&self, dir: &str) -> io::Result<()>;
    /// Whether this computer can store an item of this name.
    fn storable(&self, _name: &str) -> bool {
        true
    }
    /// How many files are worth reading at once.
    fn readers(&self) -> usize {
        1
    }
}

pub fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() { name.into() } else { format!("{dir}/{name}") }
}

pub fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

pub const STAGING: &str = ".trove/staging";
pub const VERSIONS: &str = ".trove/versions";

pub fn aside(id: &str) -> String {
    format!("{STAGING}/aside-{id}")
}

impl<T: Fs + Send> Fs for std::sync::Arc<T> {
    fn stat(&self, path: &str) -> io::Result<Option<Meta>> {
        (**self).stat(path)
    }
    fn list(&self, dir: &str) -> io::Result<Vec<Listed>> {
        (**self).list(dir)
    }
    fn names(&self, dir: &str) -> io::Result<Vec<String>> {
        (**self).names(dir)
    }
    fn read(&self, path: &str) -> io::Result<Content> {
        (**self).read(path)
    }
    fn mkdir(&self, path: &str) -> io::Result<()> {
        (**self).mkdir(path)
    }
    fn rmdir(&self, path: &str) -> io::Result<()> {
        (**self).rmdir(path)
    }
    fn remove(&self, path: &str) -> io::Result<()> {
        (**self).remove(path)
    }
    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        (**self).rename(from, to)
    }
    fn copy(&self, from: &str, to: &str) -> io::Result<()> {
        (**self).copy(from, to)
    }
    fn prepare(&self, path: &str, mtime_ms: i64, dir: &str, like: Option<&str>) -> io::Result<()> {
        (**self).prepare(path, mtime_ms, dir, like)
    }
    fn sync_dir(&self, dir: &str) -> io::Result<()> {
        (**self).sync_dir(dir)
    }
    fn storable(&self, name: &str) -> bool {
        (**self).storable(name)
    }
    fn readers(&self) -> usize {
        (**self).readers()
    }
}
