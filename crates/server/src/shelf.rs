//! One synced folder on the server's disk, kept in step with the index (docs/storage.md §2 to §6).
//!
//! This is the engine without a network: changes found on disk are committed directly, and committed
//! changes are applied to the disk. Threads and timers are in `library.rs`.

use crate::{
    db::{Db, Effects, Tx},
    error::Result,
    event::{Actor, Event},
    index::{self, Commit, Folder, available, hash_col},
    libstate::LibState,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::json;
use std::collections::{BTreeSet, HashMap};
use trove_core::{hash::Hash, id::EntryId, proto::Op};
use trove_engine::{
    Issue,
    apply::{self, Action, From, Get, Outcome, Retired, Source, To},
    fs::{Fs, STAGING, Stat, VERSIONS, join},
    plan::plan,
    record::{fix, record},
    scan::{Diff, Marks, Options, scan},
    state::State,
};

pub fn part(hash: &Hash) -> String {
    format!("{STAGING}/{hash}.part")
}
pub fn version_path(id: &str) -> String {
    format!("{VERSIONS}/{id}")
}

/// Where a content can be read. Paths are inside the folder.
pub struct Place {
    pub path: String,
    /// What the file looked like when it was indexed. Only library files have one.
    pub stat: Option<Stat>,
}

/// Finds a content in staging, in the library or among old versions. A library file counts only while it
/// is as it was when indexed.
pub fn locate<F: Fs>(fs: &F, c: &Connection, folder: &str, hash: &Hash) -> Result<Option<Place>> {
    let staged: bool = c
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM upload WHERE folder_id=?1 AND content_hash=?2 AND complete=1)",
        )?
        .query_row(params![folder, hash.as_bytes()], |r| r.get(0))?;
    if staged {
        return Ok(Some(Place { path: part(hash), stat: None }));
    }
    let st = LibState { c, folder };
    let ids: Vec<String> = c
        .prepare_cached(
            "SELECT entry_id FROM library WHERE content_hash=?1 AND folder_id=?2 AND damaged=0 LIMIT 100",
        )?
        .query_map(params![hash.as_bytes(), folder], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for id in ids {
        if let (Some(b), Some(path)) = (st.base(&id)?, st.base_path(Some(&id))?)
            && matches!(fs.stat(&path), Ok(Some(m)) if m.stat.unchanged(&b.stat))
        {
            return Ok(Some(Place { path, stat: Some(b.stat) }));
        }
    }
    let v: Option<String> = c
        .prepare_cached(
            "SELECT version_id FROM version v JOIN entry e USING (entry_id)
             WHERE v.content_hash=?1 AND v.placed=1 AND e.folder_id=?2 LIMIT 1",
        )?
        .query_row(params![hash.as_bytes(), folder], |r| r.get(0))
        .optional()?;
    Ok(v.map(|v| Place { path: version_path(&v), stat: None }))
}

/// How many files still have to be made from a content.
fn needed(c: &Connection, folder: &str, hash: &Hash) -> Result<i64> {
    Ok(c.prepare_cached(
        "SELECT (SELECT count(*) FROM entry e LEFT JOIN library l ON l.entry_id=e.entry_id AND l.content_hash=e.content_hash
                 WHERE e.content_hash=?1 AND e.folder_id=?2 AND e.deleted_at IS NULL AND (l.entry_id IS NULL OR l.damaged=1))
              + (SELECT count(*) FROM version v JOIN entry e USING (entry_id)
                 WHERE v.content_hash=?1 AND v.placed=0 AND e.folder_id=?2)",
    )?
    .query_row(params![hash.as_bytes(), folder], |r| r.get(0))?)
}

fn add_upload(c: &Connection, folder: &str, hash: &Hash, now: i64) -> Result<()> {
    c.prepare_cached(
        "INSERT INTO upload (folder_id, content_hash, done, complete, touched_at) VALUES (?1,?2,x'',1,?3)
         ON CONFLICT DO UPDATE SET complete=1, touched_at=?3",
    )?
    .execute(params![folder, hash.as_bytes(), now])?;
    Ok(())
}
fn drop_upload(c: &Connection, folder: &str, hash: &Hash) -> Result<()> {
    c.prepare_cached("DELETE FROM upload WHERE folder_id=?1 AND content_hash=?2")?
        .execute(params![folder, hash.as_bytes()])?;
    Ok(())
}

fn exists<F: Fs>(fs: &F, path: &str) -> bool {
    matches!(fs.stat(path), Ok(Some(_)))
}

pub struct Shelf<F: Fs> {
    pub fs: F,
    pub folder: Folder,
    /// Entries whose disk state may differ from the index.
    pub pending: BTreeSet<EntryId>,
    /// Entries that failed, with when to try again.
    later: HashMap<EntryId, (u32, i64)>,
    /// What cannot sync at the moment, by path.
    pub issues: BTreeSet<Issue>,
    /// Entries whose content is nowhere on the server, and since when.
    absent: HashMap<EntryId, i64>,
    /// Replaced and removed files in staging that still have to be decided about, and whether they are damaged.
    owed: Vec<(Retired, bool)>,
    /// How long devices have to bring back such a content before the entry is given up.
    pub grace_ms: i64,
}

pub struct Scanned {
    pub fx: Vec<Effects>,
    pub again: Marks,
    pub unsettled: Vec<String>,
    pub changed: bool,
    pub damaged: usize,
    pub checked: usize,
}

impl<F: Fs> Shelf<F> {
    pub fn new(fs: F, folder: Folder) -> Shelf<F> {
        Shelf {
            fs,
            folder,
            pending: BTreeSet::new(),
            later: HashMap::new(),
            issues: BTreeSet::new(),
            absent: HashMap::new(),
            owed: vec![],
            grace_ms: 86_400_000,
        }
    }

    /// Puts staging and the index in order after a start, clean or not.
    pub fn recover(&mut self, db: &Db, now: i64) -> Result<()> {
        let id = self.folder.id.clone();
        let names: BTreeSet<String> = self.fs.names(STAGING)?.into_iter().collect();
        let (fs, folder) = (&self.fs, &self.folder);
        db.write_at(now, Actor::none(), |tx| {
            let staged: Vec<Option<Hash>> =
                tx.c.prepare("SELECT content_hash FROM upload WHERE folder_id=?1")?
                    .query_map([&id], |r| hash_col(r, 0))?
                    .collect::<rusqlite::Result<_>>()?;
            let mut known = BTreeSet::new();
            for h in staged.into_iter().flatten() {
                let name = format!("{h}.part");
                if names.contains(&name) {
                    known.insert(name);
                } else {
                    // Blocks may have been announced but never written, which starts it over.
                    drop_upload(tx.c, &id, &h)?;
                }
            }
            for n in names.iter().filter(|n| n.ends_with(".part") && !known.contains(*n)) {
                fs.remove(&join(STAGING, n))?;
            }
            for (v, _, _) in unplaced(tx.c, &id)? {
                if exists(fs, &version_path(&v)) {
                    tx.c.execute("UPDATE version SET placed=1 WHERE version_id=?1", [v])?;
                }
            }
            let st = LibState { c: tx.c, folder: &id };
            apply::recover(fs, &st, |entry, path, hash, done| {
                if done {
                    retire(fs, tx.c, folder, &Retired { path: path.into(), content: *hash }, now)?;
                    return Ok(true);
                }
                let was_there = st.base(entry)?.is_some_and(|b| b.content == Some(*hash));
                // Forgotten first, so that it does not count as a place to get the content from.
                LibState { c: tx.c, folder: &id }.del_base(entry)?;
                let ours = was_there || needed(tx.c, &id, hash)? > 0 || available(tx.c, &id, hash)?;
                if ours {
                    retire(fs, tx.c, folder, &Retired { path: path.into(), content: *hash }, now)?;
                }
                Ok(ours)
            })?;
            Ok(())
        })?;
        self.pending = db.read(|c| differing(c, &id))?;
        Ok(())
    }

    /// Finds changes made directly on disk and commits them.
    pub fn scan(&mut self, db: &Db, marks: &Marks, opt: &Options) -> Result<Scanned> {
        let fid = self.folder.id.clone();
        let diff = {
            let c = db.reader();
            scan(&self.fs, &LibState { c: &c, folder: &fid }, marks, opt)?
        };
        let now = opt.now_ms;
        let mut out = Scanned {
            fx: vec![],
            again: diff.retry.clone(),
            unsettled: diff.unsettled.clone(),
            changed: !diff.is_clean(),
            damaged: diff.damaged.len(),
            checked: diff.verified.len(),
        };
        if marks.all {
            self.issues = diff.issues.iter().cloned().collect();
        } else {
            self.issues.extend(diff.issues.iter().cloned());
        }
        if !(diff.restat.is_empty() && diff.damaged.is_empty() && diff.verified.is_empty()) {
            let (_, fx) = db.write_at(now, Actor::none(), |tx| self.note(tx, &diff))?;
            out.fx.push(fx);
        }
        if diff.is_clean() {
            return Ok(out);
        }
        let mut ops = {
            let c = db.reader();
            let later = &self.later;
            plan(&LibState { c: &c, folder: &fid }, &diff, |op| {
                later.get(op.entry_id()).is_some_and(|(_, t)| *t > now)
            })?
        };
        let mut alias = HashMap::new();
        while !ops.is_empty() {
            let rest = ops.split_off(ops.len().min(crate::sync::MAX_OPS));
            for op in &mut ops {
                op.rewrite(|id| alias.get(id).cloned());
            }
            let (rec, fx) =
                db.write_at(now, Actor::library(), |tx| self.commit(tx, &diff, &ops, &mut alias))?;
            self.pending.extend(fx.changed.iter().map(|(_, id)| id.clone()));
            out.fx.push(fx);
            self.pending.extend(rec.touched);
            for (id, i) in rec.issues {
                self.fail(id, now);
                self.issues.insert(i);
            }
            if !rec.fixes.is_empty() {
                let (_, fx) = db.write_at(now, Actor::none(), |tx| {
                    let mut st = LibState { c: tx.c, folder: &fid };
                    let forget = fix(&self.fs, &st, &diff, rec.fixes, |path, hash| {
                        // Nobody else has these bytes, so they become an upload.
                        Ok(self.store(tx.c, path, hash, now)?)
                    })?;
                    for id in &forget {
                        st.del_base(id)?;
                    }
                    Ok(())
                })?;
                out.fx.push(fx);
                // The disk has changed under the rest of the plan.
                out.again.merge(Marks::everything());
                break;
            }
            ops = rest;
        }
        Ok(out)
    }

    fn commit(
        &self,
        tx: &mut Tx,
        diff: &Diff,
        ops: &[Op],
        alias: &mut HashMap<EntryId, EntryId>,
    ) -> Result<trove_engine::record::Recorded> {
        let mut c = Commit::new(tx, self.folder.clone())?;
        c.joined.extend(alias.values().cloned());
        let results = c.submit(ops)?;
        let mut st = LibState { c: tx.c, folder: &self.folder.id };
        let rec = record(&mut st, diff, ops, &results, alias)?;
        for op in ops {
            if let Some(d) = op.data() {
                crate::upload::index_blocks(tx.c, &self.folder.id, &d.content_hash, &d.blocks)?;
            }
        }
        Ok(rec)
    }

    /// Times, damage and verification.
    pub fn note(&self, tx: &mut Tx, diff: &Diff) -> Result<()> {
        let mut st = LibState { c: tx.c, folder: &self.folder.id };
        for b in &diff.restat {
            st.put_base(b.clone())?;
        }
        for id in &diff.verified {
            tx.c.prepare_cached("UPDATE library SET verified_at=?2, damaged=0 WHERE entry_id=?1")?
                .execute(params![id, tx.now])?;
        }
        for id in &diff.damaged {
            let n = tx.c.execute(
                "UPDATE library SET damaged=1, verified_at=?2 WHERE entry_id=?1 AND damaged=0",
                params![id, tx.now],
            )?;
            if let (1, Some(e)) = (n, index::entry(tx.c, id)?) {
                let path = index::path(tx.c, e.parent.as_deref(), &e.name)?;
                let msg = format!(
                    "The disk damaged {path} in {}. It is withheld until a good copy arrives",
                    self.folder.name
                );
                let mut ev = Event::new("server.file_damaged", msg)
                    .result("failed")
                    .folder(&self.folder.id, &self.folder.name)
                    .data(json!({"content_hash": e.content}));
                (ev.entry_id, ev.path) = (Some(id.clone()), Some(path));
                tx.event(ev)?;
            }
        }
        Ok(())
    }

    /// Moves a file into staging as a finished upload.
    fn store(&self, c: &Connection, path: &str, hash: &Hash, now: i64) -> Result<()> {
        store(&self.fs, c, &self.folder.id, path, hash, now)
    }

    fn fail(&mut self, id: EntryId, now: i64) {
        let n = self.later.get(&id).map_or(0, |(n, _)| *n);
        self.later.insert(id, (n + 1, now + (60_000 << n.min(6)).min(3_600_000)));
    }

    /// When the next failed item is due, if any.
    pub fn next_retry(&self) -> Option<i64> {
        self.later.values().map(|(_, t)| *t).min()
    }

    /// Brings the disk to the state of the index. Returns whether anything was done, and directories to look at.
    pub fn apply(&mut self, db: &Db, now: i64) -> Result<(bool, Marks, Vec<Effects>)> {
        let fid = self.folder.id.clone();
        // If that failed the last time, it has to be done before staging is used again.
        self.clear(db, now)?;
        self.later.retain(|_, (_, t)| *t > now);
        let due = || self.pending.iter().filter(|id| !self.later.contains_key(*id)).cloned();
        let mut sel = {
            let c = db.reader();
            let st = LibState { c: &c, folder: &fid };
            let mut sel = apply::select(&self.fs, &st, due(), |_, _, hash| {
                Ok(source(&self.fs, &c, &fid, hash)?.map_or(Get::Missing, Get::Here))
            })?;
            sel.actions.extend(healing(&self.fs, &c, &fid, &self.later)?);
            sel
        };
        for id in &sel.settled {
            self.pending.remove(id);
        }
        self.pending.extend(sel.forget.iter().cloned());
        if !sel.forget.is_empty() {
            db.write_at(now, Actor::none(), |tx| {
                let mut st = LibState { c: tx.c, folder: &fid };
                Ok(sel.forget.iter().try_for_each(|id| st.del_base(id))?)
            })?;
        }
        let any = !(sel.actions.is_empty() && sel.forget.is_empty());
        let healed: BTreeSet<EntryId> =
            sel.actions.iter().filter(|a| is_healing(a)).map(|a| a.id.clone()).collect();
        // A round is one unit on disk, and is written down in pieces that do not hold up others for long.
        let outcomes = apply::execute(&self.fs, std::mem::take(&mut sel.actions));
        for piece in outcomes.chunks(500) {
            db.write_at(now, Actor::none(), |tx| {
                for o in piece {
                    self.finish(tx, o, healed.contains(&o.action.id))?;
                }
                Ok(())
            })?;
            // Only now, because after a crash an old file in staging is what shows that nobody else replaced or
            // deleted it.
            let old = piece.iter().filter_map(|o| Some((o.retired.clone()?, healed.contains(&o.action.id))));
            self.owed.extend(old);
            self.clear(db, now)?;
        }
        for o in outcomes {
            if let Err(i) = o.result {
                self.fail(o.action.id.clone(), now);
                if let Some(f) = &o.action.from {
                    sel.look.dirs.insert(f.base.parent.clone());
                }
                self.issues.insert(i);
            }
        }
        self.settle(db, now)?;
        let fx = self.give_up(db, std::mem::take(&mut sel.wanted), now)?;
        Ok((any, sel.look, fx))
    }

    /// Another program can destroy a file here between its commit and the moment it is copied to where it
    /// belongs. If no device has the content either, the entry stands for nothing and is deleted.
    fn give_up(&mut self, db: &Db, wanted: Vec<(EntryId, Hash)>, now: i64) -> Result<Vec<Effects>> {
        self.absent.retain(|id, _| wanted.iter().any(|w| w.0 == *id));
        let mut due = Vec::new();
        for (id, hash) in wanted {
            if now - *self.absent.entry(id.clone()).or_insert(now) >= self.grace_ms {
                due.push((id, hash));
            }
        }
        if due.is_empty() {
            return Ok(vec![]);
        }
        let (_, fx) = db.write_at(now, Actor::library(), |tx| {
            for (id, hash) in &due {
                if available(tx.c, &self.folder.id, hash)? {
                    continue;
                }
                if let Some(e) = index::entry(tx.c, id)?.filter(|e| e.content == Some(*hash)) {
                    Commit::new(tx, self.folder.clone())?.delete(e, Some(hash))?;
                }
            }
            Ok(())
        })?;
        self.pending.extend(fx.changed.iter().map(|(_, id)| id.clone()));
        Ok(vec![fx])
    }

    fn finish(&self, tx: &mut Tx, o: &Outcome, healed: bool) -> Result<()> {
        let mut st = LibState { c: tx.c, folder: &self.folder.id };
        match &o.result {
            Ok(Some(b)) => {
                st.put_base(b.clone())?;
                if let (Some(Source::Take(_)), Some(h)) = (&o.action.source, &b.content) {
                    drop_upload(tx.c, &self.folder.id, h)?;
                }
            }
            Ok(None) => st.del_base(&o.action.id)?,
            // It got as far as replacing the file, so what is there now has to be found by a scan.
            Err(_) if o.retired.is_some() => st.del_base(&o.action.id)?,
            Err(_) => o.strayed.iter().try_for_each(|b| st.put_base(b.clone()))?,
        }
        if healed && let Ok(Some(b)) = &o.result {
            tx.c.execute(
                "UPDATE library SET damaged=0, verified_at=?2 WHERE entry_id=?1",
                params![b.id, tx.now],
            )?;
            let path = o.action.to.as_ref().map(|t| format!("/{}", t.path));
            let msg = format!(
                "{} in {} was replaced by a good copy",
                path.as_deref().unwrap_or(""),
                self.folder.name
            );
            let mut ev = Event::new("server.file_healed", msg)
                .folder(&self.folder.id, &self.folder.name)
                .data(json!({"content_hash": b.content}));
            (ev.entry_id, ev.path) = (Some(b.id.clone()), path);
            tx.event(ev)?;
        }
        Ok(())
    }

    /// Decides about the files that were replaced or removed.
    fn clear(&mut self, db: &Db, now: i64) -> Result<()> {
        if self.owed.is_empty() {
            return Ok(());
        }
        db.write_at(now, Actor::none(), |tx| {
            for (r, damaged) in self.owed.iter().filter(|(r, _)| exists(&self.fs, &r.path)) {
                if *damaged {
                    // Whatever their name says.
                    self.fs.remove(&r.path)?;
                } else {
                    retire(&self.fs, tx.c, &self.folder, r, now)?;
                }
            }
            Ok(())
        })?;
        self.owed.clear();
        Ok(())
    }

    /// Old versions whose file never reached the library, or left it some other way.
    fn settle(&self, db: &Db, now: i64) -> Result<()> {
        let fid = &self.folder.id;
        let todo = db.read(|c| {
            let st = LibState { c, folder: fid };
            let mut v = Vec::new();
            for (id, entry, hash) in unplaced(c, fid)? {
                let live = index::entry(c, &entry)?.filter(|e| e.deleted_at.is_none());
                if live.is_some_and(|e| e.content == Some(hash)) {
                    // It is the current content again.
                    v.push((id, None));
                    continue;
                }
                let waiting = st.base(&entry)?.is_some_and(|b| b.content == Some(hash));
                if !waiting {
                    v.push((id, Some(hash)));
                }
            }
            Ok(v)
        })?;
        if todo.is_empty() {
            return Ok(());
        }
        db.write_at(now, Actor::none(), |tx| {
            for (id, hash) in &todo {
                let Some(hash) = hash else {
                    tx.c.execute("DELETE FROM version WHERE version_id=?1", [id])?;
                    continue;
                };
                let to = version_path(id);
                match source(&self.fs, tx.c, fid, hash)? {
                    Some(Source::Take(p)) => {
                        self.fs.rename(&p, &to)?;
                        drop_upload(tx.c, fid, hash)?;
                    }
                    Some(Source::Copy(p, stat)) => {
                        // It may be locked or gone for the moment. The next round tries again.
                        if apply::copy(&self.fs, &p, stat.as_ref(), &to).is_err() {
                            continue;
                        }
                    }
                    None => {
                        // Another program destroyed it before it could be kept.
                        tx.c.execute("DELETE FROM version WHERE version_id=?1", [id])?;
                        continue;
                    }
                }
                tx.c.execute("UPDATE version SET placed=1 WHERE version_id=?1", [id])?;
            }
            self.fs.sync_dir(VERSIONS)?;
            Ok(())
        })?;
        Ok(())
    }

    /// Whether disk and index agree, as far as is known.
    pub fn idle(&self) -> bool {
        self.pending.is_empty()
    }
}

/// Moves a file into staging as a finished upload.
pub fn store<F: Fs>(fs: &F, c: &Connection, folder: &str, path: &str, hash: &Hash, now: i64) -> Result<()> {
    if exists(fs, &part(hash)) {
        fs.remove(&part(hash))?;
    }
    fs.rename(path, &part(hash))?;
    fs.sync_dir(STAGING)?;
    add_upload(c, folder, hash, now)
}

/// Decides what becomes of a file that left the tree.
fn retire<F: Fs>(fs: &F, c: &Connection, folder: &Folder, r: &Retired, now: i64) -> Result<()> {
    // Asked for each of what may be very many files, so it has to go by the content.
    let wants: Vec<String> = c
        .prepare_cached(
            "SELECT version_id FROM version INDEXED BY version_content WHERE content_hash=?1 AND placed=0
             AND entry_id IN (SELECT entry_id FROM entry e WHERE e.entry_id=version.entry_id AND e.folder_id=?2)",
        )?
        .query_map(params![r.content.as_bytes(), folder.id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if let Some((first, rest)) = wants.split_first() {
        for v in rest {
            fs.copy(&r.path, &version_path(v))?;
        }
        fs.rename(&r.path, &version_path(first))?;
        fs.sync_dir(VERSIONS)?;
        for v in &wants {
            c.execute("UPDATE version SET placed=1 WHERE version_id=?1", [v])?;
        }
        return Ok(());
    }
    // Something else may be waiting to be made from it.
    if needed(c, &folder.id, &r.content)? > 0 && locate(fs, c, &folder.id, &r.content)?.is_none() {
        return store(fs, c, &folder.id, &r.path, &r.content, now);
    }
    Ok(fs.remove(&r.path)?)
}

fn unplaced(c: &Connection, folder: &str) -> Result<Vec<(String, EntryId, Hash)>> {
    let mut q = c.prepare_cached(
        "SELECT version_id, entry_id, content_hash FROM version WHERE placed=0
         AND entry_id IN (SELECT entry_id FROM entry e WHERE e.entry_id=version.entry_id AND e.folder_id=?1)",
    )?;
    let rows = q.query_map([folder], |r| Ok((r.get(0)?, r.get(1)?, hash_col(r, 2)?.expect("not null"))))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn source<F: Fs>(fs: &F, c: &Connection, folder: &str, hash: &Hash) -> Result<Option<Source>> {
    let Some(p) = locate(fs, c, folder, hash)? else { return Ok(None) };
    Ok(Some(if p.path == part(hash) && needed(c, folder, hash)? <= 1 {
        Source::Take(p.path)
    } else {
        Source::Copy(p.path, p.stat)
    }))
}

/// Every entry where disk and index differ.
pub fn differing(c: &Connection, folder: &str) -> Result<BTreeSet<EntryId>> {
    let mut q = c.prepare(
        "SELECT e.entry_id FROM entry e LEFT JOIN library l USING (entry_id) WHERE e.folder_id=?1 AND
         CASE WHEN e.deleted_at IS NULL
              THEN l.entry_id IS NULL OR l.name IS NOT e.name OR l.parent_id IS NOT e.parent_id OR l.content_hash IS NOT e.content_hash
              ELSE l.entry_id IS NOT NULL END",
    )?;
    Ok(q.query_map([folder], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
}

/// Damaged files for which a good copy has arrived.
fn healing<F: Fs>(
    fs: &F,
    c: &Connection,
    folder: &str,
    later: &HashMap<EntryId, (u32, i64)>,
) -> Result<Vec<Action>> {
    let ids: Vec<String> = c
        .prepare_cached(
            "SELECT l.entry_id FROM library l JOIN entry e USING (entry_id)
             WHERE l.damaged=1 AND l.folder_id=?1 AND e.deleted_at IS NULL AND e.content_hash=l.content_hash
             AND e.name=l.name AND e.parent_id IS l.parent_id",
        )?
        .query_map([folder], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let st = LibState { c, folder };
    let mut out = Vec::new();
    for id in ids {
        let (Some(base), Some(path), Some(e)) =
            (st.base(&id)?, st.base_path(Some(&id))?, index::entry(c, &id)?)
        else {
            continue;
        };
        let hash = base.content.expect("a file has content");
        let Some(source) = source(fs, c, folder, &hash)?.filter(|_| !later.contains_key(&id)) else {
            continue;
        };
        let to = To {
            path: path.clone(),
            parent: base.parent.clone(),
            name: base.name.clone(),
            content: base.content,
            mtime: e.mtime,
        };
        out.push(Action {
            id,
            kind: base.kind,
            from: Some(From { path, base }),
            to: Some(to),
            source: Some(source),
        });
    }
    Ok(out)
}

fn is_healing(a: &Action) -> bool {
    match (&a.from, &a.to) {
        (Some(f), Some(t)) => a.source.is_some() && f.base.content == t.content,
        _ => false,
    }
}
