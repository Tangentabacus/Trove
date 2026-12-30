//! Puts a folder, or a directory in it, back to how it was at an earlier moment (docs/storage.md §5).
//!
//! The `change` table says what every entry was like after each of its changes, so the past needs no records
//! of its own. The bytes come from old versions, and going back is a change like any other: it syncs to every
//! device, and what is replaced becomes an old version too.

use crate::{
    db::Tx,
    error::{ApiError, Code, Result},
    event::Event,
    files::{entry_of, folder_of},
    index::{self, Commit, Entry, available, hash_col, live_at},
    ops::Call,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use trove_core::{
    hash::Hash,
    id::EntryId,
    name::{self, TEMP_PREFIX},
    proto::{Data, Kind},
    time,
};

/// What an entry was like.
#[derive(Clone, Debug)]
struct Then {
    parent: Option<EntryId>,
    name: String,
    content: Option<Hash>,
    at: i64,
}

/// The state of an entry after change number `seq`. `None` if it was deleted, or not there yet.
fn then(c: &Connection, id: &str, seq: i64) -> Result<Option<Then>> {
    let mut q = c.prepare_cached(
        "SELECT kind, parent_id, name, content_hash, at FROM change WHERE entry_id=?1 AND seq<=?2 ORDER BY seq DESC LIMIT 1",
    )?;
    let row = q.query_row(params![id, seq], |r| {
        let t = Then { parent: r.get(1)?, name: r.get(2)?, content: hash_col(r, 3)?, at: r.get(4)? };
        Ok((r.get_ref(0)?.as_str()? != "delete").then_some(t))
    });
    Ok(row.optional()?.flatten())
}

/// The last change in the folder that was made at or before a time.
pub fn seq_at(c: &Connection, folder: &str, at: i64) -> Result<i64> {
    let mut q =
        c.prepare("SELECT seq FROM change WHERE at<=?1 AND folder_id=?2 ORDER BY seq DESC LIMIT 1")?;
    Ok(q.query_row(params![at, folder], |r| r.get(0)).optional()?.unwrap_or(0))
}

struct Step {
    id: EntryId,
    parent: Option<EntryId>,
    name: String,
    /// The content to go back to, if that is another one than now.
    data: Option<Data>,
    depth: usize,
}

/// What going back would do.
#[derive(Default)]
pub struct Plan {
    steps: Vec<Step>,
    /// Entries that were not there then, parents before children.
    added: Vec<Entry>,
    changed: usize,
    deleted: usize,
    moved: usize,
    /// Directories that come back or go to another place.
    dirs: usize,
    /// Files for which only an older version than the one of that moment is left.
    older: usize,
    /// Files whose old content is gone.
    lost: Vec<String>,
}

impl Plan {
    pub fn files(&self) -> usize {
        self.changed + self.deleted + self.moved
    }
    fn json(&self) -> Value {
        let added_dirs = self.added.iter().filter(|e| e.kind == Kind::Dir).count();
        json!({
            "changed": self.changed, "deleted": self.deleted, "moved": self.moved,
            "added": self.added.len() - added_dirs, "directories": self.dirs, "added_directories": added_dirs,
            "older": self.older, "not_recoverable": self.lost.len(),
            "not_recoverable_paths": self.lost.iter().take(20).collect::<Vec<_>>(),
        })
    }
}

/// Finds the way up from each entry, now and then.
struct Tree<'a> {
    c: &'a Connection,
    seq: i64,
    now: HashMap<EntryId, (bool, usize)>,
    then: HashMap<EntryId, (bool, usize)>,
}

impl Tree<'_> {
    /// Whether an entry is inside `top` or is it, and how deep.
    fn inside(&mut self, id: &str, top: Option<&str>, past: bool) -> Result<(bool, usize)> {
        let (mut way, mut next, mut end) = (Vec::new(), Some(id.to_string()), (top.is_none(), 0));
        while let Some(id) = next {
            let known = if past { &self.then } else { &self.now };
            if let Some(k) = known.get(&id) {
                end = *k;
                break;
            }
            let up = if past {
                match then(self.c, &id, self.seq)? {
                    Some(t) => t.parent,
                    None => {
                        end = (false, 0);
                        break;
                    }
                }
            } else {
                index::entry(self.c, &id)?.and_then(|e| e.parent)
            };
            let found = Some(id.as_str()) == top;
            way.push(id);
            if found {
                end = (true, 0);
                break;
            }
            if way.len() > 10_000 {
                return Err(ApiError::new(Code::Internal, "The tree has a loop"));
            }
            next = up;
        }
        let known = if past { &mut self.then } else { &mut self.now };
        for id in way.into_iter().rev() {
            end.1 += 1;
            known.insert(id, end);
        }
        Ok(end)
    }
}

/// The content a file had, or the newest one before it that is still there. Says whether it is the very one.
fn content_then(c: &Connection, e: &Entry, t: &Then, hash: Hash, seq: i64) -> Result<Option<(Data, bool)>> {
    let data = |hash: Hash, mtime: i64| -> Result<Option<Data>> {
        Ok(index::content(c, &hash)?.map(|(size, blocks)| Data { size, mtime, content_hash: hash, blocks }))
    };
    // The plus keeps it from going through every file with the same content.
    let kept: Option<i64> = c
        .prepare_cached(
            "SELECT mtime FROM version WHERE entry_id=?1 AND +content_hash=?2 ORDER BY abs(seq-?3) LIMIT 1",
        )?
        .query_row(params![e.id, hash.as_bytes(), seq], |r| r.get(0))
        .optional()?;
    if kept.is_some() || available(c, &e.folder, &hash)? {
        let mtime = kept.unwrap_or(if e.content == Some(hash) { e.mtime } else { t.at });
        return Ok(data(hash, mtime)?.map(|d| (d, true)));
    }
    let older: Option<(Option<Hash>, i64)> = c
        .prepare_cached(
            "SELECT content_hash, mtime FROM version WHERE entry_id=?1 AND seq<=?2 ORDER BY seq DESC LIMIT 1",
        )?
        .query_row(params![e.id, seq], |r| Ok((hash_col(r, 0)?, r.get(1)?)))
        .optional()?;
    match older {
        Some((Some(h), mtime)) => Ok(data(h, mtime)?.map(|d| (d, false))),
        _ => Ok(None),
    }
}

/// Works out how to bring entries back to how they were after change number `seq`.
/// `top` leaves out what neither is nor was in that directory.
fn plan(c: &Connection, changed: Vec<Entry>, top: Option<&str>, seq: i64) -> Result<Plan> {
    let mut tree = Tree { c, seq, now: HashMap::new(), then: HashMap::new() };
    let mut p = Plan::default();
    let mut added = Vec::new();
    for e in changed {
        let (is_in, now_depth) = tree.inside(&e.id, top, false)?;
        let Some(t) = then(c, &e.id, seq)? else {
            if is_in && e.deleted_at.is_none() {
                added.push((now_depth, e));
            }
            continue;
        };
        let (was_in, depth) = tree.inside(&e.id, top, true)?;
        if !is_in && !was_in {
            continue;
        }
        let gone = e.deleted_at.is_some();
        // What came from elsewhere goes back there as it is.
        let differs = was_in && e.content != t.content;
        let moves = e.parent != t.parent || e.name != t.name;
        if !gone && !differs && !moves {
            continue;
        }
        let mut data = None;
        if let Some(h) = t.content.filter(|_| differs || gone) {
            match content_then(c, &e, &t, h, seq)? {
                Some((d, exact)) => {
                    p.older += usize::from(!exact);
                    data = Some(d);
                }
                None => {
                    p.lost.push(index::path(c, e.parent.as_deref(), &e.name)?);
                    if gone {
                        continue;
                    }
                }
            }
        }
        match (gone, &data) {
            _ if e.kind == Kind::Dir => p.dirs += 1,
            (true, _) => p.deleted += 1,
            (_, Some(_)) => p.changed += 1,
            _ if moves => p.moved += 1,
            _ => continue,
        }
        p.steps.push(Step { id: e.id, parent: t.parent, name: t.name, data, depth });
    }
    p.steps.sort_by_key(|s| s.depth);
    added.sort_by_key(|(d, _)| *d);
    p.added = added.into_iter().map(|(_, e)| e).collect();
    Ok(p)
}

/// Carries it out. What was added since goes to the trash only if `clear`.
fn carry_out(commit: &mut Commit, p: &Plan, clear: bool) -> Result<()> {
    if clear {
        for e in p.added.iter().filter(|e| e.kind == Kind::File) {
            commit.delete(e.clone(), e.content.as_ref())?;
        }
    }
    let folder = commit.folder.id.clone();
    let mut todo: Vec<&Step> = p.steps.iter().collect();
    let mut waiting: HashSet<&str> = todo.iter().map(|s| s.id.as_str()).collect();
    let mut parked: HashSet<&str> = HashSet::new();
    while !todo.is_empty() {
        let before = todo.len();
        let mut rest = Vec::new();
        for s in todo {
            let parent = match s.parent.as_deref() {
                None => None,
                Some(d) if index::entry(commit.tx.c, d)?.is_some_and(|e| e.deleted_at.is_none()) => {
                    Some(d.into())
                }
                Some(d) if waiting.contains(d) => {
                    rest.push(s);
                    continue;
                }
                Some(d) => commit.parent(Some(d))?.unwrap_or(None),
            };
            let other = live_at(commit.tx.c, &folder, parent.as_deref(), &s.name)?.filter(|o| o.id != s.id);
            if other.as_ref().is_some_and(|o| waiting.contains(o.id.as_str()))
                || commit.inside(&s.id, parent.as_deref())?
            {
                rest.push(s);
                continue;
            }
            if let Some(o) = other {
                // It took the name since then.
                let free = name::free_conflict(&o.name, o.kind.is_dir(), |n| {
                    Ok::<_, ApiError>(live_at(commit.tx.c, &folder, parent.as_deref(), n)?.is_some())
                })?;
                commit.move_to(o, parent.clone(), &free)?;
            }
            let e = index::entry(commit.tx.c, &s.id)?.expect("entries are never removed");
            commit.put_back(e, parent, &s.name, s.data.as_ref())?;
            waiting.remove(s.id.as_str());
        }
        todo = rest;
        if todo.len() == before {
            // They wait for each other's places, so one steps aside.
            let mut aside = None;
            for s in todo.iter().filter(|s| !parked.contains(s.id.as_str())) {
                aside = index::entry(commit.tx.c, &s.id)?.filter(|e| e.deleted_at.is_none()).map(|e| (e, s));
                if aside.is_some() {
                    break;
                }
            }
            let Some((e, s)) = aside else {
                return Err(ApiError::new(
                    Code::Internal,
                    "The old places of some files cannot be sorted out",
                ));
            };
            parked.insert(&s.id);
            let name = format!("{TEMP_PREFIX}{}", e.id);
            commit.move_to(e, None, &name)?;
        }
    }
    if clear {
        for e in p.added.iter().rev().filter(|e| e.kind == Kind::Dir) {
            if !index::has_children(commit.tx.c, &e.id)? {
                commit.delete(e.clone(), None)?;
            }
        }
    }
    Ok(())
}

/// Brings back some entries to how they were after the first of these change numbers that lets it be done
/// without undoing anything by others than `device`.
pub fn undo(commit: &mut Commit, ids: &[EntryId], device: &str, seqs: &[i64]) -> Result<usize> {
    let mut left = ids.to_vec();
    let mut files = 0;
    for &seq in seqs {
        let c = commit.tx.c;
        let mut others = c.prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM change WHERE entry_id=?1 AND seq>?2 AND device_id<>?3)",
        )?;
        let (mut some, mut rest) = (Vec::new(), Vec::new());
        for id in left {
            if others.query_row(params![id, seq, device], |r| r.get(0))? {
                rest.push(id);
            } else {
                some.extend(index::entry(c, &id)?.filter(|e| e.rev > seq));
            }
        }
        let p = plan(c, some, None, seq)?;
        carry_out(commit, &p, false)?;
        files += p.files();
        left = rest;
    }
    Ok(files)
}

/// The plan for a request, with the directory it is about.
fn asked(call: &Call, c: &Connection) -> Result<(Plan, Option<Entry>, i64)> {
    let folder = folder_of(call, c)?;
    let top = if call.has("entry_id") { Some(entry_of(call, c)?) } else { None };
    if top.as_ref().is_some_and(|t| t.kind == Kind::File) {
        return Err(ApiError::invalid("entry_id must be a directory.")
            .hint("To bring back one file, use list_versions and restore_entry."));
    }
    let at = call.time("at").unwrap_or(0);
    if at > call.now {
        return Err(ApiError::invalid("at is in the future"));
    }
    let seq = seq_at(c, &folder.id, at)?;
    if seq == 0 {
        let first: Option<i64> =
            c.query_row("SELECT min(at) FROM change WHERE folder_id=?1", [&folder.id], |r| r.get(0))?;
        let hint = match first {
            Some(t) => format!("The first files came at {}.", time::format(t)),
            None => "Nothing has ever been in it.".into(),
        };
        return Err(ApiError::invalid("Trove did not have this folder yet at that time.").hint(hint));
    }
    let changed = index::entries(c, "WHERE folder_id=?1 AND rev>?2", params![folder.id, seq])?;
    Ok((plan(c, changed, top.as_ref().map(|t| t.id.as_str()), seq)?, top, at))
}

pub fn preview_rewind(call: &Call, c: &Connection) -> Result<Value> {
    let (p, _, at) = asked(call, c)?;
    let mut v = p.json();
    v["at"] = time::format(at).into();
    Ok(v)
}

pub fn rewind_folder(call: &Call, tx: &mut Tx) -> Result<Value> {
    let (p, top, at) = asked(call, tx.c)?;
    let clear = call.flag("remove_added");
    let f = folder_of(call, tx.c)?;
    carry_out(&mut Commit::new(tx, f.clone())?, &p, clear)?;
    let mut v = p.json();
    v["at"] = time::format(at).into();
    // Everything above happened at `now`, so this is the moment before it.
    v["undo_at"] = time::format(call.now - 1).into();
    let path = top.as_ref().map(|e| index::path(tx.c, e.parent.as_deref(), &e.name)).transpose()?;
    let what = path.as_ref().map_or(f.name.clone(), |p| format!("{p} in {}", f.name));
    let mut data = v.clone();
    data["removed_added"] = clear.into();
    let msg = format!("{} put {what} back to how it was at {}", tx.who.label(), time::format(at));
    let mut ev = Event::new("folder.rewound", msg).folder(&f.id, &f.name).data(data);
    (ev.entry_id, ev.path) = (top.map(|e| e.id), path);
    tx.event(ev)?;
    Ok(v)
}
