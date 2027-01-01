//! The index and its commit rules (docs/protocol.md §5, §6).

use crate::{
    db::Tx,
    error::{ApiError, Code, Result},
    event::Event,
    guard::{Guard, Verdict},
};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use trove_core::{
    hash::Hash,
    id::{self, EntryId},
    name,
    proto::{Change, ChangePage, Data, Kind, Op, OpResult, Status},
    time,
};

#[derive(Clone, Debug)]
pub struct Folder {
    pub id: String,
    pub name: String,
    pub directory: String,
}

pub fn folder(c: &Connection, id: &str) -> Result<Option<Folder>> {
    let mut q =
        c.prepare_cached("SELECT name, directory FROM folder WHERE folder_id=?1 AND removed_at IS NULL")?;
    Ok(q.query_row([id], |r| Ok(Folder { id: id.into(), name: r.get(0)?, directory: r.get(1)? }))
        .optional()?)
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub id: EntryId,
    pub folder: String,
    pub parent: Option<EntryId>,
    pub name: String,
    pub kind: Kind,
    pub content: Option<Hash>,
    pub size: i64,
    pub mtime: i64,
    pub lost_at: Option<i64>,
    pub rev: i64,
    pub deleted_at: Option<i64>,
}

const COLS: &str =
    "entry_id, folder_id, parent_id, name, type, content_hash, size, mtime, lost_at, rev, deleted_at";

pub fn hash_col(r: &Row, i: usize) -> rusqlite::Result<Option<Hash>> {
    Ok(r.get_ref(i)?.as_blob_or_null()?.and_then(Hash::from_slice))
}

fn entry_row(r: &Row) -> rusqlite::Result<Entry> {
    Ok(Entry {
        id: r.get(0)?,
        folder: r.get(1)?,
        parent: r.get(2)?,
        name: r.get(3)?,
        kind: if r.get_ref(4)?.as_str()? == "dir" { Kind::Dir } else { Kind::File },
        content: hash_col(r, 5)?,
        size: r.get::<_, Option<i64>>(6)?.unwrap_or(0),
        mtime: r.get::<_, Option<i64>>(7)?.unwrap_or(0),
        lost_at: r.get(8)?,
        rev: r.get(9)?,
        deleted_at: r.get(10)?,
    })
}

pub fn entry(c: &Connection, id: &str) -> Result<Option<Entry>> {
    let mut q = c.prepare_cached(&format!("SELECT {COLS} FROM entry WHERE entry_id=?1"))?;
    Ok(q.query_row([id], entry_row).optional()?)
}

pub fn live_at(c: &Connection, folder: &str, parent: Option<&str>, name: &str) -> Result<Option<Entry>> {
    let mut q = c.prepare_cached(&format!(
        "SELECT {COLS} FROM entry WHERE folder_id=?1 AND ifnull(parent_id,'')=?2 AND name_key=?3 AND deleted_at IS NULL"
    ))?;
    Ok(q.query_row(params![folder, parent.unwrap_or(""), name::key(name)], entry_row).optional()?)
}

/// Runs a query whose columns are those of an entry.
pub fn entries(c: &Connection, tail: &str, p: impl rusqlite::Params) -> Result<Vec<Entry>> {
    let mut q = c.prepare_cached(&format!("SELECT {COLS} FROM entry {tail}"))?;
    Ok(q.query_map(p, entry_row)?.collect::<rusqlite::Result<_>>()?)
}

pub fn live_children(c: &Connection, folder: &str, parent: Option<&str>) -> Result<Vec<Entry>> {
    entries(
        c,
        "WHERE folder_id=?1 AND ifnull(parent_id,'')=?2 AND deleted_at IS NULL ORDER BY name_key",
        params![folder, parent.unwrap_or("")],
    )
}

/// `/Taxes/2026.pdf`
pub fn path(c: &Connection, parent: Option<&str>, name: &str) -> Result<String> {
    path_from(c, None, parent, name)
}

/// The same, as seen from the directory `top`.
pub fn path_from(c: &Connection, top: Option<&str>, parent: Option<&str>, name: &str) -> Result<String> {
    let mut parts = vec![name.to_string()];
    let mut next = parent.map(String::from);
    let mut q = c.prepare_cached("SELECT parent_id, name FROM entry WHERE entry_id=?1")?;
    while let Some(id) = next.filter(|id| Some(id.as_str()) != top) {
        let (p, n): (Option<String>, String) = q.query_row([&id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        parts.push(n);
        next = p;
        if parts.len() > 10_000 {
            return Err(ApiError::new(Code::Internal, "The tree has a loop"));
        }
    }
    parts.push(String::new());
    parts.reverse();
    Ok(parts.join("/"))
}

pub fn depth(c: &Connection, parent: Option<&str>) -> Result<usize> {
    let mut n = 0;
    let mut next = parent.map(String::from);
    let mut q = c.prepare_cached("SELECT parent_id FROM entry WHERE entry_id=?1")?;
    while let Some(id) = next {
        n += 1;
        next = q.query_row([&id], |r| r.get(0))?;
    }
    Ok(n)
}

pub fn put_content(c: &Connection, hash: &Hash, size: u64, blocks: &[Hash]) -> Result<()> {
    let mut q =
        c.prepare_cached("INSERT OR IGNORE INTO content (content_hash, size, blocks) VALUES (?1,?2,?3)")?;
    let flat: Vec<u8> = blocks.iter().flat_map(|b| b.0).collect();
    q.execute(params![hash.as_bytes(), size as i64, flat])?;
    Ok(())
}

pub fn content(c: &Connection, hash: &Hash) -> Result<Option<(u64, Vec<Hash>)>> {
    let mut q = c.prepare_cached("SELECT size, blocks FROM content WHERE content_hash=?1")?;
    Ok(q.query_row([hash.as_bytes()], |r| {
        let b = r.get_ref(1)?.as_blob()?;
        Ok((r.get::<_, i64>(0)? as u64, b.as_chunks::<32>().0.iter().map(|h| Hash(*h)).collect()))
    })
    .optional()?)
}

/// Whether the folder has these bytes somewhere on disk.
pub fn available(c: &Connection, folder: &str, hash: &Hash) -> Result<bool> {
    let mut q = c.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM upload WHERE folder_id=?1 AND content_hash=?2 AND complete=1)
             OR EXISTS (SELECT 1 FROM library WHERE content_hash=?2 AND folder_id=?1 AND damaged=0)
             OR EXISTS (SELECT 1 FROM version v JOIN entry e USING (entry_id)
                        WHERE v.content_hash=?2 AND v.placed=1 AND e.folder_id=?1)",
    )?;
    Ok(q.query_row(params![folder, hash.as_bytes()], |r| r.get(0))?)
}

/// The same for an entry that may be deleted. Its own file does not count then: once its versions were removed for
/// good, the file is only waiting for the disk.
pub fn available_to(c: &Connection, e: &Entry, hash: &Hash) -> Result<bool> {
    if e.deleted_at.is_none() {
        return available(c, &e.folder, hash);
    }
    let mut q = c.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM library WHERE content_hash=?2 AND folder_id=?1 AND damaged=0 AND entry_id<>?3)
             OR EXISTS (SELECT 1 FROM version v JOIN entry e USING (entry_id)
                        WHERE v.content_hash=?2 AND (v.placed=1 OR v.entry_id=?3) AND e.folder_id=?1)",
    )?;
    Ok(q.query_row(params![e.folder, hash.as_bytes(), e.id], |r| r.get(0))?)
}

/// Whether an old version with these bytes is still on its way to where it is kept. Until it is there, no other
/// place may be on record for them.
pub fn on_its_way(c: &Connection, folder: &str, hash: &Hash) -> Result<bool> {
    let mut q = c.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM version v JOIN entry e USING (entry_id)
                        WHERE v.content_hash=?2 AND v.placed=0 AND e.folder_id=?1)",
    )?;
    Ok(q.query_row(params![folder, hash.as_bytes()], |r| r.get(0))?)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChangeKind {
    Create,
    Modify,
    Delete,
    Rename,
    Move,
    Restore,
}

impl ChangeKind {
    fn names(self) -> (&'static str, &'static str, &'static str) {
        match self {
            ChangeKind::Create => ("create", "file.created", "created"),
            ChangeKind::Modify => ("modify", "file.modified", "changed"),
            ChangeKind::Delete => ("delete", "file.deleted", "deleted"),
            ChangeKind::Rename => ("rename", "file.renamed", "renamed"),
            ChangeKind::Move => ("move", "file.moved", "moved"),
            ChangeKind::Restore => ("restore", "file.restored", "restored"),
        }
    }
}

/// Commits changes to one folder. Every method leaves the index consistent.
pub struct Commit<'t, 'c> {
    pub tx: &'t mut Tx<'c>,
    pub folder: Folder,
    retention_ms: i64,
    pub counts: HashMap<Status, u64>,
    /// Entries that a new item of this batch was merged into. A deletion does not mean them any more.
    pub joined: HashSet<EntryId>,
    /// Set for what a device sends.
    pub guard: Option<Guard>,
    /// Whether this is an admin changing files that its key has no role to change.
    as_admin: bool,
    /// Whether the key is an admin's at all. Kept with each change, because the key may not stay one.
    by_admin: bool,
}

/// Whether a key is an admin's, and whether it may change files in a folder only because of that.
fn admin_rights(c: &Connection, key: &str, folder: &str) -> Result<(bool, bool)> {
    let mut q = c.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM key WHERE key_id=?1 AND scopes LIKE '%\"admin\"%'), EXISTS
         (SELECT 1 FROM access WHERE key_id=?1 AND folder_id=?2 AND role<>'viewer')",
    )?;
    let (admin, role): (bool, bool) = q.query_row([key, folder], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok((admin, admin && !role))
}

fn done(status: Status, id: impl Into<String>) -> OpResult {
    OpResult { status, entry_id: id.into(), copy_id: None, reason: None }
}
fn copied(status: Status, id: &str, copy: &str) -> OpResult {
    OpResult { status, entry_id: id.into(), copy_id: Some(copy.into()), reason: None }
}
fn refused(status: Status, id: &str, reason: &str) -> OpResult {
    OpResult { status, entry_id: id.into(), copy_id: None, reason: Some(reason.into()) }
}

/// Who made a content current, and when.
struct Side {
    key_id: Option<String>,
    device_id: Option<String>,
    mtime: i64,
    content: Hash,
}

impl Side {
    fn json(&self) -> Value {
        json!({"key_id": self.key_id, "device_id": self.device_id, "mtime": time::format(self.mtime), "content_hash": self.content})
    }
}

impl<'t, 'c> Commit<'t, 'c> {
    pub fn new(tx: &'t mut Tx<'c>, folder: Folder) -> Result<Self> {
        let days: Option<i64> =
            tx.c.prepare_cached("SELECT value FROM config WHERE name='retention_days'")?
                .query_row([], |r| r.get::<_, String>(0))
                .optional()?
                .and_then(|v| v.parse().ok());
        let (by_admin, as_admin) = match &tx.who.key_id {
            Some(k) => admin_rights(tx.c, k, &folder.id)?,
            None => (false, false),
        };
        Ok(Commit {
            as_admin,
            by_admin,
            tx,
            folder,
            retention_ms: days.unwrap_or(30) * 86_400_000,
            counts: HashMap::new(),
            joined: HashSet::new(),
            guard: None,
        })
    }

    /// Runs a batch in order. One operation failing does not stop the others.
    pub fn submit(&mut self, ops: &[Op]) -> Result<Vec<OpResult>> {
        let mut alias: HashMap<EntryId, EntryId> = HashMap::new();
        let mut out = Vec::with_capacity(ops.len());
        for op in ops {
            let mut op = op.clone();
            op.rewrite(|id| alias.get(id).cloned());
            let r = self.op(&op)?;
            if matches!(op, Op::Create { .. }) && r.entry_id != *op.entry_id() && r.status != Status::Rejected
            {
                alias.insert(op.entry_id().clone(), r.entry_id.clone());
                self.joined.insert(r.entry_id.clone());
            }
            *self.counts.entry(r.status).or_default() += 1;
            out.push(r);
        }
        Ok(out)
    }

    fn op(&mut self, op: &Op) -> Result<OpResult> {
        let id = op.entry_id();
        let reject = |s: &mut Self, kind: &'static str, reason: &str| {
            let name = match op {
                Op::Create { name, .. } | Op::Move { name, .. } => name.as_str(),
                _ => id,
            };
            let mut e = Event::new(kind, format!("Refused {name:?} from {}: {reason}", s.tx.who.label()))
                .result("failed")
                .folder(&s.folder.id, &s.folder.name)
                .data(json!({"reason": reason}));
            e.entry_id = Some(id.clone());
            s.tx.event(e)?;
            Ok(refused(Status::Rejected, id, reason))
        };
        let kind = match op {
            Op::Create { .. } => "file.created",
            Op::Modify { .. } => "file.modified",
            Op::Move { .. } => "file.moved",
            Op::Delete { .. } => "file.deleted",
        };
        if let Op::Create { name, .. } | Op::Move { name, .. } = op
            && (!name::valid(name) || name::ignored(name))
        {
            return reject(self, kind, "invalid_name");
        }
        if let Op::Create { kind: k, data, .. } = op
            && k.is_dir() == data.is_some()
        {
            return reject(self, kind, "invalid_content");
        }
        if let Some(d) = op.data() {
            if self.tx.who.is_library() {
                put_content(self.tx.c, &d.content_hash, d.size, &d.blocks)?;
            } else if !d.consistent() {
                return reject(self, kind, "invalid_content");
            } else if !available(self.tx.c, &self.folder.id, &d.content_hash)? {
                return Ok(refused(Status::Rejected, id, "missing_content"));
            }
        }
        let known = if matches!(op, Op::Create { .. }) {
            None
        } else {
            match self.find(id)? {
                Some(e) => Some(e),
                None => return reject(self, kind, "unknown_entry"),
            }
        };
        match op {
            Op::Create { kind: k, parent_id, name, data, .. } => {
                let Some(parent) = self.parent(parent_id.as_deref())? else {
                    return reject(self, kind, "unknown_parent");
                };
                if depth(self.tx.c, parent.as_deref())? >= name::MAX_DEPTH {
                    return reject(self, kind, "too_deep");
                }
                self.create(id, *k, parent, name, data.as_ref())
            }
            Op::Modify { base_content, data, .. } => {
                let e = known.expect("looked up");
                if e.kind == Kind::Dir {
                    return reject(self, kind, "unknown_entry");
                }
                self.guarded(op, e, |s, e| s.modify(e, base_content, data))
            }
            Op::Move { parent_id, name, .. } => {
                let e = known.expect("looked up");
                let kind = if e.parent == *parent_id { "file.renamed" } else { "file.moved" };
                if e.deleted_at.is_some() {
                    return self.superseded(&e, kind, "deleted");
                }
                let Some(parent) = self.parent(parent_id.as_deref())? else {
                    return reject(self, kind, "unknown_parent");
                };
                if self.inside(&e.id, parent.as_deref())? {
                    if e.name.starts_with(name::TEMP_PREFIX) {
                        // It stepped aside for this move, and nothing else would give it a real name again.
                        let parent = e.parent.clone();
                        return self.move_to(e, parent, name);
                    }
                    return self.superseded(&e, kind, "would_cycle");
                }
                if depth(self.tx.c, parent.as_deref())? >= name::MAX_DEPTH {
                    return reject(self, kind, "too_deep");
                }
                self.move_to(e, parent, name)
            }
            Op::Delete { base_content, .. } => {
                let e = known.expect("looked up");
                self.guarded(op, e, |s, e| s.delete(e, base_content.as_ref()))
            }
        }
    }

    /// Replaces or deletes a file, unless that is part of a mass change that waits for an answer.
    fn guarded(
        &mut self,
        op: &Op,
        e: Entry,
        f: impl FnOnce(&mut Self, Entry) -> Result<OpResult>,
    ) -> Result<OpResult> {
        let verdict = match &mut self.guard {
            Some(g) => g.judge(self.tx, op, &e)?,
            None => Verdict::Go,
        };
        match verdict {
            Verdict::Go => f(self, e),
            Verdict::Hold => Ok(refused(Status::Rejected, &e.id, "held")),
            Verdict::Undo => {
                let old = e.clone();
                let r = f(self, e)?;
                let hash = old.content.expect("files have content");
                if let (Some(now), Some((size, blocks))) =
                    (entry(self.tx.c, &old.id)?, content(self.tx.c, &hash)?)
                {
                    let d = Data { size, mtime: old.mtime, content_hash: hash, blocks };
                    self.put_back(now, old.parent, &old.name, Some(&d))?;
                }
                Ok(r)
            }
        }
    }

    fn find(&self, id: &str) -> Result<Option<Entry>> {
        Ok(entry(self.tx.c, id)?.filter(|e| e.folder == self.folder.id))
    }

    fn superseded(&mut self, e: &Entry, kind: &'static str, reason: &str) -> Result<OpResult> {
        let path = path(self.tx.c, e.parent.as_deref(), &e.name)?;
        let why = match reason {
            "content_changed" => "it has newer content",
            "not_empty" => "it is not empty",
            "deleted" => "it was already deleted",
            "joined" => "a new item with the same name and content took its place",
            _ => "it would end up inside itself",
        };
        let verb = if kind == "file.deleted" { "deleted" } else { "moved" };
        let msg = format!("{path} was not {verb} for {}, because {why}", self.tx.who.label());
        let mut ev = Event::new(kind, msg)
            .result("superseded")
            .folder(&self.folder.id, &self.folder.name)
            .data(json!({"reason": reason, "entry_type": e.kind.as_str()}));
        (ev.entry_id, ev.path) = (Some(e.id.clone()), Some(path));
        self.tx.event(ev)?;
        Ok(refused(Status::Superseded, &e.id, reason))
    }

    /// Resolves a parent, bringing back deleted directories where needed. Outer `None`: not possible.
    #[allow(clippy::option_option)]
    pub fn parent(&mut self, id: Option<&str>) -> Result<Option<Option<EntryId>>> {
        let Some(id) = id else { return Ok(Some(None)) };
        let Some(e) = self.find(id)?.filter(|e| e.kind == Kind::Dir) else { return Ok(None) };
        if e.deleted_at.is_none() {
            return Ok(Some(Some(e.id)));
        }
        let above = self.parent(e.parent.as_deref())?.unwrap_or(None);
        if let Some(o) = live_at(self.tx.c, &self.folder.id, above.as_deref(), &e.name)?
            && o.kind == Kind::Dir
        {
            return Ok(Some(Some(o.id)));
        }
        let name = self.free(above.as_deref(), &e.name, true, None)?;
        let id = e.id.clone();
        self.put(
            Entry { parent: above, name, deleted_at: None, ..e },
            ChangeKind::Restore,
            json!({"cause": "child"}),
        )?;
        Ok(Some(Some(id)))
    }

    /// The name itself if free, otherwise the first free conflict name.
    fn free(&self, parent: Option<&str>, n: &str, is_dir: bool, except: Option<&str>) -> Result<String> {
        let taken = |n: &str| -> Result<bool> {
            Ok(live_at(self.tx.c, &self.folder.id, parent, n)?.is_some_and(|e| Some(e.id.as_str()) != except))
        };
        if taken(n)? { name::free_conflict(n, is_dir, taken) } else { Ok(n.into()) }
    }

    pub fn inside(&self, id: &str, parent: Option<&str>) -> Result<bool> {
        let mut next = parent.map(String::from);
        while let Some(p) = next {
            if p == id {
                return Ok(true);
            }
            next = entry(self.tx.c, &p)?.and_then(|e| e.parent);
        }
        Ok(false)
    }

    fn wins(&self, d: &Data, current: &Entry) -> bool {
        d.mtime.min(self.tx.now) > current.mtime.min(self.tx.now)
    }

    pub fn create(
        &mut self,
        id: &str,
        kind: Kind,
        parent: Option<EntryId>,
        name: &str,
        data: Option<&Data>,
    ) -> Result<OpResult> {
        let there = live_at(self.tx.c, &self.folder.id, parent.as_deref(), name)?;
        if let Some(e) = &there {
            if e.kind == kind && e.content == data.map(|d| d.content_hash) {
                return Ok(done(Status::Merged, &*e.id));
            }
            if let (Some(d), Kind::File) = (data, e.kind)
                && self.wins(d, e)
            {
                let copy = self.keep_copy(e)?;
                let (old, theirs) = (e.clone(), self.side(e)?);
                self.replace(e.clone(), d, true, json!({}))?;
                self.conflict(&old, self.mine(d), theirs, &copy)?;
                return Ok(copied(Status::ConflictWon, &old.id, &copy));
            }
        }
        let new_id = if id::valid("ent_", id) && entry(self.tx.c, id)?.is_none() {
            id.to_string()
        } else {
            id::new("ent_", self.tx.now)
        };
        let e = Entry {
            id: new_id.clone(),
            folder: self.folder.id.clone(),
            name: self.free(parent.as_deref(), name, kind.is_dir(), None)?,
            parent,
            kind,
            content: data.map(|d| d.content_hash),
            size: data.map_or(0, |d| d.size as i64),
            mtime: data.map_or(0, |d| d.mtime),
            lost_at: None,
            rev: 0,
            deleted_at: None,
        };
        self.put(e, ChangeKind::Create, json!({}))?;
        Ok(match there {
            None => done(Status::Applied, new_id),
            Some(t) => {
                if let (Some(d), Some(_)) = (data, t.content) {
                    let theirs = self.side(&t)?;
                    self.conflict(&t, theirs, self.mine(d), &new_id)?;
                }
                copied(Status::ConflictLost, &new_id, &new_id)
            }
        })
    }

    pub fn modify(&mut self, e: Entry, base: &Hash, d: &Data) -> Result<OpResult> {
        let id = e.id.clone();
        if e.deleted_at.is_some() {
            let parent = self.parent(e.parent.as_deref())?.unwrap_or(None);
            let name = self.free(parent.as_deref(), &e.name, false, None)?;
            let e = Entry { parent, name, deleted_at: None, ..with(e, d) };
            self.put(e, ChangeKind::Restore, json!({"cause": "edit"}))?;
            return Ok(done(Status::Applied, id));
        }
        if e.content == Some(d.content_hash) {
            return Ok(done(Status::Merged, id));
        }
        // The new item that became this entry has its content, so an edit of the old one is a second file.
        let joined = self.joined.contains(&id);
        if e.content == Some(*base) && !joined {
            self.replace(e, d, false, json!({}))?;
            return Ok(done(Status::Applied, id));
        }
        if self.wins(d, &e) && !joined {
            let copy = self.keep_copy(&e)?;
            let theirs = self.side(&e)?;
            self.replace(e.clone(), d, true, json!({}))?;
            self.conflict(&e, self.mine(d), theirs, &copy)?;
            return Ok(copied(Status::ConflictWon, &id, &copy));
        }
        let copy = id::new("ent_", self.tx.now);
        let name = self.free(e.parent.as_deref(), &e.name, false, None)?;
        let new = Entry { id: copy.clone(), name, lost_at: None, ..with(e.clone(), d) };
        self.put(new, ChangeKind::Create, json!({}))?;
        let theirs = self.side(&e)?;
        self.conflict(&e, theirs, self.mine(d), &copy)?;
        Ok(copied(Status::ConflictLost, &id, &copy))
    }

    pub fn move_to(&mut self, e: Entry, parent: Option<EntryId>, name: &str) -> Result<OpResult> {
        let name = self.free(parent.as_deref(), name, e.kind.is_dir(), Some(&e.id))?;
        let id = e.id.clone();
        if e.parent == parent && e.name == name {
            return Ok(done(Status::Applied, id));
        }
        let kind = if e.parent == parent { ChangeKind::Rename } else { ChangeKind::Move };
        let from = path(self.tx.c, e.parent.as_deref(), &e.name)?;
        self.put(Entry { parent, name, ..e }, kind, json!({"from": from}))?;
        Ok(done(Status::Applied, id))
    }

    pub fn delete(&mut self, e: Entry, base: Option<&Hash>) -> Result<OpResult> {
        let id = e.id.clone();
        if e.deleted_at.is_some() {
            return Ok(done(Status::Merged, id));
        }
        if self.joined.contains(&id) {
            return self.superseded(&e, "file.deleted", "joined");
        }
        if e.kind == Kind::Dir && has_children(self.tx.c, &id)? {
            return self.superseded(&e, "file.deleted", "not_empty");
        }
        if e.kind == Kind::File && e.content.as_ref() != base {
            return self.superseded(&e, "file.deleted", "content_changed");
        }
        let mut until = Value::Null;
        if e.kind == Kind::File && !self.tx.who.is_library() {
            self.keep_version(&e)?;
            until = time::format(self.tx.now + self.retention_ms).into();
        }
        let deleted_at = Some(self.tx.now);
        self.put(Entry { deleted_at, ..e }, ChangeKind::Delete, json!({"recoverable_until": until}))?;
        Ok(done(Status::Applied, id))
    }

    /// Brings back a deleted entry with its last content.
    pub fn undelete(&mut self, e: Entry, parent: Option<EntryId>) -> Result<EntryId> {
        let name = self.free(parent.as_deref(), &e.name, e.kind.is_dir(), None)?;
        let id = e.id.clone();
        self.put(
            Entry { parent, name, deleted_at: None, ..e },
            ChangeKind::Restore,
            json!({"cause": "request"}),
        )?;
        Ok(id)
    }

    /// Makes an old version current. The content that was current becomes a version.
    pub fn restore_version(&mut self, e: Entry, d: &Data) -> Result<()> {
        if e.deleted_at.is_some() {
            let parent = self.parent(e.parent.as_deref())?.unwrap_or(None);
            let name = self.free(parent.as_deref(), &e.name, false, None)?;
            let e = Entry { parent, name, deleted_at: None, ..with(e, d) };
            return self.put(e, ChangeKind::Restore, json!({"cause": "version"}));
        }
        if e.content != Some(d.content_hash) {
            self.keep_version(&e)?;
            self.put(with(e, d), ChangeKind::Restore, json!({"cause": "version"}))?;
        }
        Ok(())
    }

    /// Puts an entry where it was, with the content that it had. Without `d` the content stays.
    pub fn put_back(
        &mut self,
        e: Entry,
        parent: Option<EntryId>,
        name: &str,
        d: Option<&Data>,
    ) -> Result<()> {
        let live = e.deleted_at.is_none();
        let same = d.is_none_or(|d| e.content == Some(d.content_hash));
        if live && same {
            return self.move_to(e, parent, name).map(|_| ());
        }
        if live {
            self.keep_version(&e)?;
        }
        let name = self.free(parent.as_deref(), name, e.kind.is_dir(), Some(&e.id))?;
        let e = d.map_or(e.clone(), |d| with(e, d));
        self.put(
            Entry { parent, name, deleted_at: None, ..e },
            ChangeKind::Restore,
            json!({"cause": "rewind"}),
        )
    }

    /// The content of a live file changes in place.
    fn replace(&mut self, e: Entry, d: &Data, copy_kept: bool, extra: Value) -> Result<()> {
        let on_disk = self.tx.who.is_library();
        if !copy_kept && !on_disk {
            self.keep_version(&e)?;
        }
        let mut data = json!({"previous_hash": e.content, "previous_size": e.size});
        merge(&mut data, extra);
        self.put(with(e, d), ChangeKind::Modify, data)
    }

    /// The losing content lives on beside the winner.
    fn keep_copy(&mut self, e: &Entry) -> Result<EntryId> {
        let id = id::new("ent_", self.tx.now);
        let name = self.free(e.parent.as_deref(), &e.name, false, None)?;
        self.put(Entry { id: id.clone(), name, lost_at: None, ..e.clone() }, ChangeKind::Create, json!({}))?;
        Ok(id)
    }

    /// Who made the current content of an entry.
    fn origin(&self, id: &str) -> Result<(i64, String, String)> {
        let mut q = self.tx.c.prepare_cached(
            "SELECT seq, key_id, device_id FROM change WHERE entry_id=?1 AND kind IN ('create','modify','restore')
             ORDER BY seq DESC LIMIT 1",
        )?;
        Ok(q.query_row([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?)
    }

    fn keep_version(&mut self, e: &Entry) -> Result<()> {
        let (seq, key, device) = self.origin(&e.id)?;
        let mut q = self.tx.c.prepare_cached(
            "INSERT INTO version (version_id, entry_id, content_hash, mtime, seq, key_id, device_id, superseded_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        )?;
        let hash = e.content.expect("files have content");
        let id = id::new("ver_", self.tx.now);
        q.execute(params![id, e.id, hash.as_bytes(), e.mtime, seq, key, device, self.tx.now])?;
        Ok(())
    }

    fn mine(&self, d: &Data) -> Side {
        Side {
            key_id: self.tx.who.key_id.clone(),
            device_id: self.tx.who.device_id.clone(),
            mtime: d.mtime,
            content: d.content_hash,
        }
    }
    fn side(&self, e: &Entry) -> Result<Side> {
        let (_, key, device) = self.origin(&e.id)?;
        let content = e.content.expect("files have content");
        Ok(Side { key_id: Some(key), device_id: Some(device), mtime: e.mtime, content })
    }

    fn conflict(&mut self, e: &Entry, winner: Side, loser: Side, copy: &str) -> Result<()> {
        let p = path(self.tx.c, e.parent.as_deref(), &e.name)?;
        let c = entry(self.tx.c, copy)?.expect("just created");
        let copy_path = path(self.tx.c, c.parent.as_deref(), &c.name)?;
        let mut ev = Event::new(
            "file.conflict",
            format!("{p} was changed in two places. Both are kept: see {copy_path}"),
        )
        .folder(&self.folder.id, &self.folder.name)
        .data(
            json!({"winner": winner.json(), "loser": loser.json(), "copy_id": copy, "copy_path": copy_path}),
        );
        (ev.entry_id, ev.path) = (Some(e.id.clone()), Some(p));
        self.tx.event(ev)
    }

    /// Writes an entry with the next `seq`, its `change` row and its event.
    fn put(&mut self, mut e: Entry, kind: ChangeKind, extra: Value) -> Result<()> {
        let (change, event, verb) = kind.names();
        let c = self.tx.c;
        let mut tag = [0u8; 4];
        getrandom::fill(&mut tag).expect("the operating system has a random source");
        let hash = e.content.as_ref().map(|h| &h.0[..]);
        // The library is a device too, but what the server does for a device is recorded as that device's.
        c.prepare_cached(
            "INSERT INTO change (tag, folder_id, entry_id, kind, parent_id, name, content_hash, at, key_id, device_id)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        )?
        .execute(params![
            tag,
            e.folder,
            e.id,
            change,
            e.parent,
            e.name,
            hash,
            self.tx.now,
            self.tx.who.key_id.as_deref().unwrap_or(crate::db::SERVER_KEY),
            self.tx.who.device_id.as_deref().unwrap_or(crate::db::LIBRARY_DEVICE),
        ])?;
        e.rev = c.last_insert_rowid();
        if self.by_admin {
            c.prepare_cached("INSERT INTO admin_change (seq) VALUES (?1)")?.execute([e.rev])?;
        }
        if self.tx.who.is_library()
            && matches!(kind, ChangeKind::Modify | ChangeKind::Delete)
            && e.kind == Kind::File
        {
            e.lost_at = Some(e.rev);
        }
        let is_file = e.kind == Kind::File;
        c.prepare_cached(
            "INSERT INTO entry (entry_id, folder_id, parent_id, name, name_key, type, content_hash, size, mtime, lost_at, rev, deleted_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
             ON CONFLICT (entry_id) DO UPDATE SET parent_id=?3, name=?4, name_key=?5, content_hash=?7, size=?8, mtime=?9,
             lost_at=?10, rev=?11, deleted_at=?12",
        )?
        .execute(params![
            e.id,
            e.folder,
            e.parent,
            e.name,
            name::key(&e.name),
            e.kind.as_str(),
            hash,
            is_file.then_some(e.size),
            is_file.then_some(e.mtime),
            e.lost_at,
            e.rev,
            e.deleted_at
        ])?;
        let p = path(c, e.parent.as_deref(), &e.name)?;
        let mut data = json!({"entry_type": e.kind.as_str()});
        if is_file {
            data["size"] = e.size.into();
            data["content_hash"] = json!(e.content);
        }
        merge(&mut data, extra);
        // The people whose files these are should see at once that it was none of them.
        let role = if self.as_admin { ", as an admin," } else { "" };
        if self.as_admin {
            data["as_admin"] = true.into();
        }
        let who = &self.tx.who;
        let what = match data.get("from").and_then(Value::as_str) {
            Some(from) => format!("{from} to {p}"),
            None => p.clone(),
        };
        let mut ev = Event::new(
            event,
            format!("{}{role} {verb} {what} in {}{}", who.label(), self.folder.name, who.from()),
        )
        .folder(&self.folder.id, &self.folder.name)
        .data(data);
        (ev.entry_id, ev.path, ev.seq) = (Some(e.id.clone()), Some(p), Some(e.rev));
        self.tx.event(ev)?;
        self.tx.fx.heads.insert(e.folder.clone());
        self.tx.fx.changed.push((e.folder, e.id));
        Ok(())
    }
}

fn with(e: Entry, d: &Data) -> Entry {
    Entry { content: Some(d.content_hash), size: d.size as i64, mtime: d.mtime, ..e }
}

fn merge(into: &mut Value, from: Value) {
    if let (Value::Object(a), Value::Object(b)) = (into, from) {
        a.extend(b);
    }
}

pub fn has_children(c: &Connection, id: &str) -> Result<bool> {
    let mut q =
        c.prepare_cached("SELECT EXISTS (SELECT 1 FROM entry WHERE parent_id=?1 AND deleted_at IS NULL)")?;
    Ok(q.query_row([id], |r| r.get(0))?)
}

/// `<seq>-<tag>` of the latest change in a folder.
pub fn head(c: &Connection, folder: &str) -> Result<String> {
    let mut q = c.prepare_cached(
        "SELECT seq, tag FROM change WHERE seq=(SELECT max(rev) FROM entry WHERE folder_id=?1)",
    )?;
    Ok(q.query_row([folder], cursor_row).optional()?.unwrap_or_else(|| "0".into()))
}

fn cursor_row(r: &Row) -> rusqlite::Result<String> {
    let tag: [u8; 4] = r.get(1)?;
    Ok(format!("{}-{:08x}", r.get::<_, i64>(0)?, u32::from_be_bytes(tag)))
}

/// The `seq` in a cursor, if the server knows that cursor.
pub fn cursor_seq(c: &Connection, cursor: &str) -> Result<i64> {
    if cursor == "0" {
        return Ok(0);
    }
    let bad = || ApiError::of(Code::CursorInvalid);
    let seq: i64 = cursor.split_once('-').and_then(|(s, _)| s.parse().ok()).ok_or_else(bad)?;
    let mut q = c.prepare_cached("SELECT seq, tag FROM change WHERE seq=?1")?;
    match q.query_row([seq], cursor_row).optional()? {
        Some(known) if known == cursor => Ok(seq),
        _ => Err(bad()),
    }
}

pub const PAGE_BYTES: usize = 8 << 20;

pub fn changes(c: &Connection, folder: &str, cursor: &str, limit: usize) -> Result<ChangePage> {
    let since = cursor_seq(c, cursor)?;
    let mut q = c.prepare_cached(&format!(
        "SELECT {COLS} FROM entry WHERE folder_id=?1 AND rev>?2 ORDER BY rev LIMIT ?3"
    ))?;
    let mut rows = q.query(params![folder, since, limit as i64 + 1])?;
    let (mut out, mut bytes, mut last, mut has_more) = (Vec::new(), 0, None, false);
    while let Some(r) = rows.next()? {
        let e = entry_row(r)?;
        let live = e.deleted_at.is_none();
        let blocks = match (&e.content, live) {
            (Some(h), true) => Some(content(c, h)?.map(|(_, b)| b).unwrap_or_default()),
            _ => None,
        };
        bytes += 400 + e.name.len() + blocks.as_ref().map_or(0, |b| b.len() * 67);
        if !out.is_empty() && (out.len() == limit || bytes > PAGE_BYTES) {
            has_more = true;
            break;
        }
        last = Some(e.rev);
        let is_file = e.kind == Kind::File;
        out.push(Change {
            entry_id: e.id,
            rev: e.rev,
            kind: e.kind,
            parent_id: e.parent,
            name: e.name,
            deleted: !live,
            size: is_file.then_some(e.size as u64),
            mtime: is_file.then_some(e.mtime),
            content_hash: e.content,
            blocks,
            lost_at: e.lost_at,
        });
    }
    let cursor = match last {
        None => cursor.to_string(),
        Some(rev) => c.query_row("SELECT seq, tag FROM change WHERE seq=?1", [rev], cursor_row)?,
    };
    Ok(ChangePage { changes: out, cursor, has_more })
}
