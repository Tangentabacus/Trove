//! Brings the disk to the state of the index without ever overwriting an edit (docs/protocol.md §7.4).

use crate::{
    Issue, Result,
    fs::{FileKind, Fs, STAGING, Stat, aside, hash_of, join, split},
    scan::Marks,
    state::{Base, Parent, Remote, State},
};
use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    io,
};
use trove_core::{hash::Hash, id::EntryId, name, proto::Kind};

/// Where the bytes for a file come from. Paths are inside the folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// Finished in staging and wanted by nothing else, so it can be moved.
    Take(String),
    /// A file that has to stay. The stat is checked after copying.
    Copy(String, Option<Stat>),
}

/// The answer to a wish for a content.
pub enum Get {
    Here(Source),
    /// It has to be fetched first.
    Missing,
    /// There was enough to do in this round.
    Later,
}

#[derive(Clone, Debug)]
pub struct From {
    pub path: String,
    pub base: Base,
}

#[derive(Clone, Debug)]
pub struct To {
    pub path: String,
    pub parent: Parent,
    pub name: String,
    pub content: Option<Hash>,
    pub mtime: i64,
}

#[derive(Clone, Debug)]
pub struct Action {
    pub id: EntryId,
    pub kind: Kind,
    pub from: Option<From>,
    pub to: Option<To>,
    pub source: Option<Source>,
}

#[derive(Default)]
pub struct Selection {
    pub actions: Vec<Action>,
    /// Entries where disk and index already agree.
    pub settled: Vec<EntryId>,
    /// Entries that `base` has at no place that exists. Forgotten, they arrive again.
    pub forget: Vec<EntryId>,
    /// Directories where the disk is not as expected.
    pub look: Marks,
    /// Directories that could go, if there were not something in them that `base` does not know. With their path.
    pub leftover: Vec<(EntryId, String)>,
    /// Contents that are not here yet.
    pub wanted: Vec<(EntryId, Hash)>,
    /// Entries whose name this computer cannot store, with their path as far as it is known.
    pub unstorable: Vec<(EntryId, String)>,
}

/// Chooses what can be done now. Whatever is left out is handled by a later round.
pub fn select<F: Fs, S: State>(
    fs: &F,
    st: &S,
    pending: impl IntoIterator<Item = EntryId>,
    mut source: impl FnMut(&Remote, Option<&From>, &Hash) -> Result<Get>,
) -> Result<Selection> {
    let mut sel = Selection::default();
    let mut cand: HashMap<EntryId, (Remote, Option<From>, Option<Source>)> = HashMap::new();
    for id in pending {
        let (r, b) = (st.remote(&id)?, st.base(&id)?);
        let Some(mut r) = r else {
            sel.settled.push(id);
            continue;
        };
        // What this device leaves out is as good as deleted, on this disk.
        r.deleted = r.deleted || st.hidden(&id)?;
        let from = match b {
            None if r.deleted => {
                sel.settled.push(id);
                continue;
            }
            None => None,
            Some(b) if r.matches(&b) => {
                // In a directory that `base` does not know, it is at no place at all.
                let there = st.base_path(Some(&id))?.is_some();
                if there { &mut sel.settled } else { &mut sel.forget }.push(id);
                continue;
            }
            Some(b) => {
                let Some(path) = st.base_path(Some(&id))? else {
                    sel.forget.push(id);
                    continue;
                };
                let clean = match fs.stat(&path) {
                    Ok(Some(m)) if is_clean(&b, m.kind, &m.stat) => Some(path),
                    _ => None,
                };
                let Some(path) = clean else {
                    sel.look.dirs.insert(b.parent);
                    continue;
                };
                Some(From { path, base: b })
            }
        };
        if !r.deleted && !fs.storable(&r.name) {
            let dir = st.base_path(r.parent.as_deref())?.unwrap_or_default();
            sel.unstorable.push((id, join(&dir, &r.name)));
            continue;
        }
        let mut src = None;
        if !r.deleted
            && let Some(c) = r.content
            && from.as_ref().is_none_or(|f| f.base.content != Some(c))
        {
            match source(&r, from.as_ref(), &c)? {
                Get::Here(s) => src = Some(s),
                Get::Later => continue,
                Get::Missing => {
                    sel.wanted.push((id, c));
                    continue;
                }
            }
        }
        cand.insert(id, (r, from, src));
    }

    let mut names: HashMap<EntryId, HashMap<String, String>> = HashMap::new();
    let mut top_names: Option<HashMap<String, String>> = None;
    let mut checked = HashSet::new();
    // Whether the parents that stay where they are, are there.
    let mut dirs: HashMap<EntryId, bool> = HashMap::new();
    loop {
        let mut bad = Vec::new();
        for (id, (r, from, _)) in &cand {
            if r.deleted {
                // Everything in it has to leave as well, and nothing may arrive.
                let from = from.as_ref().expect("only entries on disk are deleted");
                if from.base.kind == Kind::Dir {
                    let stays = |c: &Base| match cand.get(&c.id) {
                        Some((r, ..)) => !r.deleted && r.parent.as_ref() == Some(id),
                        None => true,
                    };
                    let kids = st.base_children(Some(id))?;
                    if kids.iter().any(stays) {
                        bad.push(id.clone());
                    } else if !checked.contains(id) {
                        // Something that does not sync keeps it alive too.
                        let names = fs.names(&from.path).unwrap_or_default();
                        if names.iter().any(|n| !name::ignored(n) && !kids.iter().any(|k| k.name == *n)) {
                            sel.look.dirs.insert(Some(id.clone()));
                            bad.push(id.clone());
                            sel.leftover.push((id.clone(), from.path.clone()));
                        }
                        checked.insert(id.clone());
                    }
                }
                continue;
            }
            // The parent has to be on this disk, now or after this round.
            if let Some(p) = &r.parent {
                let there = match (cand.get(p), dirs.get(p)) {
                    (Some((pr, ..)), _) => !pr.deleted,
                    (None, Some(known)) => *known,
                    (None, None) => {
                        // `base` can be behind the disk. Another directory may be about to take the place.
                        let there = match (st.base(p)?, st.base_path(Some(p))?) {
                            (Some(b), Some(path)) => {
                                let there = is_dir_at(fs, &path);
                                if !there {
                                    sel.look.dirs.insert(b.parent);
                                }
                                there
                            }
                            (Some(_), None) => {
                                sel.forget.push(p.clone());
                                false
                            }
                            (None, _) => false,
                        };
                        dirs.insert(p.clone(), there);
                        there
                    }
                };
                if !there {
                    bad.push(id.clone());
                    continue;
                }
            }
            // The name has to be free. What `base` does not know about counts too.
            let key = name::key(&r.name);
            let own =
                from.as_ref().is_some_and(|f| f.base.parent == r.parent && name::key(&f.base.name) == key);
            if !own {
                let known = st.base_child(r.parent.as_deref(), &key)?;
                let free = match &known {
                    Some(b) => cand.contains_key(&b.id),
                    None => {
                        let list = match &r.parent {
                            None => &mut *top_names.get_or_insert(name_keys(fs, Some(""))),
                            Some(p) => match names.get_mut(p) {
                                Some(l) => l,
                                None => {
                                    let path = st.base_path(Some(p))?;
                                    names.entry(p.clone()).or_insert(name_keys(fs, path.as_deref()))
                                }
                            },
                        };
                        let taken = list.contains_key(&key);
                        if taken {
                            sel.look.dirs.insert(r.parent.clone());
                        }
                        !taken
                    }
                };
                if !free {
                    bad.push(id.clone());
                    continue;
                }
            }
            // It must not end up inside itself.
            let (mut next, mut steps) = (r.parent.clone(), 0);
            while let Some(p) = next {
                if p == *id || steps > name::MAX_DEPTH * 4 {
                    bad.push(id.clone());
                    break;
                }
                steps += 1;
                next = match cand.get(&p) {
                    Some((pr, ..)) => pr.parent.clone(),
                    None => st.base(&p)?.and_then(|b| b.parent),
                };
            }
        }
        if bad.is_empty() {
            // What was heard from the server so far can have one name twice, when the news that one of them was
            // renamed is still to come. A disk that tells upper from lower case would take both.
            let mut slots: HashMap<(&Parent, String), (bool, &EntryId)> = HashMap::new();
            for (id, (r, from, _)) in cand.iter().filter(|(_, (r, ..))| !r.deleted) {
                let key = name::key(&r.name);
                let new =
                    from.as_ref().is_none_or(|f| f.base.parent != r.parent || name::key(&f.base.name) != key);
                match slots.entry((&r.parent, key)) {
                    Entry::Vacant(e) => drop(e.insert((new, id))),
                    // One that has the name already keeps it.
                    Entry::Occupied(mut e) => {
                        let (first, second) = ((new, id).min(*e.get()), (new, id).max(*e.get()));
                        e.insert(first);
                        bad.push(second.1.clone());
                    }
                }
            }
        }
        if bad.is_empty() {
            break;
        }
        for id in bad {
            cand.remove(&id);
        }
    }

    // Final paths, now that it is certain what happens.
    let mut memo: HashMap<EntryId, String> = HashMap::new();
    let mut ids: Vec<EntryId> = cand.keys().cloned().collect();
    ids.sort();
    let mut taken = HashSet::new();
    for id in ids {
        let (r, from, mut src) = cand[&id].clone();
        let to = if r.deleted {
            None
        } else {
            let dir = future_path(st, &cand, &mut memo, &r.parent)?;
            Some(To {
                path: join(&dir, &r.name),
                parent: r.parent.clone(),
                name: r.name.clone(),
                content: r.content,
                mtime: r.mtime,
            })
        };
        if let Some(Source::Take(p)) = &src
            && !taken.insert(p.clone())
        {
            src = Some(Source::Copy(p.clone(), None));
        }
        sel.actions.push(Action { id, kind: r.kind, from, to, source: src });
    }
    Ok(sel)
}

fn is_clean(b: &Base, kind: FileKind, now: &Stat) -> bool {
    match b.kind {
        Kind::Dir => kind == FileKind::Dir,
        Kind::File => kind == FileKind::File && now.unchanged(&b.stat),
    }
}

fn name_keys<F: Fs>(fs: &F, dir: Option<&str>) -> HashMap<String, String> {
    let names = dir.and_then(|d| fs.names(d).ok()).unwrap_or_default();
    names.into_iter().map(|n| (name::key(&n), n)).collect()
}

type Candidates = HashMap<EntryId, (Remote, Option<From>, Option<Source>)>;

fn future_path<S: State>(
    st: &S,
    cand: &Candidates,
    memo: &mut HashMap<EntryId, String>,
    dir: &Parent,
) -> Result<String> {
    let mut chain = Vec::new();
    let mut next = dir.clone();
    let mut path = String::new();
    while let Some(id) = next {
        if let Some(p) = memo.get(&id) {
            path = p.clone();
            break;
        }
        let (parent, name) = match cand.get(&id) {
            Some((r, ..)) => (r.parent.clone(), r.name.clone()),
            None => st.base(&id)?.map(|b| (b.parent, b.name)).ok_or("a parent is missing")?,
        };
        chain.push((id, name));
        next = parent;
    }
    for (id, name) in chain.into_iter().rev() {
        path = join(&path, &name);
        memo.insert(id, path.clone());
    }
    Ok(path)
}

/// A file that is no longer in the tree, waiting in staging for a decision.
#[derive(Clone, Debug)]
pub struct Retired {
    pub path: String,
    pub content: Hash,
}

pub struct Outcome {
    pub action: Action,
    /// `Ok(None)` means the entry is gone from disk.
    pub result: std::result::Result<Option<Base>, Issue>,
    pub retired: Option<Retired>,
    /// It failed, and could not go back to exactly where it was. This is where `base` has to look for it.
    pub strayed: Option<Base>,
}

/// Where directories went during a round, by their old path. `None` while one is on its way, or gone.
#[derive(Default)]
struct Travels(HashMap<String, Option<String>>);

impl Travels {
    /// Where something with this old path belongs now, going by the directories above it.
    fn follow(&self, old: &str) -> Option<String> {
        let above = old.char_indices().rev().filter(|(_, c)| *c == '/').map(|(i, _)| i);
        for i in above {
            if let Some(now) = self.0.get(&old[..i]) {
                return now.as_ref().map(|p| format!("{p}{}", &old[i..]));
            }
        }
        Some(old.into())
    }
}

/// Carries out the actions. One that fails leaves its file where it was, and the others continue.
pub fn execute<F: Fs>(fs: &F, mut actions: Vec<Action>) -> Vec<Outcome> {
    let depth = |p: &str| p.matches('/').count();
    let mut failed: HashMap<EntryId, Issue> = HashMap::new();
    let mut retired: HashMap<EntryId, Retired> = HashMap::new();
    let mut dirty: HashSet<String> = HashSet::new();
    let copy_path = |id: &str| format!("{STAGING}/copy-{id}");

    // Copies first, while every file is still where it was.
    for a in &actions {
        if let Some(Source::Copy(from, stat)) = &a.source {
            let to = copy_path(&a.id);
            let _ = fs.remove(&to);
            let done = copy(fs, from, stat.as_ref(), &to);
            if let Err(e) = done {
                failed.insert(a.id.clone(), Issue::from_io(from, &e));
            }
        }
    }

    // Move aside everything that moves or goes, innermost first.
    let mut travels = Travels::default();
    let moves = |a: &Action| {
        let from = a.from.as_ref()?;
        let stays = a.to.as_ref().is_some_and(|t| t.parent == from.base.parent && t.name == from.base.name);
        (!stays).then(|| from.clone())
    };
    actions.sort_by_key(|a| std::cmp::Reverse(a.from.as_ref().map_or(0, |f| depth(&f.path))));
    for a in &actions {
        let Some(from) = moves(a) else { continue };
        if failed.contains_key(&a.id) {
            continue;
        }
        let spot = aside(&a.id);
        let done = (|| {
            check(fs, &from)?;
            if a.to.is_none() && from.base.kind == Kind::Dir {
                for n in fs.names(&from.path)? {
                    if name::ignored(&n) {
                        fs.remove(&join(&from.path, &n))?;
                    }
                }
                return fs.rmdir(&from.path);
            }
            fs.rename(&from.path, &spot)?;
            if from.base.kind == Kind::File {
                let now = fs.stat(&spot)?;
                if !now.is_some_and(|m| {
                    (m.stat.size, m.stat.mtime_ns) == (from.base.stat.size, from.base.stat.mtime_ns)
                }) {
                    fs.rename(&spot, &from.path)?;
                    return Err(changed());
                }
                if a.to.is_none() {
                    let content = from.base.content.expect("a file has content");
                    retired.insert(a.id.clone(), Retired { path: spot.clone(), content });
                }
            }
            Ok(())
        })();
        match done {
            Ok(()) => {
                dirty.insert(split(&from.path).0.into());
                if a.kind == Kind::Dir {
                    travels.0.insert(from.path.clone(), None);
                }
            }
            Err(e) => {
                failed.insert(a.id.clone(), Issue::from_io(&from.path, &e));
            }
        }
    }

    // What did not move keeps its name, wherever the directory around it goes.
    let stuck: Vec<String> = actions
        .iter()
        .filter(|a| failed.contains_key(&a.id))
        .filter_map(|a| Some(a.from.as_ref()?.path.clone()))
        .collect();
    let mut held: HashSet<(String, String)> = HashSet::new();

    // Directories that did not get to where they should be. Whatever belongs inside must not end up in
    // something else that has the name.
    let mut absent: HashSet<String> = actions
        .iter()
        .filter(|a| a.kind == Kind::Dir && failed.contains_key(&a.id))
        .filter_map(|a| a.to.as_ref().map(|t| t.path.clone()))
        .collect();
    let within = |absent: &HashSet<String>, path: &str| {
        path.char_indices().any(|(i, c)| c == '/' && absent.contains(&path[..i]))
    };

    // Then place everything, parents first.
    actions.sort_by_key(|a| a.to.as_ref().map_or(0, |t| depth(&t.path)));
    let mut placed: HashMap<EntryId, Base> = HashMap::new();
    let mut strayed: HashMap<EntryId, Base> = HashMap::new();
    let mut later = Vec::new();
    for a in &actions {
        let Some(to) = &a.to else { continue };
        if failed.contains_key(&a.id) {
            continue;
        }
        let mine = slot(&to.path);
        let taken =
            held.contains(&mine) || stuck.iter().any(|p| travels.follow(p).is_some_and(|p| slot(&p) == mine));
        let placing = if taken {
            Err(io::ErrorKind::AlreadyExists.into())
        } else if within(&absent, &to.path) {
            Err(io::Error::other("Its directory is not there yet"))
        } else {
            place(fs, a, to, moves(a).is_some(), &copy_path(&a.id), &mut retired)
        };
        match placing {
            Ok(b) => {
                dirty.insert(split(&to.path).0.into());
                if let (Kind::Dir, Some(from)) = (a.kind, moves(a)) {
                    travels.0.insert(from.path, Some(to.path.clone()));
                }
                placed.insert(a.id.clone(), b);
            }
            Err(e) => {
                failed.insert(a.id.clone(), Issue::from_io(&to.path, &e));
                if a.kind == Kind::Dir {
                    absent.insert(to.path.clone());
                }
                if let Some(from) = moves(a) {
                    match travels.follow(&from.path) {
                        Some(home) => {
                            held.extend(back(fs, from, &home, &mut travels, &mut strayed).map(|p| slot(&p)))
                        }
                        None => later.push(from),
                    }
                }
            }
        }
    }
    // The directory these were in was on its way itself. Outer ones first.
    later.sort_by_key(|f| depth(&f.path));
    for from in later {
        let home = travels.follow(&from.path).unwrap_or_else(|| from.base.name.clone());
        back(fs, from, &home, &mut travels, &mut strayed);
    }
    for d in dirty {
        // A directory that has gone since was removed on purpose.
        if let Err(e) = fs.sync_dir(&d)
            && e.kind() != io::ErrorKind::NotFound
        {
            for a in &actions {
                if a.to.as_ref().is_some_and(|t| split(&t.path).0 == d) {
                    failed.insert(a.id.clone(), Issue::from_io(&d, &e));
                }
            }
        }
    }
    actions
        .into_iter()
        .map(|action| {
            let _ =
                matches!(action.source, Some(Source::Copy(..))).then(|| fs.remove(&copy_path(&action.id)));
            let retired = retired.remove(&action.id);
            let result = match failed.remove(&action.id) {
                Some(i) => Err(i),
                None => Ok(placed.remove(&action.id)),
            };
            let strayed = strayed.remove(&action.id);
            Outcome { action, result, retired, strayed }
        })
        .collect()
}

/// Puts back what could not be placed, and notes where it is now.
fn back<F: Fs>(
    fs: &F,
    from: From,
    home: &str,
    travels: &mut Travels,
    strayed: &mut HashMap<EntryId, Base>,
) -> Option<String> {
    let at = put_back(fs, &aside(&from.base.id), home)?;
    let (dir, n) = split(&at);
    // Only the top is ever used in place of the directory it was in.
    let parent = if dir == split(home).0 && travels.follow(&from.path).is_some() {
        from.base.parent.clone()
    } else {
        None
    };
    // Its change time is new, though nothing else is. Without noting that, it would look edited.
    let stat = match fs.stat(&at) {
        Ok(Some(m)) if (m.stat.size, m.stat.mtime_ns) == (from.base.stat.size, from.base.stat.mtime_ns) => {
            m.stat
        }
        _ => from.base.stat.clone(),
    };
    strayed.insert(from.base.id.clone(), Base { parent, name: n.into(), stat, ..from.base.clone() });
    if from.base.kind == Kind::Dir {
        travels.0.insert(from.path, Some(at.clone()));
    }
    Some(at)
}

/// Copies a file, and fails if it is not what `stat` says, before or after.
pub fn copy<F: Fs>(fs: &F, from: &str, stat: Option<&Stat>, to: &str) -> io::Result<()> {
    fs.copy(from, to)?;
    match (stat, fs.stat(from)?) {
        (None, Some(_)) => Ok(()),
        (Some(s), Some(m)) if m.stat.same_times(s) => Ok(()),
        _ => {
            fs.remove(to)?;
            Err(io::Error::other("The source changed while it was copied"))
        }
    }
}

fn changed() -> io::Error {
    io::Error::new(io::ErrorKind::ResourceBusy, "The file changed at the last moment")
}

fn check<F: Fs>(fs: &F, from: &From) -> io::Result<()> {
    match fs.stat(&from.path)? {
        Some(m) if is_clean(&from.base, m.kind, &m.stat) => Ok(()),
        _ => Err(changed()),
    }
}

fn place<F: Fs>(
    fs: &F,
    a: &Action,
    to: &To,
    was_moved: bool,
    copy: &str,
    retired: &mut HashMap<EntryId, Retired>,
) -> io::Result<Base> {
    let spot = aside(&a.id);
    let dir = split(&to.path).0;
    let base = |stat: Stat| Base {
        id: a.id.clone(),
        parent: to.parent.clone(),
        name: to.name.clone(),
        kind: a.kind,
        content: to.content,
        stat,
    };
    if a.kind == Kind::Dir {
        if was_moved {
            fs.rename(&spot, &to.path)?;
        } else {
            fs.mkdir(&to.path)?;
        }
        let m = fs.stat(&to.path)?.ok_or(io::ErrorKind::NotFound)?;
        return Ok(base(Stat { file_id: m.stat.file_id, ..Stat::default() }));
    }
    let incoming = match &a.source {
        None => {
            fs.rename(&spot, &to.path)?;
            let m = fs.stat(&to.path)?.ok_or(io::ErrorKind::NotFound)?;
            return Ok(base(m.stat));
        }
        Some(Source::Take(p)) => p.as_str(),
        Some(Source::Copy(..)) => copy,
    };
    let old = a.from.as_ref();
    let like = old.map(|o| if was_moved { spot.as_str() } else { o.path.as_str() });
    fs.prepare(incoming, to.mtime, dir, like.map(|l| if was_moved { l } else { &to.path }))?;
    if let Some(old) = old
        && !was_moved
    {
        // The directory may have moved, but the file is still in it under the same name.
        check(fs, &From { path: to.path.clone(), base: old.base.clone() })?;
        fs.rename(&to.path, &spot)?;
    }
    let undo = |e: io::Error| {
        if old.is_some() && !was_moved {
            put_back(fs, &spot, &to.path);
        }
        e
    };
    if let Some(old) = old {
        let now = fs.stat(&spot).map_err(undo)?;
        if !now
            .is_some_and(|m| (m.stat.size, m.stat.mtime_ns) == (old.base.stat.size, old.base.stat.mtime_ns))
        {
            return Err(undo(changed()));
        }
    }
    fs.rename(incoming, &to.path).map_err(undo)?;
    if let Some(old) = old {
        let content = old.base.content.expect("a file has content");
        retired.insert(a.id.clone(), Retired { path: spot, content });
    }
    let m = fs.stat(&to.path)?.ok_or(io::ErrorKind::NotFound)?;
    Ok(base(m.stat))
}

/// A place in a directory, where names that differ only in case are the same.
fn slot(path: &str) -> (String, String) {
    let (dir, n) = split(path);
    (dir.into(), name::key(n))
}

fn is_dir_at<F: Fs>(fs: &F, path: &str) -> bool {
    path.is_empty() || matches!(fs.stat(path), Ok(Some(m)) if m.kind == FileKind::Dir)
}

/// Returns a file to where it was, or beside it if something else is there now. Says where it is.
pub fn put_back<F: Fs>(fs: &F, spot: &str, to: &str) -> Option<String> {
    let is_dir = matches!(fs.stat(spot), Ok(Some(m)) if m.kind == FileKind::Dir);
    let (dir, n) = split(to);
    let dir = if is_dir_at(fs, dir) { dir } else { "" };
    let there: HashSet<String> = fs.names(dir).ok()?.iter().map(|n| name::key(n)).collect();
    let attempt = |n: &str| -> io::Result<bool> {
        if there.contains(&name::key(n)) {
            return Ok(true);
        }
        match fs.rename(spot, &join(dir, n)) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(true),
            r => r.map(|()| false),
        }
    };
    let n = if attempt(n).ok()? { name::free_conflict(n, is_dir, attempt).ok()? } else { n.into() };
    Some(join(dir, &n))
}

/// After a crash, puts back or retires whatever was left in staging. Call before the first scan.
///
/// `known` says whether a content is accounted for elsewhere, and takes the file if so. Its last argument is
/// whether the round was written down, so that only taking the file was left to do. The entries
/// returned must be forgotten in `base`: their file was in between two places, and forgetting makes it
/// arrive again, where a missing file would look like a deletion.
pub fn recover<F: Fs, S: State>(
    fs: &F,
    st: &S,
    mut known: impl FnMut(&str, &str, &Hash, bool) -> Result<bool>,
) -> Result<Vec<EntryId>> {
    let mut asides = Vec::new();
    for n in fs.names(STAGING)? {
        let path = join(STAGING, &n);
        if n.starts_with("copy-") || n.starts_with("new-") {
            fs.remove(&path)?;
        } else if let Some(name) = n.strip_prefix("merge-") {
            put_back(fs, &path, name);
        } else if let Some(id) = n.strip_prefix("aside-") {
            asides.push((id.to_string(), path));
        }
    }
    // Returning a directory can make room for what belongs in it.
    loop {
        let before = asides.len();
        let mut left = Vec::new();
        for (id, path) in asides {
            let home = st.base_path(Some(&id))?;
            let vacant = |h: &String| matches!(fs.stat(h), Ok(None)) && is_dir_at(fs, split(h).0);
            if home.filter(vacant).and_then(|h| put_back(fs, &path, &h)).is_none() {
                left.push((id, path));
            }
        }
        asides = left;
        if asides.len() == before {
            break;
        }
    }
    let mut forget = Vec::new();
    for (id, path) in asides {
        let name = st.base(&id)?.map_or_else(|| format!("recovered-{id}"), |b| b.name);
        let is_file = matches!(fs.stat(&path)?, Some(m) if m.kind == FileKind::File);
        // The file that took its place is the one that `base` has.
        let done = match (st.base(&id)?, st.base_path(Some(&id))?) {
            (Some(b), Some(p)) => matches!(fs.stat(&p), Ok(Some(m)) if is_clean(&b, m.kind, &m.stat)),
            _ => false,
        };
        if is_file && done {
            known(&id, &path, &hash_of(fs, &path)?, true)?;
        } else if is_file && known(&id, &path, &hash_of(fs, &path)?, false)? {
            forget.push(id);
        } else {
            put_back(fs, &path, &name);
        }
    }
    Ok(forget)
}
