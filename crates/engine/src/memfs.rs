//! A file system in memory, with stuck files and crashes on demand, for the convergence tests.

use crate::fs::{Cloud, FileKind, Fs, Listed, Meta, Stat, join, split};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::{self, ErrorKind::*},
    sync::{Mutex, MutexGuard},
};
use trove_core::hash::{Content, Hash};

struct Node {
    kind: FileKind,
    data: Vec<u8>,
    kids: BTreeMap<String, u64>,
    mtime_ns: i64,
    change_ns: i64,
    birth_ns: i64,
    cloud: Cloud,
    stands_for: Option<Hash>,
}

struct Inner {
    nodes: HashMap<u64, Node>,
    next: u64,
    clock_ns: i64,
    locked: HashSet<u64>,
    fuse: Option<u32>,
    crashed: bool,
    /// Without it, file IDs are bare inode numbers that change at every restart.
    identity: bool,
    shift: u64,
    trace: Option<String>,
    /// Set in an on-demand folder: what files that are online only have in them.
    online: Option<HashMap<Hash, Vec<u8>>>,
}

pub struct MemFs(Mutex<Inner>);

impl MemFs {
    pub fn new(identity: bool) -> MemFs {
        let mut i = Inner {
            nodes: HashMap::new(),
            next: 1,
            clock_ns: 0,
            locked: HashSet::new(),
            fuse: None,
            crashed: false,
            identity,
            shift: 0,
            trace: None,
            online: None,
        };
        i.add(FileKind::Dir);
        let fs = MemFs(Mutex::new(i));
        for d in [".trove", crate::fs::STAGING, crate::fs::VERSIONS] {
            fs.mkdir(d).expect("a new file system is empty");
        }
        fs
    }
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().expect("not poisoned")
    }
    pub fn set_time(&self, ms: i64) {
        let mut i = self.lock();
        i.clock_ns = i.clock_ns.max(ms * 1_000_000);
    }
    /// The next `n` changes succeed and everything after them fails, until [`MemFs::reboot`].
    pub fn crash_after(&self, n: u32) {
        self.lock().fuse = Some(n);
    }
    /// Makes it an on-demand folder.
    pub fn set_on_demand(&self) {
        self.lock().online = Some(HashMap::new());
    }
    /// Says what will be downloaded for a content.
    pub fn know(&self, h: &Hash, data: &[u8]) {
        if let Some(o) = &mut self.lock().online {
            o.insert(*h, data.to_vec());
        }
    }
    /// The system frees every file that it may free and that `choose` picks, as Storage Sense does.
    pub fn free_some(&self, mut choose: impl FnMut() -> bool) {
        let mut i = self.lock();
        let now = i.clock_ns;
        let mut ids: Vec<u64> = i.nodes.keys().copied().collect();
        ids.sort();
        for id in ids {
            let n = i.nodes.get_mut(&id).expect("listed");
            if n.kind == FileKind::File && n.cloud.in_sync && !n.cloud.keep && choose() {
                assert_eq!(Some(Content::of(&n.data).hash), n.stands_for, "marked in sync, but it is not");
                n.cloud.online = true;
                n.change_ns = now;
            }
        }
    }
    /// Downloads a file, as opening it does.
    pub fn open(&self, path: &str) {
        let mut i = self.lock();
        let now = i.clock_ns;
        if let Ok(Some(id)) = i.find(path) {
            let n = i.nodes.get_mut(&id).expect("found");
            if std::mem::take(&mut n.cloud.online) {
                n.change_ns = now;
            }
        }
    }
    /// What a right click in the file manager does.
    pub fn wish(&self, path: &str, keep: bool) {
        let mut i = self.lock();
        let now = i.clock_ns;
        if let Ok(Some(id)) = i.find(path) {
            let n = i.nodes.get_mut(&id).expect("found");
            (n.cloud.keep, n.cloud.free, n.change_ns) = (keep, !keep, now);
        }
    }
    /// Prints every change from now on, under this name.
    pub fn trace(&self, name: &str) {
        self.lock().trace = Some(name.into());
    }
    /// Runs `f` as another program would: a crash of the engine does not concern it.
    pub fn outside<T>(&self, f: impl FnOnce() -> T) -> T {
        let (fuse, crashed) = {
            let mut i = self.lock();
            i.locked.clear();
            (i.fuse.take(), std::mem::take(&mut i.crashed))
        };
        let v = f();
        let mut i = self.lock();
        (i.fuse, i.crashed) = (fuse, crashed);
        v
    }
    pub fn crashed(&self) -> bool {
        self.lock().crashed
    }
    pub fn reboot(&self) -> bool {
        let mut i = self.lock();
        i.fuse = None;
        i.shift += 1000;
        std::mem::take(&mut i.crashed)
    }
    pub fn write(&self, path: &str, data: &[u8], mtime_ms: i64) -> io::Result<()> {
        let mut i = self.lock();
        i.tick()?;
        let now = i.clock_ns;
        let id = match i.find(path)? {
            Some(id) => id,
            None => {
                let id = i.add(FileKind::File);
                i.link(path, id)?;
                id
            }
        };
        let n = i.nodes.get_mut(&id).expect("linked");
        (n.data, n.mtime_ns, n.change_ns) = (data.to_vec(), mtime_ms * 1_000_000, now);
        (n.cloud.in_sync, n.cloud.online) = (false, false);
        Ok(())
    }
    pub fn data(&self, path: &str) -> io::Result<Vec<u8>> {
        let i = self.lock();
        let id = i.find(path)?.ok_or(NotFound)?;
        Ok(i.nodes[&id].data.clone())
    }
    pub fn set_locked(&self, path: &str, on: bool) {
        let mut i = self.lock();
        if let Ok(Some(id)) = i.find(path) {
            if on {
                i.locked.insert(id)
            } else {
                i.locked.remove(&id)
            };
        }
    }
    pub fn unlock_all(&self) {
        self.lock().locked.clear();
    }
    /// Every synced item with its data, `None` for directories.
    pub fn tree(&self) -> Vec<(String, Option<Vec<u8>>)> {
        let mut out = Vec::new();
        let mut todo = vec![String::new()];
        while let Some(d) = todo.pop() {
            for l in self.list(&d).expect("a directory") {
                let n = l.name.expect("valid");
                if trove_core::name::ignored(&n) {
                    continue;
                }
                let p = join(&d, &n);
                if l.meta.expect("readable").kind == FileKind::Dir {
                    out.push((p.clone(), None));
                    todo.push(p);
                } else {
                    let data = self.data(&p).expect("a file");
                    out.push((p, Some(data)));
                }
            }
        }
        out.sort();
        out
    }
    pub fn remove_all(&self, path: &str) -> io::Result<()> {
        if self.stat(path)?.is_some_and(|m| m.kind == FileKind::Dir) {
            for n in self.names(path)? {
                self.remove_all(&join(path, &n))?;
            }
            return self.rmdir(path);
        }
        self.remove(path)
    }
}

impl Inner {
    fn say(&self, what: &str, path: &str, to: &str, id: u64) {
        if let Some(t) = &self.trace {
            println!("      {t}: {what} {path} {to} {}", String::from_utf8_lossy(&self.nodes[&id].data));
        }
    }
    fn add(&mut self, kind: FileKind) -> u64 {
        let t = self.clock_ns;
        let n = Node {
            kind,
            data: vec![],
            kids: BTreeMap::new(),
            mtime_ns: t,
            change_ns: t,
            birth_ns: t,
            cloud: Cloud::default(),
            stands_for: None,
        };
        self.nodes.insert(self.next, n);
        self.next += 1;
        self.next - 1
    }
    fn tick(&mut self) -> io::Result<()> {
        if let Some(f) = &mut self.fuse {
            if *f == 0 {
                self.crashed = true;
            } else {
                *f -= 1;
            }
        }
        if self.crashed {
            return Err(io::Error::other("crashed"));
        }
        self.clock_ns += 1;
        Ok(())
    }
    fn find(&self, path: &str) -> io::Result<Option<u64>> {
        let mut at = 1;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            let n = &self.nodes[&at];
            if n.kind != FileKind::Dir {
                return Ok(None);
            }
            match n.kids.get(part) {
                Some(id) => at = *id,
                None => return Ok(None),
            }
        }
        Ok(Some(at))
    }
    fn dir(&self, path: &str) -> io::Result<u64> {
        let id = self.find(path)?.ok_or(NotFound)?;
        if self.nodes[&id].kind == FileKind::Dir { Ok(id) } else { Err(NotADirectory.into()) }
    }
    fn link(&mut self, path: &str, id: u64) -> io::Result<()> {
        let (dir, name) = split(path);
        let d = self.find(dir)?.ok_or(NotFound)?;
        let d = self.nodes.get_mut(&d).expect("found");
        if d.kind != FileKind::Dir {
            return Err(NotADirectory.into());
        }
        if d.kids.contains_key(name) {
            return Err(AlreadyExists.into());
        }
        d.kids.insert(name.into(), id);
        Ok(())
    }
    fn unlink(&mut self, path: &str) -> io::Result<u64> {
        let (dir, name) = split(path);
        let d = self.find(dir)?.ok_or(NotFound)?;
        self.nodes.get_mut(&d).expect("found").kids.remove(name).ok_or(NotFound.into())
    }
    fn meta(&self, id: u64) -> Meta {
        let n = &self.nodes[&id];
        let mut file_id = if self.identity { id } else { id + self.shift }.to_le_bytes().to_vec();
        if self.identity {
            file_id.extend(n.birth_ns.to_le_bytes());
        }
        let stat = Stat { size: n.data.len() as u64, mtime_ns: n.mtime_ns, change_ns: n.change_ns, file_id };
        Meta { kind: n.kind, stat, cloud: n.cloud }
    }
    fn here(&self, id: u64) -> io::Result<()> {
        if self.nodes[&id].cloud.online { Err(io::Error::other("this would download it")) } else { Ok(()) }
    }
    fn usable(&self, id: u64) -> io::Result<()> {
        if self.locked.contains(&id) { Err(ResourceBusy.into()) } else { Ok(()) }
    }
}

impl Fs for MemFs {
    fn stat(&self, path: &str) -> io::Result<Option<Meta>> {
        let i = self.lock();
        Ok(i.find(path)?.map(|id| i.meta(id)))
    }
    fn list(&self, dir: &str) -> io::Result<Vec<Listed>> {
        let i = self.lock();
        let d = i.dir(dir)?;
        Ok(i.nodes[&d]
            .kids
            .iter()
            .map(|(n, id)| Listed { name: Ok(n.clone()), meta: Ok(i.meta(*id)) })
            .collect())
    }
    fn names(&self, dir: &str) -> io::Result<Vec<String>> {
        let i = self.lock();
        let d = i.dir(dir)?;
        Ok(i.nodes[&d].kids.keys().cloned().collect())
    }
    fn read(&self, path: &str) -> io::Result<Content> {
        let i = self.lock();
        let id = i.find(path)?.ok_or(NotFound)?;
        i.usable(id)?;
        i.here(id)?;
        Ok(Content::of(&i.nodes[&id].data))
    }
    fn mkdir(&self, path: &str) -> io::Result<()> {
        let mut i = self.lock();
        i.tick()?;
        let id = i.add(FileKind::Dir);
        i.link(path, id)?;
        i.say("mkdir", path, "", id);
        Ok(())
    }
    fn rmdir(&self, path: &str) -> io::Result<()> {
        let mut i = self.lock();
        i.tick()?;
        let id = i.dir(path)?;
        if !i.nodes[&id].kids.is_empty() {
            return Err(DirectoryNotEmpty.into());
        }
        i.say("rmdir", path, "", id);
        i.unlink(path).map(drop)
    }
    fn remove(&self, path: &str) -> io::Result<()> {
        let mut i = self.lock();
        i.tick()?;
        if let Some(id) = i.find(path)? {
            i.usable(id)?;
            i.say("remove", path, "", id);
        }
        i.unlink(path).map(drop)
    }
    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let mut i = self.lock();
        i.tick()?;
        let id = i.find(from)?.ok_or(NotFound)?;
        i.usable(id)?;
        if to.starts_with(&format!("{from}/")) {
            return Err(InvalidInput.into());
        }
        i.link(to, id)?;
        i.unlink(from)?;
        i.say("rename", from, to, id);
        let now = i.clock_ns;
        i.nodes.get_mut(&id).expect("found").change_ns = now;
        Ok(())
    }
    fn copy(&self, from: &str, to: &str) -> io::Result<()> {
        let mut i = self.lock();
        i.tick()?;
        let src = i.find(from)?.ok_or(NotFound)?;
        i.usable(src)?;
        i.here(src)?;
        let id = i.add(FileKind::File);
        let data = i.nodes[&src].data.clone();
        i.nodes.get_mut(&id).expect("added").data = data;
        i.say("copy", from, to, id);
        i.link(to, id)
    }
    fn prepare(&self, path: &str, mtime_ms: i64, _: &str, _: Option<&str>) -> io::Result<()> {
        let mut i = self.lock();
        i.tick()?;
        let id = i.find(path)?.ok_or(NotFound)?;
        i.nodes.get_mut(&id).expect("found").mtime_ns = mtime_ms * 1_000_000;
        Ok(())
    }
    fn sync_dir(&self, _: &str) -> io::Result<()> {
        if self.lock().crashed { Err(io::Error::other("crashed")) } else { Ok(()) }
    }
    fn on_demand(&self) -> bool {
        self.lock().online.is_some()
    }
    fn stands_for(&self, path: &str) -> io::Result<Option<(Stat, Hash)>> {
        let i = self.lock();
        let id = i.find(path)?.ok_or(NotFound)?;
        let n = &i.nodes[&id];
        let h = n.stands_for.filter(|_| n.cloud.in_sync || n.cloud.online);
        Ok(h.map(|h| (i.meta(id).stat, h)))
    }
    fn make_online(&self, path: &str, size: u64, mtime_ms: i64, content: &Hash) -> io::Result<()> {
        let mut i = self.lock();
        i.tick()?;
        let data = i.online.as_ref().and_then(|o| o.get(content).cloned()).ok_or(NotFound)?;
        assert_eq!(data.len() as u64, size);
        let id = i.add(FileKind::File);
        let n = i.nodes.get_mut(&id).expect("added");
        (n.data, n.mtime_ns, n.stands_for) = (data, mtime_ms * 1_000_000, Some(*content));
        n.cloud = Cloud { marked: true, in_sync: true, online: true, ..Cloud::default() };
        i.link(path, id)
    }
    fn mark(&self, path: &str, stat: &Stat, content: Option<&Hash>, keep: bool) -> io::Result<Stat> {
        let mut i = self.lock();
        i.tick()?;
        let id = i.find(path)?.ok_or(NotFound)?;
        i.usable(id)?;
        if i.nodes[&id].kind == FileKind::File && !i.meta(id).stat.unchanged(stat) {
            return Err(ResourceBusy.into());
        }
        let now = i.clock_ns;
        let n = i.nodes.get_mut(&id).expect("found");
        (n.cloud.marked, n.cloud.in_sync, n.change_ns) = (true, true, now);
        n.cloud.keep |= keep;
        n.stands_for = content.copied();
        Ok(i.meta(id).stat)
    }
    fn free(&self, path: &str) -> io::Result<Stat> {
        let mut i = self.lock();
        i.tick()?;
        let id = i.find(path)?.ok_or(NotFound)?;
        i.usable(id)?;
        let now = i.clock_ns;
        let n = i.nodes.get_mut(&id).expect("found");
        assert!(n.cloud.in_sync);
        n.cloud.online = n.kind == FileKind::File;
        (n.cloud.free, n.change_ns) = (false, now);
        Ok(i.meta(id).stat)
    }
    fn unmark(&self, path: &str) {
        let mut i = self.lock();
        if let Ok(Some(id)) = i.find(path) {
            i.nodes.get_mut(&id).expect("found").cloud.in_sync = false;
        }
    }
}
