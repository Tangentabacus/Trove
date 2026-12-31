//! The folder on disk, with a memory of what was read. Large files are read in the background, so that
//! they never hold up the small ones.

use crate::{lock, store::Sql};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicI64, AtomicU64, Ordering},
    },
    time::Instant,
};
use trove_core::hash::{Content, Hash};
use trove_engine::{
    fs::{Fs, Listed, Meta, Stat},
    realfs::RealFs,
};

const LARGE: u64 = 64 << 20;

pub struct Disk {
    pub real: Arc<RealFs>,
    /// Whether files may be freed that nobody asked to free.
    frees: bool,
    known: Mutex<HashMap<String, (Stat, Content)>>,
    queue: Mutex<Queue>,
    news: Condvar,
    /// Nothing could be freed the last time, so it waits until then, in ms.
    full_until: AtomicI64,
    /// Files that must stay as they are, because they differ from what the server has.
    spared: Mutex<HashSet<String>>,
    /// How many files were read, to tell progress from standstill.
    pub reads: AtomicU64,
}

/// What [`Disk::free_unused`] did.
#[derive(Clone, Copy, Debug, Default)]
pub struct Freed {
    pub files: u64,
    pub bytes: u64,
    /// Files that a program had open.
    pub busy: u64,
    /// There was no time for all.
    pub more: bool,
}

#[derive(Default)]
struct Queue {
    paths: VecDeque<String>,
    now: Option<String>,
    stop: bool,
}

impl Disk {
    pub fn new(real: Arc<RealFs>, frees: bool) -> Disk {
        Disk {
            real,
            frees,
            known: Mutex::default(),
            queue: Mutex::default(),
            news: Condvar::new(),
            full_until: AtomicI64::new(0),
            spared: Mutex::default(),
            reads: AtomicU64::new(0),
        }
    }
    pub fn remember(&self, path: String, stat: Stat, c: Content) {
        lock(&self.known).insert(path, (stat, c));
    }
    pub fn known(&self, path: &str) -> Option<(Stat, Content)> {
        lock(&self.known).get(path).cloned()
    }
    pub fn forget(&self, path: &str) {
        lock(&self.known).remove(path);
    }
    pub fn forget_all(&self) {
        lock(&self.known).clear();
    }
    pub fn is_large(size: u64) -> bool {
        size > LARGE
    }

    /// Frees files that the server has, the ones that were not used for the longest time first, until this many
    /// bytes are free. Does nothing in ordinary folders, or if the user does not want it.
    pub fn make_room(&self, want: u64) {
        /// Folders on one disk must not free space for the same reason twice.
        static ONE: Mutex<()> = Mutex::new(());
        let free = || self.real.free_bytes().map_or(u64::MAX, |f| f.0);
        let now = trove_core::time::now_ms();
        if !self.frees
            || !self.real.on_demand()
            || free() >= want
            || now < self.full_until.load(Ordering::Relaxed)
        {
            return;
        }
        let _one = lock(&ONE);
        // Tiny files give no space.
        let all = self.unused(0, 64 << 10);
        let mut gained = 0;
        for (_, size, path) in all {
            if free() >= want {
                return;
            }
            if self.real.free(&path).is_ok() {
                gained += size;
            }
        }
        if gained == 0 {
            self.full_until.store(now + 1_800_000, Ordering::Relaxed);
        }
    }

    /// The files that may be freed and were not used for some time, in ms: when that was, their size, and where
    /// they are. The ones that were not used for the longest time come first.
    pub fn unused(&self, unused_for: i64, smallest: u64) -> Vec<(i64, u64, String)> {
        let mut all = self.real.freeable();
        // What is in use would only have to come back.
        let before = trove_core::time::now_ms() - unused_for.max(600_000);
        let spared = lock(&self.spared);
        all.retain(|(used, size, path)| *used < before && *size >= smallest && !spared.contains(path));
        all.sort_unstable();
        all
    }
    /// Makes those files online only, until it is too late. Only what the server has, by all that is known here.
    pub fn free_unused(&self, unused_for: i64, smallest: u64, saved: &Sql, until: Instant, sum: &mut Freed) {
        for (_, size, path) in self.unused(unused_for, smallest) {
            if Instant::now() > until {
                sum.more = true;
                return;
            }
            // The system's mark says this already. But this is about the only copy that is here.
            if !saved.is_safe(&path).unwrap_or(false) {
                continue;
            }
            match self.real.free(&path) {
                Ok(_) => (sum.files, sum.bytes) = (sum.files + 1, sum.bytes + size),
                Err(_) => sum.busy += 1,
            }
        }
    }
    /// The same by itself, for as long as `go` says so. A file also counts as used when it came here or when
    /// the server got it, because Windows does not always note when one is opened. Returns how many files
    /// that were, and how many bytes.
    pub fn free_old(&self, unused_for: i64, saved: &Sql, go: impl Fn() -> bool) -> (u64, u64) {
        let before = trove_core::time::now_ms() - unused_for.max(600_000);
        let (mut files, mut bytes) = (0, 0);
        // Tiny files give no space.
        for (_, size, path) in self.unused(unused_for, 64 << 10) {
            if !go() {
                break;
            }
            let old = matches!(self.real.stat(&path), Ok(Some(m)) if m.stat.change_ns / 1_000_000 < before);
            if old && saved.is_safe(&path).unwrap_or(false) && self.real.free(&path).is_ok() {
                (files, bytes) = (files + 1, bytes + size);
            }
        }
        (files, bytes)
    }
    pub fn spare(&self, paths: HashSet<String>) {
        *lock(&self.spared) = paths;
    }

    /// Whether a file waits to be read in the background, or is being read.
    pub fn is_queued(&self, path: &str) -> bool {
        let q = lock(&self.queue);
        q.now.as_deref() == Some(path) || q.paths.iter().any(|p| p == path)
    }
    pub fn queued(&self) -> usize {
        let q = lock(&self.queue);
        q.paths.len() + usize::from(q.now.is_some())
    }
    /// The large file that is being read.
    pub fn reading(&self) -> Option<String> {
        lock(&self.queue).now.clone()
    }
    pub fn stop(&self) {
        lock(&self.queue).stop = true;
        self.news.notify_all();
    }

    /// Reads large files, one after another, until [`Disk::stop`]. `done` hears about each.
    pub fn read_large(&self, done: impl Fn(&str, Option<(&Stat, &Content)>)) {
        loop {
            let path = {
                let mut q = lock(&self.queue);
                q.now = None;
                loop {
                    if q.stop {
                        return;
                    }
                    if let Some(p) = q.paths.pop_front() {
                        q.now = Some(p.clone());
                        break p;
                    }
                    q = self.news.wait(q).unwrap_or_else(|e| e.into_inner());
                }
            };
            let got = self.read_now(&path).ok();
            lock(&self.queue).now = None;
            done(&path, got.as_ref().map(|(s, c)| (s, c)));
        }
    }

    fn read_now(&self, path: &str) -> io::Result<(Stat, Content)> {
        let before = self.real.stat(path)?.ok_or(io::ErrorKind::NotFound)?.stat;
        let f = self.real.open_unnoticed(path)?;
        let c = Content::read(Stoppable { f, disk: self })?;
        match self.real.stat(path)? {
            Some(m) if m.stat.same_times(&before) && c.size == before.size => {}
            _ => return Err(io::ErrorKind::WouldBlock.into()),
        }
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.remember(path.into(), before.clone(), c.clone());
        Ok((before, c))
    }
}

/// A file whose reading ends early when the folder stops.
struct Stoppable<'a> {
    f: std::fs::File,
    disk: &'a Disk,
}
impl io::Read for Stoppable<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if lock(&self.disk.queue).stop {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        self.f.read(buf)
    }
}

impl Fs for Disk {
    fn read(&self, path: &str) -> io::Result<Content> {
        let now = self.real.stat(path)?.ok_or(io::ErrorKind::NotFound)?.stat;
        if let Some((s, c)) = lock(&self.known).get(path)
            && s.unchanged(&now)
        {
            return Ok(c.clone());
        }
        if Disk::is_large(now.size) {
            let mut q = lock(&self.queue);
            if q.now.as_deref() != Some(path) && !q.paths.iter().any(|p| p == path) {
                q.paths.push_back(path.into());
                self.news.notify_all();
            }
            return Err(io::ErrorKind::WouldBlock.into());
        }
        Ok(self.read_now(path)?.1)
    }
    fn stat(&self, path: &str) -> io::Result<Option<Meta>> {
        self.real.stat(path)
    }
    fn list(&self, dir: &str) -> io::Result<Vec<Listed>> {
        self.real.list(dir)
    }
    fn names(&self, dir: &str) -> io::Result<Vec<String>> {
        self.real.names(dir)
    }
    fn mkdir(&self, path: &str) -> io::Result<()> {
        self.real.mkdir(path)
    }
    fn rmdir(&self, path: &str) -> io::Result<()> {
        self.real.rmdir(path)
    }
    fn remove(&self, path: &str) -> io::Result<()> {
        self.real.remove(path)
    }
    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        self.real.rename(from, to)
    }
    fn copy(&self, from: &str, to: &str) -> io::Result<()> {
        self.real.copy(from, to)
    }
    fn prepare(&self, path: &str, mtime_ms: i64, dir: &str, like: Option<&str>) -> io::Result<()> {
        self.real.prepare(path, mtime_ms, dir, like)
    }
    fn sync_dir(&self, dir: &str) -> io::Result<()> {
        self.real.sync_dir(dir)
    }
    fn storable(&self, name: &str) -> bool {
        self.real.storable(name)
    }
    fn readers(&self) -> usize {
        self.real.readers()
    }
    fn on_demand(&self) -> bool {
        self.real.on_demand()
    }
    fn stands_for(&self, path: &str) -> io::Result<Option<(Stat, Hash)>> {
        self.real.stands_for(path)
    }
    fn make_online(&self, path: &str, size: u64, mtime_ms: i64, content: &Hash) -> io::Result<()> {
        self.real.make_online(path, size, mtime_ms, content)
    }
    fn mark(&self, path: &str, stat: &Stat, content: Option<&Hash>, keep: bool) -> io::Result<Stat> {
        self.real.mark(path, stat, content, keep)
    }
    fn free(&self, path: &str) -> io::Result<Stat> {
        self.real.free(path)
    }
    fn unmark(&self, path: &str) {
        self.real.unmark(path);
    }
}
