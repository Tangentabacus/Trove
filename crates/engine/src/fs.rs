//! What the engine needs from a file system. Paths are relative to the synced folder, separated by `/`.

use serde::{Deserialize, Serialize};
use std::io;
use trove_core::hash::{Content, Hash};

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

/// How an item in an on-demand folder stands with the operating system (docs/client.md §7). Everything is
/// false in ordinary folders, and for what was not marked yet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cloud {
    /// Marked as part of an on-demand folder.
    pub marked: bool,
    /// The system may free it, because the server has the content. Any change to the content ends this.
    pub in_sync: bool,
    /// Some or all of the content is not on this computer.
    pub online: bool,
    /// The user wants it to stay on this computer.
    pub keep: bool,
    /// The user asked to free its space.
    pub free: bool,
}

impl Cloud {
    /// Whether nothing has to be done about it.
    pub fn is_settled(&self) -> bool {
        self.marked && self.in_sync && !self.free && !(self.keep && self.online)
    }
}

#[derive(Clone, Debug)]
pub struct Meta {
    pub kind: FileKind,
    pub stat: Stat,
    pub cloud: Cloud,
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

    // ---- On-demand files. Only some systems have them.

    /// Whether files here can be online only.
    fn on_demand(&self) -> bool {
        false
    }
    /// The content that a marked file stands for, and how the file is now. `None` if somebody changed it since.
    /// This never reads or downloads the data.
    fn stands_for(&self, _path: &str) -> io::Result<Option<(Stat, Hash)>> {
        Ok(None)
    }
    /// Makes a file that is online only.
    fn make_online(&self, _path: &str, _size: u64, _mtime_ms: i64, _content: &Hash) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    /// Marks an item as in sync, if it still is as `stat` says. `content` is what the server has for a file.
    /// Returns how the item is afterwards.
    fn mark(&self, _path: &str, _stat: &Stat, _content: Option<&Hash>, _keep: bool) -> io::Result<Stat> {
        Err(io::ErrorKind::Unsupported.into())
    }
    /// Frees the space of a file that is marked in sync, and takes back the user's request to do so.
    fn free(&self, _path: &str) -> io::Result<Stat> {
        Err(io::ErrorKind::Unsupported.into())
    }
    /// Takes the mark off a file, because this may be the only copy.
    fn unmark(&self, _path: &str) {}
}

/// The hash of a file, without downloading it if it is online only.
pub fn hash_of<F: Fs>(fs: &F, path: &str) -> io::Result<Hash> {
    if fs.on_demand()
        && let Some((_, h)) = fs.stands_for(path)?
    {
        return Ok(h);
    }
    Ok(fs.read(path)?.hash)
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
    fn on_demand(&self) -> bool {
        (**self).on_demand()
    }
    fn stands_for(&self, path: &str) -> io::Result<Option<(Stat, Hash)>> {
        (**self).stands_for(path)
    }
    fn make_online(&self, path: &str, size: u64, mtime_ms: i64, content: &Hash) -> io::Result<()> {
        (**self).make_online(path, size, mtime_ms, content)
    }
    fn mark(&self, path: &str, stat: &Stat, content: Option<&Hash>, keep: bool) -> io::Result<Stat> {
        (**self).mark(path, stat, content, keep)
    }
    fn free(&self, path: &str) -> io::Result<Stat> {
        (**self).free(path)
    }
    fn unmark(&self, path: &str) {
        (**self).unmark(path);
    }
}
