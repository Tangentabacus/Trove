//! Finds what changed on disk since `base` (docs/protocol.md §7.3).

use crate::{
    Issue, Result,
    fs::{Cloud, FileKind, Fs, Meta, Stat, join},
    state::{Base, Parent, State},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, btree_map::Entry, hash_map},
    io,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use trove_core::{
    hash::{Content, Hash, MAX_FILE_SIZE},
    id::{self, EntryId},
    name,
    proto::{Data, Kind},
};

/// Which directories to look at.
#[derive(Clone, Debug, Default)]
pub struct Marks {
    pub all: bool,
    pub dirs: BTreeSet<Parent>,
}

impl Marks {
    pub fn everything() -> Marks {
        Marks { all: true, dirs: BTreeSet::new() }
    }
    pub fn is_empty(&self) -> bool {
        !self.all && self.dirs.is_empty()
    }
    pub fn merge(&mut self, o: Marks) {
        self.all |= o.all;
        self.dirs.extend(o.dirs);
    }
}

pub struct Options {
    pub now_ms: i64,
    /// A file must have been quiet for this long.
    pub settle_ms: i64,
    /// Read every file, to find damage.
    pub verify: bool,
    /// Stop reading files after this long and leave the rest for the next scan.
    pub budget: Duration,
    /// Stop looking further once this many unknown files were found.
    pub max_new: usize,
}

impl Options {
    pub fn new(now_ms: i64) -> Options {
        Options { now_ms, settle_ms: 2000, verify: false, budget: Duration::from_secs(10), max_new: 20_000 }
    }
}

/// An item that is not in `base`.
#[derive(Clone, Debug)]
pub struct New {
    pub id: EntryId,
    pub parent: Parent,
    pub name: String,
    pub kind: Kind,
    pub data: Option<Data>,
}

#[derive(Clone, Debug)]
pub struct Moved {
    pub id: EntryId,
    pub parent: Parent,
    pub name: String,
}

#[derive(Clone, Debug)]
pub struct Modified {
    pub id: EntryId,
    pub base: Hash,
    pub data: Data,
}

/// Where an item was seen, for recording and for checks before touching it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Seen {
    pub path: String,
    pub stat: Stat,
}

#[derive(Clone, Default)]
pub struct Diff {
    pub new: Vec<New>,
    pub moved: Vec<Moved>,
    pub modified: Vec<Modified>,
    pub gone: Vec<EntryId>,
    /// Same place and content, different times.
    pub restat: Vec<Base>,
    /// The disk altered these: same size and times, different bytes.
    pub damaged: Vec<EntryId>,
    /// Files read and found intact, when verifying.
    pub verified: Vec<EntryId>,
    pub seen: HashMap<EntryId, Seen>,
    pub issues: Vec<Issue>,
    /// Files that are still being written.
    pub unsettled: Vec<String>,
    /// To look at again.
    pub retry: Marks,
    /// Items in place whose mark is missing, or for which the user asked something (docs/client.md §7).
    pub tend: Vec<EntryId>,
    /// Files that were changed while part of them is online only. They have to be complete to be read.
    pub incomplete: Vec<String>,
    /// Files that are online only and stand for a content that the index does not know, while their entry is
    /// unknown, deleted, or has moved on to another content. They are left from an earlier state, and there is
    /// nothing in them.
    pub stale: Vec<String>,
}

impl Diff {
    pub fn is_clean(&self) -> bool {
        self.new.is_empty() && self.moved.is_empty() && self.modified.is_empty() && self.gone.is_empty()
    }
}

struct Odd {
    parent: Parent,
    name: String,
    path: String,
    meta: Meta,
    /// The entry that `base` has under this name.
    here: Option<Base>,
}

struct Visit {
    id: Parent,
    path: String,
    /// `base` may have children for it.
    known: bool,
    deep: bool,
    depth: usize,
}

/// A file whose bytes have to be read.
struct ToRead {
    parent: Parent,
    name: String,
    path: String,
    stat: Stat,
    cloud: Cloud,
    known: Option<Base>,
}

struct Scan<'a, F: Fs, S: State> {
    fs: &'a F,
    st: &'a S,
    opt: &'a Options,
    queue: Vec<Visit>,
    odd: Vec<Odd>,
    late_dirs: Vec<(Odd, bool, usize)>,
    bound: HashSet<EntryId>,
    missing: Vec<Base>,
    read: Vec<ToRead>,
    out: Diff,
}

pub fn scan<F: Fs, S: State>(fs: &F, st: &S, marks: &Marks, opt: &Options) -> Result<Diff> {
    let mut s = Scan {
        fs,
        st,
        opt,
        queue: Vec::new(),
        odd: Vec::new(),
        late_dirs: Vec::new(),
        bound: HashSet::new(),
        missing: Vec::new(),
        read: Vec::new(),
        out: Diff::default(),
    };
    if marks.all {
        s.queue.push(Visit { id: None, path: String::new(), known: true, deep: true, depth: 0 });
    } else {
        for d in &marks.dirs {
            if let Some(path) = st.base_path(d.as_deref())? {
                let depth = if path.is_empty() { 0 } else { path.split('/').count() };
                s.queue.push(Visit { id: d.clone(), path, known: true, deep: false, depth });
            }
        }
    }
    let complete = s.walk()?;
    s.match_files()?;
    let complete = s.read_files()? && complete;
    s.finish(complete)
}

impl<F: Fs, S: State> Scan<'_, F, S> {
    fn issue(&mut self, i: Issue) {
        self.out.issues.push(i);
    }
    fn again(&mut self, dir: &Parent) {
        self.out.retry.dirs.insert(dir.clone());
    }

    /// Visits directories until none are left, or too much is new. Returns whether it got to the end.
    fn walk(&mut self) -> Result<bool> {
        let mut visited = HashSet::new();
        loop {
            while let Some(v) = self.queue.pop() {
                if self.odd.len() >= self.opt.max_new {
                    self.again(&v.id);
                    for v in std::mem::take(&mut self.queue) {
                        self.again(&v.id);
                    }
                    for (o, ..) in std::mem::take(&mut self.late_dirs) {
                        self.again(&o.parent);
                    }
                    return Ok(false);
                }
                if visited.insert(v.path.clone()) {
                    self.visit(v)?;
                }
            }
            // Directories that no identity matched: the entry of that name, or a new one.
            let Some((o, deep, depth)) = self.late_dirs.pop() else { return Ok(true) };
            match o.here {
                Some(b) if !self.bound.contains(&b.id) => {
                    self.bind_dir(b, o.parent, o.name, o.path, o.meta, deep, depth)
                }
                _ if self.st.name_is_hidden(o.parent.as_deref(), &name::key(&o.name))? => {
                    let why = "A folder of this name is on the server, and this computer leaves it out";
                    self.issue(Issue::new("name_skipped", &o.path, why));
                }
                _ => {
                    let id = id::new("ent_", self.opt.now_ms);
                    self.out.seen.insert(id.clone(), Seen { path: o.path.clone(), stat: o.meta.stat });
                    self.out.new.push(New {
                        id: id.clone(),
                        parent: o.parent,
                        name: o.name,
                        kind: Kind::Dir,
                        data: None,
                    });
                    self.queue.push(Visit { id: Some(id), path: o.path, known: false, deep: true, depth });
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn bind_dir(
        &mut self,
        b: Base,
        parent: Parent,
        name: String,
        path: String,
        meta: Meta,
        deep: bool,
        depth: usize,
    ) {
        let moved = b.parent != parent || b.name != name;
        self.bound.insert(b.id.clone());
        self.out.seen.insert(b.id.clone(), Seen { path: path.clone(), stat: meta.stat.clone() });
        if moved {
            self.out.moved.push(Moved { id: b.id.clone(), parent, name });
        }
        if deep || moved {
            self.queue.push(Visit { id: Some(b.id.clone()), path, known: true, deep: true, depth });
        }
        self.tend(&b.id, &meta.cloud);
        // Directory times change with every file in them and say nothing.
        if b.stat.file_id != meta.stat.file_id {
            self.out.restat.push(Base { stat: Stat { file_id: meta.stat.file_id, ..Stat::default() }, ..b });
        }
    }

    /// The entry in `base` with this identity, unless it is a second link to a file still in place.
    fn by_identity(&self, stat: &Stat, kind: Kind) -> Result<Option<Base>> {
        if !stat.has_identity() {
            return Ok(None);
        }
        let mut found = None;
        for b in self.st.base_by_file_id(&stat.file_id)? {
            if b.kind != kind || self.bound.contains(&b.id) {
                continue;
            }
            let still_there = match self.st.base_path(Some(&b.id))? {
                Some(p) => self.fs.stat(&p).ok().flatten().is_some_and(|m| m.stat.file_id == stat.file_id),
                None => false,
            };
            if !still_there {
                if self.stands(&b)? {
                    return Ok(Some(b));
                }
                found = found.or(Some(b));
            }
        }
        Ok(found)
    }

    /// Whether an entry still is what `base` says, for all that is known here.
    ///
    /// A scan that did not get to the end can take a moved file for a new one, and then two entries in `base`
    /// mean the same file. The file has to go to one that stands. Otherwise that one looks deleted, the other
    /// gets its newer content, and nobody has what was in the file.
    fn stands(&self, b: &Base) -> Result<bool> {
        Ok(self.st.remote(&b.id)?.is_some_and(|r| !r.deleted && r.content == b.content))
    }

    /// An item that cannot sync must not look deleted.
    fn protect(&mut self, meta: &io::Result<Meta>, here: Option<&Base>) -> Result<()> {
        if let Some(b) = here {
            self.bound.insert(b.id.clone());
        } else if let Ok(m) = meta {
            let kind = if m.kind == FileKind::Dir { Kind::Dir } else { Kind::File };
            if let Some(b) = self.by_identity(&m.stat, kind)? {
                self.bound.insert(b.id);
            }
        }
        Ok(())
    }

    fn visit(&mut self, v: Visit) -> Result<()> {
        let mut listed = match self.fs.list(&v.path) {
            Ok(l) => l,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                // It moved or went away during the scan, or a directory above it did.
                if let Some(id) = &v.id
                    && let Some(b) = self.st.base(id)?
                {
                    self.again(&b.parent);
                }
                return Ok(());
            }
            Err(e) => {
                self.issue(Issue::from_io(&v.path, &e));
                self.again(&v.id);
                return Ok(());
            }
        };
        let mut base: BTreeMap<String, Base> = BTreeMap::new();
        if v.known {
            let dirs: HashSet<&str> = listed
                .iter()
                .filter(|l| matches!(&l.meta, Ok(m) if m.kind == FileKind::Dir))
                .filter_map(|l| l.name.as_deref().ok())
                .collect();
            for b in self.st.base_children(v.id.as_deref())? {
                // When a new item took the place of one whose deletion is not sent yet, `base` has two.
                let fits = b.kind.is_dir() == dirs.contains(b.name.as_str());
                match base.entry(b.name.clone()) {
                    Entry::Vacant(e) => drop(e.insert(b)),
                    Entry::Occupied(mut e) if fits => self.missing.push(e.insert(b)),
                    Entry::Occupied(_) => self.missing.push(b),
                }
            }
        }
        listed.sort_by(|a, b| a.name.cmp(&b.name));
        let mut keys: HashMap<String, String> = HashMap::new();
        for l in &listed {
            if let Ok(n) = &l.name
                && base.contains_key(n)
            {
                keys.insert(name::key(n), n.clone());
            }
        }
        for l in listed {
            let n = match l.name {
                Ok(n) => n,
                Err(shown) => {
                    self.protect(&l.meta, None)?;
                    self.issue(Issue::new(
                        "name_invalid",
                        &join(&v.path, &shown),
                        "The name is not valid Unicode",
                    ));
                    continue;
                }
            };
            if name::ignored(&n) {
                continue;
            }
            let path = join(&v.path, &n);
            let here = base.remove(&n);
            let problem = if !name::valid(&n) {
                Some(("name_invalid", "The name has characters that cannot be synced".into()))
            } else if v.depth >= name::MAX_DEPTH {
                Some(("name_invalid", "Too many directories inside each other".into()))
            } else {
                match keys.get(&name::key(&n)) {
                    Some(first) if *first != n => {
                        Some(("name_clash", format!("It differs from \"{first}\" only in case or accents")))
                    }
                    _ => match &l.meta {
                        Ok(m) if m.kind == FileKind::Other => {
                            Some(("link_skipped", "Links and special files are not synced".into()))
                        }
                        Ok(m) if m.kind == FileKind::Away => {
                            Some(("cloud_only", "Another sync program keeps this file online only".into()))
                        }
                        Ok(m) if m.stat.size > MAX_FILE_SIZE && m.kind == FileKind::File => {
                            Some(("too_large", "The file is larger than 2 TiB".into()))
                        }
                        _ => None,
                    },
                }
            };
            if let Some((issue, detail)) = problem {
                // A link that replaced a file is a deletion of that file.
                if issue != "link_skipped" {
                    self.protect(&l.meta, here.as_ref())?;
                } else if let Some(b) = here {
                    self.missing.push(b);
                }
                self.issue(Issue::new(issue, &path, detail));
                continue;
            }
            keys.insert(name::key(&n), n.clone());
            let meta = match l.meta {
                Ok(m) => m,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    self.missing.extend(here);
                    continue;
                }
                Err(e) => {
                    self.protect(&Err(io::ErrorKind::Other.into()), here.as_ref())?;
                    self.issue(Issue::from_io(&path, &e));
                    self.again(&v.id);
                    continue;
                }
            };
            let kind = if meta.kind == FileKind::Dir { Kind::Dir } else { Kind::File };
            let here = match here {
                Some(b) if b.kind != kind => {
                    self.missing.push(b);
                    None
                }
                h => h,
            };
            let in_place = here.as_ref().is_some_and(|b| {
                !b.stat.has_identity()
                    || !meta.stat.has_identity()
                    || b.stat.file_id == meta.stat.file_id
                    || (kind == Kind::File && b.stat.same_times(&meta.stat))
            });
            match (kind, in_place) {
                (Kind::Dir, true) => {
                    let b = here.expect("in place");
                    self.bind_dir(b, v.id.clone(), n, path, meta, v.deep, v.depth + 1);
                }
                (Kind::File, true) => {
                    let b = here.expect("in place");
                    self.bound.insert(b.id.clone());
                    self.check_file(b, v.id.clone(), n, path, meta);
                }
                (Kind::Dir, false) => match self.by_identity(&meta.stat, kind)? {
                    Some(b) => {
                        self.missing.extend(here);
                        self.bind_dir(b, v.id.clone(), n, path, meta, true, v.depth + 1);
                    }
                    None => {
                        self.missing.extend(here.clone());
                        let o = Odd { parent: v.id.clone(), name: n, path, meta, here };
                        self.late_dirs.push((o, v.deep, v.depth + 1));
                    }
                },
                (Kind::File, false) => {
                    self.missing.extend(here.clone());
                    self.odd.push(Odd { parent: v.id.clone(), name: n, path, meta, here });
                }
            }
        }
        self.missing.extend(base.into_values());
        Ok(())
    }

    /// A file bound to an entry: is its content still the same?
    fn check_file(&mut self, b: Base, parent: Parent, name: String, path: String, meta: Meta) {
        let Meta { stat, cloud, .. } = meta;
        self.out.seen.insert(b.id.clone(), Seen { path: path.clone(), stat: stat.clone() });
        if b.stat.same_times(&stat) && (!self.opt.verify || cloud.online) {
            self.tend(&b.id, &cloud);
            if b.stat.file_id != stat.file_id {
                self.out.restat.push(Base { stat, ..b });
            }
            return;
        }
        self.read.push(ToRead { parent, name, path, stat, cloud, known: Some(b) });
    }

    fn tend(&mut self, id: &EntryId, cloud: &Cloud) {
        if self.fs.on_demand() && !cloud.is_settled() {
            self.out.tend.push(id.clone());
        }
    }

    /// Files whose mark says what is in them. Freeing space and downloading change a file's times and nothing
    /// else, and reading would download. Returns the ones that have to be read.
    fn trust_marks(&mut self, list: Vec<ToRead>) -> Result<Vec<ToRead>> {
        let mut rest = Vec::new();
        for mut f in list {
            if !f.cloud.marked || (self.opt.verify && !f.cloud.online) {
                rest.push(f);
                continue;
            }
            let (stat, hash) = match self.fs.stands_for(&f.path) {
                Ok(Some(s)) => s,
                Ok(None) if f.cloud.online => {
                    self.again(&f.parent);
                    self.out.incomplete.push(f.path.clone());
                    self.out.unsettled.push(f.path);
                    continue;
                }
                Ok(None) => {
                    rest.push(f);
                    continue;
                }
                Err(e) => {
                    self.again(&f.parent);
                    if e.kind() != io::ErrorKind::NotFound {
                        self.issue(Issue::from_io(&f.path, &e));
                    }
                    continue;
                }
            };
            if let Some(b) = f.known.as_ref().filter(|b| b.content == Some(hash) && b.stat.size == stat.size)
            {
                if let Some(s) = self.out.seen.get_mut(&b.id) {
                    s.stat = stat.clone();
                }
                if b.stat != stat {
                    self.out.restat.push(Base { stat, ..b.clone() });
                }
                let id = b.id.clone();
                self.tend(&id, &f.cloud);
                continue;
            }
            match self.st.content(&hash)? {
                // Made shorter or longer. The rest has to come here before anything can be said about it.
                Some(c) if c.size != stat.size && f.cloud.online => {
                    self.again(&f.parent);
                    self.out.incomplete.push(f.path.clone());
                    self.out.unsettled.push(f.path);
                }
                Some(c) if c.size == stat.size => {
                    if let Some(s) = f.known.as_ref().and_then(|b| self.out.seen.get_mut(&b.id)) {
                        s.stat = stat.clone();
                    }
                    f.stat = stat;
                    self.have_content(f, c)?;
                }
                None if f.cloud.online && !f.known.as_ref().map_or(Ok(false), |b| self.stands(b))? => {
                    self.out.stale.push(f.path)
                }
                None if f.cloud.online => {
                    let why = "The file is online only, and the server does not have it any more";
                    self.issue(Issue::new("cloud_only", &f.path, why));
                }
                _ => rest.push(f),
            }
        }
        Ok(rest)
    }

    /// Finds the entry that each unexpected file belongs to.
    fn match_files(&mut self) -> Result<()> {
        // 1. The same file at another path.
        let mut rest = Vec::new();
        for o in std::mem::take(&mut self.odd) {
            match self.by_identity(&o.meta.stat, Kind::File)? {
                Some(b) => {
                    self.bound.insert(b.id.clone());
                    self.out.moved.push(Moved {
                        id: b.id.clone(),
                        parent: o.parent.clone(),
                        name: o.name.clone(),
                    });
                    self.check_file(b, o.parent, o.name, o.path, o.meta);
                }
                None => rest.push(o),
            }
        }
        // 2. A new file where an entry was, as editors make when saving.
        let mut unknown = Vec::new();
        for o in rest {
            match o.here {
                Some(b) if self.bound.insert(b.id.clone()) => {
                    self.check_file(b, o.parent, o.name, o.path, o.meta)
                }
                _ => unknown.push(Odd { here: None, ..o }),
            }
        }
        // 3. A file that went from one place and turned up in another with the same times.
        let mut lost: HashMap<(String, u64, i64, i64), Base> = HashMap::new();
        for b in self.lost_files()? {
            match lost.entry((b.name.clone(), b.stat.size, b.stat.mtime_ns, b.stat.change_ns)) {
                hash_map::Entry::Vacant(e) => drop(e.insert(b)),
                hash_map::Entry::Occupied(mut e) if self.stands(&b)? => drop(e.insert(b)),
                hash_map::Entry::Occupied(_) => {}
            }
        }
        for o in unknown {
            let s = &o.meta.stat;
            let key = (o.name.clone(), s.size, s.mtime_ns, s.change_ns);
            if s.size > 0
                && let Some(b) = lost.remove(&key)
            {
                self.bound.insert(b.id.clone());
                self.out.moved.push(Moved {
                    id: b.id.clone(),
                    parent: o.parent.clone(),
                    name: o.name.clone(),
                });
                self.check_file(b, o.parent, o.name, o.path, o.meta);
            } else {
                self.read.push(ToRead {
                    parent: o.parent,
                    name: o.name,
                    path: o.path,
                    stat: o.meta.stat,
                    cloud: o.meta.cloud,
                    known: None,
                });
            }
        }
        Ok(())
    }

    /// Everything that is no longer where `base` has it, and was not found elsewhere.
    fn lost(&self) -> Result<Vec<Base>> {
        let mut all = Vec::new();
        let mut todo: Vec<Base> = self.missing.clone();
        let mut done = HashSet::new();
        while let Some(b) = todo.pop() {
            if self.bound.contains(&b.id) || !done.insert(b.id.clone()) {
                continue;
            }
            if b.kind.is_dir() {
                todo.extend(self.st.base_children(Some(&b.id))?);
            }
            all.push(b);
        }
        Ok(all)
    }
    fn lost_files(&self) -> Result<Vec<Base>> {
        if self.missing.is_empty() {
            return Ok(Vec::new());
        }
        Ok(self.lost()?.into_iter().filter(|b| b.kind == Kind::File).collect())
    }

    /// Reads files, several at once. Returns whether there was time for all.
    fn read_files(&mut self) -> Result<bool> {
        let list = std::mem::take(&mut self.read);
        let list = self.trust_marks(list)?;
        let (fs, opt) = (self.fs, self.opt);
        // A file dated in the future would never settle, so only the past counts.
        let quiet = |s: &Stat| {
            let last = (s.mtime_ns.max(s.change_ns) / 1_000_000).min(opt.now_ms);
            let recent = [s.mtime_ns, s.change_ns].iter().any(|t| {
                let ms = t / 1_000_000;
                ms <= opt.now_ms && opt.now_ms - ms < opt.settle_ms
            });
            !(recent && opt.now_ms - last < opt.settle_ms)
        };
        let start = Instant::now();
        let next = AtomicUsize::new(0);
        // How the file looked, and what was in it unless it turned out to be unchanged.
        type Read = io::Result<(Stat, Option<Content>)>;
        let results: Vec<Mutex<Option<Read>>> = list.iter().map(|_| Mutex::new(None)).collect();
        let read = |f: &ToRead| {
            // Windows lists sizes and times that can be out of date. Asking the file itself is certain.
            let now = fs.stat(&f.path)?.ok_or(io::ErrorKind::NotFound)?.stat;
            if !opt.verify && f.known.as_ref().is_some_and(|b| b.stat.unchanged(&now)) {
                return Ok((now, None));
            }
            if !quiet(&now) {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let c = fs.read(&f.path)?;
            match fs.stat(&f.path)? {
                Some(m) if m.stat.same_times(&now) && c.size == now.size => Ok((now, Some(c))),
                _ => Err(io::ErrorKind::WouldBlock.into()),
            }
        };
        let work = || {
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= list.len() || (i > 0 && start.elapsed() > opt.budget) {
                    return;
                }
                *results[i].lock().expect("not poisoned") = Some(read(&list[i]));
            }
        };
        let workers = fs.readers().min(list.len()).max(1);
        if workers == 1 {
            work();
        } else {
            std::thread::scope(|s| (0..workers).for_each(|_| drop(s.spawn(work))));
        }
        let mut complete = true;
        for (mut f, r) in list.into_iter().zip(results) {
            match r.into_inner().expect("not poisoned") {
                None => {
                    complete = false;
                    self.again(&f.parent);
                }
                Some(Ok((stat, c))) => {
                    if let Some(s) = f.known.as_ref().and_then(|b| self.out.seen.get_mut(&b.id)) {
                        s.stat = stat.clone();
                    }
                    f.stat = stat;
                    if let Some(c) = c {
                        self.have_content(f, c)?;
                    }
                }
                Some(Err(e)) => {
                    self.again(&f.parent);
                    match e.kind() {
                        io::ErrorKind::WouldBlock => self.out.unsettled.push(f.path),
                        io::ErrorKind::NotFound => {}
                        _ => self.issue(Issue::from_io(&f.path, &e)),
                    }
                }
            }
        }
        Ok(complete)
    }

    fn have_content(&mut self, f: ToRead, c: Content) -> Result<()> {
        let data = Data::new(&c, f.stat.mtime_ns.div_euclid(1_000_000));
        let Some(b) = f.known else {
            let id = id::new("ent_", self.opt.now_ms);
            self.out.seen.insert(id.clone(), Seen { path: f.path, stat: f.stat });
            self.out.new.push(New { id, parent: f.parent, name: f.name, kind: Kind::File, data: Some(data) });
            return Ok(());
        };
        if b.content == Some(c.hash) {
            if self.opt.verify {
                self.out.verified.push(b.id.clone());
            }
            if b.stat != f.stat {
                self.out.restat.push(Base { stat: f.stat, ..b });
            }
        } else if b.stat.unchanged(&f.stat) && b.stat.change_ns != 0 {
            self.out.damaged.push(b.id);
        } else {
            self.out.modified.push(Modified { id: b.id, base: b.content.expect("a file has content"), data });
        }
        Ok(())
    }

    fn finish(mut self, complete: bool) -> Result<Diff> {
        let lost = self.lost()?;
        if !complete {
            // Something that seems gone may be among what was not looked at yet.
            for b in self.missing.clone() {
                if !self.bound.contains(&b.id) {
                    self.again(&b.parent);
                }
            }
            return Ok(self.out);
        }
        // 4. A new file with the same content as one that went is that file, moved.
        let mut by_content: HashMap<Hash, Vec<Base>> = HashMap::new();
        for b in &lost {
            if let Some(c) = b.content
                && b.stat.size > 0
            {
                by_content.entry(c).or_default().push(b.clone());
            }
        }
        for v in by_content.values_mut().filter(|v| v.len() > 1) {
            // Taken from the end, so those that stand come last.
            let mut stand = Vec::new();
            for b in std::mem::take(v) {
                if self.stands(&b)? { stand.push(b) } else { v.push(b) }
            }
            v.append(&mut stand);
        }
        if !by_content.is_empty() {
            let mut still_new = Vec::new();
            for n in std::mem::take(&mut self.out.new) {
                let hash = n.data.as_ref().map(|d| d.content_hash);
                match hash.and_then(|h| by_content.get_mut(&h)).and_then(|v| v.pop()) {
                    Some(b) => {
                        let seen = self.out.seen.remove(&n.id).expect("every new file was seen");
                        self.out.restat.push(Base { stat: seen.stat.clone(), ..b.clone() });
                        self.out.seen.insert(b.id.clone(), seen);
                        self.bound.insert(b.id.clone());
                        self.out.moved.push(Moved { id: b.id, parent: n.parent, name: n.name });
                    }
                    None => still_new.push(n),
                }
            }
            self.out.new = still_new;
        }
        self.out.gone = lost.into_iter().map(|b| b.id).filter(|id| !self.bound.contains(id)).collect();
        Ok(self.out)
    }
}
