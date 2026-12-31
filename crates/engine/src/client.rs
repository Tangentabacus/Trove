//! One folder on a device that reaches the index through an API (docs/protocol.md §7.2).
//!
//! This is the loop itself, in four steps: pull, prepare, push and apply. Transfers, timers and the
//! storage of the state are the business of the caller.

use crate::{
    Issue, Result,
    apply::{self, From, Get, Outcome},
    fs::{FileKind, Fs, STAGING, Stat, join, split},
    plan::plan,
    record::{fix, record},
    scan::{Diff, Marks, Options, Seen, scan},
    state::{Base, MemState, OUTSIDE, Remote, State},
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use trove_core::{
    hash::{Content, Hash, MAX_FILE_SIZE},
    id::EntryId,
    name,
    proto::{Batch, BatchResponse, Change, ChangePage, Kind, Op},
};

/// The server, as far as the loop is concerned. `None` means no answer arrived.
pub trait Api {
    fn list_changes(&mut self, cursor: &str) -> Option<ChangePage>;
    fn submit(&mut self, batch: &Batch) -> Option<BatchResponse>;
}

/// How far a folder has come.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Position {
    pub cursor: String,
    /// `remote` has to reach this before anything is applied.
    pub need: i64,
    pub batch: u64,
}

impl Default for Position {
    fn default() -> Position {
        Position { cursor: "0".into(), need: 0, batch: 0 }
    }
}

/// A batch that was sent, and what is needed to understand the answer.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Outbox {
    pub batch: Batch,
    pub seen: HashMap<EntryId, Seen>,
    pub gone: Vec<EntryId>,
}

/// What survives a restart. Everything between two calls of [`Client`] has to be saved as one.
pub trait Store: State {
    fn position(&self) -> Result<Position>;
    fn set_position(&mut self, p: &Position) -> Result<()>;
    fn outbox(&self) -> Result<Option<Outbox>>;
    fn set_outbox(&mut self, o: Option<&Outbox>) -> Result<()>;
    /// Entries whose disk state may differ from `remote`.
    fn pending(&self) -> Result<Vec<EntryId>>;
    fn add_pending(&mut self, id: &str) -> Result<()>;
    fn del_pending(&mut self, id: &str) -> Result<()>;
    fn put_change(&mut self, c: Change) -> Result<()>;
    /// Whether `remote` has this content anywhere.
    fn on_server(&self, hash: &Hash) -> Result<bool>;
    /// Whether the server may have lost the content that this entry has here.
    fn precious(&self, id: &str) -> Result<bool>;
    /// See [`State::skipped`]. [`Client::skip`] does the rest of what a change needs.
    fn set_skipped(&mut self, ids: HashSet<EntryId>) -> Result<()>;
}

/// Everything in memory, for tests.
#[derive(Clone, Default)]
pub struct Saved {
    pub st: MemState,
    pub position: Position,
    pub pending: BTreeSet<EntryId>,
    contents: HashMap<Hash, Content>,
    outbox: Option<Outbox>,
}

impl State for Saved {
    fn base(&self, id: &str) -> Result<Option<Base>> {
        self.st.base(id)
    }
    fn base_children(&self, parent: Option<&str>) -> Result<Vec<Base>> {
        self.st.base_children(parent)
    }
    fn base_child(&self, parent: Option<&str>, name_key: &str) -> Result<Option<Base>> {
        self.st.base_child(parent, name_key)
    }
    fn base_child_count(&self, parent: Option<&str>) -> Result<usize> {
        self.st.base_child_count(parent)
    }
    fn base_by_file_id(&self, file_id: &[u8]) -> Result<Vec<Base>> {
        self.st.base_by_file_id(file_id)
    }
    fn remote(&self, id: &str) -> Result<Option<Remote>> {
        self.st.remote(id)
    }
    fn content(&self, hash: &Hash) -> Result<Option<Content>> {
        Ok(self.contents.get(hash).cloned())
    }
    fn top(&self) -> Option<&str> {
        self.st.top()
    }
    fn skipped(&self) -> Option<&HashSet<EntryId>> {
        self.st.skipped()
    }
    fn remote_children(&self, id: &str) -> Result<Vec<EntryId>> {
        self.st.remote_children(id)
    }
    fn put_base(&mut self, b: Base) -> Result<()> {
        self.st.put_base(b)
    }
    fn del_base(&mut self, id: &str) -> Result<()> {
        self.st.del_base(id)
    }
}

impl Store for Saved {
    fn position(&self) -> Result<Position> {
        Ok(self.position.clone())
    }
    fn set_position(&mut self, p: &Position) -> Result<()> {
        self.position = p.clone();
        Ok(())
    }
    fn outbox(&self) -> Result<Option<Outbox>> {
        Ok(self.outbox.clone())
    }
    fn set_outbox(&mut self, o: Option<&Outbox>) -> Result<()> {
        self.outbox = o.cloned();
        Ok(())
    }
    fn pending(&self) -> Result<Vec<EntryId>> {
        Ok(self.pending.iter().cloned().collect())
    }
    fn add_pending(&mut self, id: &str) -> Result<()> {
        self.pending.insert(id.into());
        Ok(())
    }
    fn del_pending(&mut self, id: &str) -> Result<()> {
        self.pending.remove(id);
        Ok(())
    }
    fn put_change(&mut self, c: Change) -> Result<()> {
        if let (Some(h), Some(size), Some(blocks)) = (c.content_hash, c.size, &c.blocks) {
            self.contents.insert(h, Content { hash: h, size, blocks: blocks.clone() });
        }
        self.st.remote.insert(c.entry_id.clone(), remote_of(c));
        Ok(())
    }
    fn on_server(&self, hash: &Hash) -> Result<bool> {
        Ok(self.st.remote.values().any(|r| r.content == Some(*hash)))
    }
    fn precious(&self, _: &str) -> Result<bool> {
        Ok(false)
    }
    fn set_skipped(&mut self, ids: HashSet<EntryId>) -> Result<()> {
        self.st.skipped = ids;
        Ok(())
    }
}

pub fn remote_of(c: Change) -> Remote {
    Remote {
        id: c.entry_id,
        parent: c.parent_id,
        name: c.name,
        kind: c.kind,
        content: c.content_hash,
        mtime: c.mtime.unwrap_or(0),
        deleted: c.deleted,
    }
}

/// What a look at the disk left to do.
#[derive(Default)]
pub struct Found {
    pub issues: Vec<Issue>,
    /// To look at again soon.
    pub again: Marks,
    /// Files that are still being written.
    pub unsettled: Vec<String>,
    /// For [`Client::tend`].
    pub tend: Vec<EntryId>,
    /// Files that were changed while part of them is online only. They have to be complete to be read.
    pub incomplete: Vec<String>,
    /// Files that are online only and belong to nothing. See [`Diff::stale`].
    pub stale: Vec<String>,
}

/// A content that an entry needs.
pub struct Want<'a> {
    pub entry: &'a Remote,
    pub hash: &'a Hash,
    /// Where it has to be, in staging.
    pub part: String,
    /// The file that it will replace.
    pub old: Option<&'a From>,
    /// If it is known. Only on-demand folders need it.
    pub size: Option<u64>,
    /// Where a new file will go, in an on-demand folder.
    pub to: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Tended {
    /// All is well, or it is not for now.
    Done,
    /// Another program has it open.
    Busy,
    /// The user wants this file here, and it is not yet. Its size comes with it.
    Fill(String, u64),
}

#[derive(Default)]
pub struct Applied {
    /// How many entries were brought up to date.
    pub done: usize,
    /// Directories where the disk is not as expected.
    pub look: Marks,
    /// Contents that are not here yet.
    pub wanted: Vec<(EntryId, Hash)>,
    pub failed: Vec<(EntryId, Issue)>,
    /// What happened to which files, for people to read.
    pub news: Vec<(&'static str, String)>,
    /// Entries that are as the server has them, and whether they are new here. For [`Client::tend`].
    pub settled: Vec<(EntryId, bool)>,
    /// Old files in staging, for [`Client::clear`].
    pub old: Vec<String>,
}

/// What did not get through with a batch.
pub struct Pushed {
    pub refused: Vec<Issue>,
    /// Contents that the server turned out not to have.
    pub missing: Vec<Hash>,
    /// Entries whose change is part of a mass change that waits for an answer (docs/protocol.md §6.5).
    pub held: Vec<EntryId>,
}

pub struct Client<F: Fs, S: Store = Saved> {
    pub fs: F,
    pub saved: S,
    /// Whether the last look was for someone who may only read, so that nothing new here is ever sent.
    reader: bool,
}

pub fn seq(cursor: &str) -> i64 {
    cursor.split('-').next().and_then(|s| s.parse().ok()).unwrap_or(0)
}

/// Where replaced files go that the server may not have.
pub const KEPT: &str = ".trove/kept";

impl<F: Fs, S: Store> Client<F, S> {
    pub fn new(fs: F, saved: S) -> Client<F, S> {
        Client { fs, saved, reader: false }
    }

    pub fn idle(&self) -> Result<bool> {
        Ok(self.saved.outbox()?.is_none() && self.saved.pending()?.is_empty())
    }

    /// Puts the disk in order after a start, clean or not.
    pub fn restart(&mut self, now_ms: i64) -> Result<()> {
        let (st, fs) = (&self.saved, &self.fs);
        let forget = apply::recover(fs, st, |id, path, hash, done| {
            // The server has every content that `remote` or `base` ever named.
            let known = done || st.on_server(hash)? || st.base(id)?.is_some_and(|b| b.content == Some(*hash));
            if known {
                fs.remove(path)?;
                return Ok(true);
            }
            if st.base(id)?.is_some() {
                return Ok(false);
            }
            // That the entry is gone was written down, and only its old file is left. It must not come back
            // into the folder. No content is known for it any more, so it is kept.
            let _ = fs.mkdir(KEPT);
            fs.unmark(path);
            Ok(fs.rename(path, &format!("{KEPT}/{now_ms}-{id}-file")).is_ok())
        })?;
        for id in forget {
            self.saved.del_base(&id)?;
            self.saved.add_pending(&id)?;
        }
        // What was on its way out may be gone already, with `base` still listing it. If the server gets it back
        // or the user wants its directory again before the next scan, it would look like a deletion made here.
        let mut left = Vec::new();
        for id in self.saved.pending()? {
            let out = self.saved.remote(&id)?.is_some_and(|r| r.deleted) || self.saved.hidden(&id)?;
            if out
                && let Some(path) = self.saved.base_path(Some(&id))?
                && matches!(self.fs.stat(&path), Ok(None))
            {
                left.push(id);
            }
        }
        for id in left {
            self.forget(&id)?;
        }
        Ok(())
    }

    /// Reads news from the server. Returns whether it got to the end.
    pub fn pull(&mut self, api: &mut impl Api, pages: usize) -> Result<bool> {
        let mut at = self.saved.position()?;
        for _ in 0..pages {
            let Some(page) = api.list_changes(&at.cursor) else { return Ok(false) };
            for c in page.changes {
                let id = c.entry_id.clone();
                self.saved.add_pending(&id)?;
                let before = self.saved.hidden(&id)?;
                self.saved.put_change(c)?;
                if self.saved.hidden(&id)? != before {
                    self.stir(&id)?;
                }
            }
            at.cursor = page.cursor;
            self.saved.set_position(&at)?;
            if !page.has_more {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Chooses the directories that this device leaves out (docs/protocol.md §7.6). The next rounds take them
    /// off this disk, or bring them back. Returns whether that is a change.
    pub fn skip(&mut self, ids: impl IntoIterator<Item = EntryId>) -> Result<bool> {
        let mut new: HashSet<EntryId> = ids.into_iter().collect();
        if self.saved.top().is_some() {
            new.insert(OUTSIDE.into());
        }
        let old = self.saved.skipped().cloned().unwrap_or_default();
        let changed: Vec<EntryId> = new.symmetric_difference(&old).cloned().collect();
        if changed.is_empty() {
            return Ok(false);
        }
        self.saved.set_skipped(new)?;
        // Nothing was here before the top level was chosen, so there is nothing to look at again for that.
        for id in changed.into_iter().filter(|id| id != OUTSIDE) {
            self.stir(&id)?;
        }
        Ok(true)
    }

    /// Looks again at an entry that began or ceased to be left out, and at everything in it.
    fn stir(&mut self, id: &str) -> Result<()> {
        let back = !self.saved.hidden(id)?;
        let mut todo = vec![id.to_string()];
        // Between two pages of news, directories can be inside each other.
        let mut done = HashSet::new();
        while let Some(id) = todo.pop() {
            if !done.insert(id.clone()) || back && self.saved.skipped().is_some_and(|s| s.contains(&id)) {
                continue;
            }
            // After a crash, `base` can have files that were just taken off this disk. From now on their
            // absence would look like a deletion.
            if back && self.saved.base(&id)?.is_some() {
                let path = self.saved.base_path(Some(&id))?;
                if path.is_none_or(|p| matches!(self.fs.stat(&p), Ok(None))) {
                    self.forget(&id)?;
                }
            }
            self.saved.add_pending(&id)?;
            todo.extend(self.saved.remote_children(&id)?);
        }
        Ok(())
    }

    /// Whether nothing in a directory will ever be sent, so that waiting for it to become empty is no use.
    fn stays_here(&self, id: &str, dir: &str) -> Result<bool> {
        for l in self.fs.list(dir).unwrap_or_default() {
            let Ok(n) = l.name else { continue };
            if name::ignored(&n) || !name::valid(&n) {
                continue;
            }
            let Ok(m) = l.meta else { return Ok(false) };
            if self.saved.base_child(Some(id), &name::key(&n))?.is_some_and(|b| b.name == n) {
                continue;
            }
            let stays = match m.kind {
                FileKind::Other | FileKind::Away => true,
                FileKind::File => self.reader || m.stat.size > MAX_FILE_SIZE,
                FileKind::Dir => self.reader || self.saved.name_is_hidden(Some(id), &name::key(&n))?,
            };
            if !stays {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Looks at the disk. What is gone from a directory that is left out here is not gone for the others:
    /// that is how it looks after a crash while it was taken off this disk.
    fn look(&mut self, marks: &Marks, opt: &Options) -> Result<Diff> {
        loop {
            let mut diff = scan(&self.fs, &self.saved, marks, opt)?;
            if self.saved.skipped().is_none_or(HashSet::is_empty) {
                return Ok(diff);
            }
            // First all questions, then the changes, because the answers depend on `base`.
            let (mut gone, mut left) = (Vec::new(), Vec::new());
            for id in std::mem::take(&mut diff.gone) {
                if self.saved.hidden(&id)? { left.push(id) } else { gone.push(id) }
            }
            diff.gone = gone;
            let going: HashSet<EntryId> = left.iter().cloned().collect();
            let mut again = false;
            for id in &left {
                // Something in it was moved elsewhere on this disk. As a move it could wait forever for a name
                // that the directory still has in `base`, so it becomes a new item where it is now.
                again |= self.saved.base_children(Some(id))?.iter().any(|b| !going.contains(&b.id));
                self.forget(id)?;
            }
            if !again {
                return Ok(diff);
            }
        }
    }

    /// Scans, plans a batch and saves it, unless one is still waiting for its answer. `stuck` holds back
    /// items that failed before, by path. `upload` says whether the server has the content of a file by now.
    pub fn prepare(
        &mut self,
        marks: &Marks,
        opt: &Options,
        most: usize,
        mut stuck: impl FnMut(&Op, &str) -> bool,
        mut upload: impl FnMut(&F, &Content, &str) -> bool,
    ) -> Result<Found> {
        if self.saved.outbox()?.is_some() {
            return Ok(Found { again: marks.clone(), ..Found::default() });
        }
        self.reader = false;
        let mut diff = self.look(marks, opt)?;
        for b in &diff.restat {
            // Restats of moved files keep the old place until the move is recorded.
            self.saved.put_base(b.clone())?;
        }
        let mut found = Found {
            issues: std::mem::take(&mut diff.issues),
            again: std::mem::take(&mut diff.retry),
            unsettled: std::mem::take(&mut diff.unsettled),
            tend: std::mem::take(&mut diff.tend),
            incomplete: std::mem::take(&mut diff.incomplete),
            stale: std::mem::take(&mut diff.stale),
        };
        if diff.is_clean() {
            return Ok(found);
        }
        let mut ready: HashMap<Hash, bool> = HashMap::new();
        let mut ops = plan(&self.saved, &diff, |op| {
            let path = diff.seen.get(op.entry_id()).map_or("", |s| &s.path);
            if stuck(op, path) {
                return true;
            }
            let Some(d) = op.data() else { return false };
            let c = Content { hash: d.content_hash, size: d.size, blocks: d.blocks.clone() };
            // Several files may have the same content. All of them wait for it, but the answer is one for all.
            let known = ready.get(&d.content_hash).copied();
            let now = if known == Some(true) { true } else { upload(&self.fs, &c, path) };
            !*ready.entry(d.content_hash).or_insert(now)
        })?;
        if ops.len() > most {
            ops.truncate(most);
            found.again.merge(marks.clone());
        }
        if !ops.is_empty() {
            let mut at = self.saved.position()?;
            // Rises even if the saved state is an old one that was brought back.
            at.batch = (at.batch + 1).max(opt.now_ms.max(0) as u64);
            self.saved.set_position(&at)?;
            let about: BTreeSet<&EntryId> =
                ops.iter().map(Op::entry_id).chain(diff.moved.iter().map(|m| &m.id)).collect();
            let seen = about.into_iter().filter_map(|id| Some((id.clone(), diff.seen.get(id)?.clone())));
            let seen = seen.collect();
            self.saved.set_outbox(Some(&Outbox {
                batch: Batch { batch: at.batch, ops },
                seen,
                gone: diff.gone,
            }))?;
        }
        Ok(found)
    }

    pub fn outgoing(&self) -> Result<Option<Batch>> {
        Ok(self.saved.outbox()?.map(|o| o.batch))
    }

    /// Forgets a batch that the server did not and will not commit. What was in it is found again.
    pub fn discard(&mut self) -> Result<()> {
        self.saved.set_outbox(None)
    }

    /// The batch as the server has to see it, for which the top level here may be a directory.
    fn as_sent(&self, b: &Batch) -> Batch {
        let mut b = b.clone();
        if let Some(top) = self.saved.top() {
            for op in &mut b.ops {
                if let Op::Create { parent_id, .. } | Op::Move { parent_id, .. } = op {
                    parent_id.get_or_insert_with(|| top.into());
                }
            }
        }
        b
    }

    /// Sends the batch, if there is one. `None` means that no answer arrived.
    pub fn push(&mut self, api: &mut impl Api) -> Result<Option<Pushed>> {
        let Some(o) = self.saved.outbox()? else { return Ok(None) };
        let Some(answer) = api.submit(&self.as_sent(&o.batch)) else { return Ok(None) };
        self.saved.set_outbox(None)?;
        let diff = Diff { seen: o.seen, gone: o.gone, ..Diff::default() };
        let st = &mut self.saved;
        let rec = record(st, &diff, &o.batch.ops, &answer.results, &mut HashMap::new())?;
        for id in &rec.touched {
            st.add_pending(id)?;
        }
        let mut at = st.position()?;
        at.need = at.need.max(seq(&answer.cursor));
        st.set_position(&at)?;
        let fs = &self.fs;
        // The server has the content, so the duplicate can go.
        for id in fix(fs, st, &diff, rec.fixes, |path, _| Ok(fs.remove(path)?))? {
            st.del_base(&id)?;
            st.add_pending(&id)?;
        }
        for id in &rec.touched {
            // The directory was forgotten after this was sent, because it is not on this disk any more.
            if let Some(Base { parent: Some(p), .. }) = self.saved.base(id)?
                && self.saved.base(&p)?.is_none()
            {
                self.forget(id)?;
            }
        }
        let refused = rec.issues.into_iter().map(|(_, i)| i).collect();
        Ok(Some(Pushed { refused, missing: rec.missing, held: rec.held }))
    }

    /// Deletes the old files of a round, once what [`Client::apply`] changed in `saved` is safely written down.
    /// Until then they show, after a crash, that it was not the user who replaced or deleted something.
    pub fn clear(&self, old: Vec<String>) {
        for p in old {
            // It may have become impossible to delete. It is in staging, and goes at the next start.
            let _ = self.fs.remove(&p);
        }
    }

    /// Applies what is ready. `skip` leaves out entries that cannot be done yet. `fetch` puts a content
    /// into staging, or says why not.
    pub fn apply(
        &mut self,
        now_ms: i64,
        mut skip: impl FnMut(&str) -> bool,
        mut fetch: impl FnMut(&F, &Want) -> Get,
    ) -> Result<Applied> {
        let at = self.saved.position()?;
        if self.saved.outbox()?.is_some() || seq(&at.cursor) < at.need {
            return Ok(Applied::default());
        }
        let (fs, st) = (&self.fs, &mut self.saved);
        let mut pending = st.pending()?;
        pending.retain(|id| !skip(id));
        let demand = fs.on_demand();
        let sel = apply::select(fs, st, pending, |entry, old, hash| {
            let part = join(STAGING, &format!("{hash}.part"));
            let size = if demand { st.content(hash)?.map(|c| c.size) } else { None };
            let dir = if demand && old.is_none() { st.base_path(entry.parent.as_deref())? } else { None };
            let to = dir.map(|d| join(&d, &entry.name));
            Ok(fetch(fs, &Want { entry, hash, part, old, size, to }))
        })?;
        for id in &sel.settled {
            st.del_pending(id)?;
        }
        for id in &sel.forget {
            st.del_base(id)?;
            st.add_pending(id)?;
        }
        let leftover = sel.leftover;
        let mut out = Applied {
            done: sel.settled.len() + sel.forget.len(),
            look: sel.look,
            wanted: sel.wanted,
            failed: vec![],
            news: vec![],
            settled: vec![],
            old: vec![],
        };
        if demand {
            out.settled.extend(sel.settled.iter().map(|id| (id.clone(), false)));
        }
        for (id, path) in sel.unstorable {
            let why = "This computer cannot store a file with this name";
            out.failed.push((id, Issue::new("name_unsupported", &path, why)));
        }
        for Outcome { action, result, retired, strayed } in apply::execute(fs, sel.actions) {
            let here = |r: &apply::Retired| !matches!(fs.stat(&r.path), Ok(Some(m)) if m.cloud.online);
            let precious = retired.as_ref().is_some_and(here) && st.precious(&action.id)?;
            match result {
                Ok(b) => {
                    if demand && b.is_some() {
                        out.settled.push((action.id.clone(), action.from.is_none()));
                    }
                    match b {
                        Some(b) => st.put_base(b)?,
                        None => st.del_base(&action.id)?,
                    }
                    out.done += 1;
                    // What the user left out themselves is no news.
                    if action.kind == Kind::File && !st.hidden(&action.id)? {
                        let what = match (&action.from, &action.to) {
                            (None, Some(t)) => Some(("arrived", &t.path)),
                            (Some(_), Some(t)) if action.source.is_some() => Some(("updated", &t.path)),
                            (Some(_), Some(t)) => Some(("moved", &t.path)),
                            (Some(f), None) => Some(("removed", &f.path)),
                            (None, None) => None,
                        };
                        out.news.extend(what.map(|(w, p)| (w, p.clone())));
                    }
                }
                Err(i) => {
                    if let Some(f) = &action.from {
                        out.look.dirs.insert(f.base.parent.clone());
                    }
                    if retired.is_some() {
                        // It got as far as replacing the file, so a scan has to find what is there now.
                        st.del_base(&action.id)?;
                    } else if let Some(b) = strayed {
                        st.put_base(b)?;
                    }
                    out.failed.push((action.id.clone(), i));
                }
            }
            if let Some(r) = retired {
                let name = action.from.as_ref().map_or("file", |f| &f.base.name);
                let kept = precious && {
                    let _ = fs.mkdir(KEPT);
                    fs.unmark(&r.path);
                    fs.rename(&r.path, &format!("{KEPT}/{now_ms}-{}-{name}", action.id)).is_ok()
                };
                if !kept {
                    out.old.push(r.path);
                }
            }
        }
        // Files on their way out of such a directory go first. If they cannot, one of them may need the very name
        // that the directory has.
        let still = out.done == 0 && out.failed.is_empty() && out.wanted.is_empty();
        for (id, path) in leftover {
            let empty = self.saved.base_child_count(Some(&id))? == 0;
            if (empty || still) && self.stays_here(&id, &path)? {
                // From now on it is a directory of the user's own. The next look says that it does not sync, or
                // sends it as a new one if it was deleted on the server and not left out here.
                let parent = self.saved.base(&id)?.and_then(|b| b.parent);
                out.look.dirs.insert(parent);
                self.forget(&id)?;
                out.done += 1;
            }
        }
        Ok(out)
    }

    /// Tells the system about an item in an on-demand folder: that the server has it, so that its space may be
    /// freed. Also does what the user asked for it. The mark is what every later freeing relies on, so it goes
    /// only on what is exactly as the server has it.
    pub fn tend(&mut self, id: &str, new: bool) -> Result<Tended> {
        let (fs, st) = (&self.fs, &mut self.saved);
        let (Some(b), Some(r)) = (st.base(id)?, st.remote(id)?) else { return Ok(Tended::Done) };
        if r.deleted || r.content != b.content || st.precious(id)? {
            return Ok(Tended::Done);
        }
        let Some(path) = st.base_path(Some(id))? else { return Ok(Tended::Done) };
        let Ok(Some(m)) = fs.stat(&path) else { return Ok(Tended::Done) };
        let is_dir = b.kind.is_dir();
        // Something else is there now, or it was changed. A scan finds out.
        if is_dir != (m.kind == crate::fs::FileKind::Dir) || (!is_dir && !m.stat.unchanged(&b.stat)) {
            return Ok(Tended::Done);
        }
        let mut c = m.cloud;
        let above = || matches!(fs.stat(split(&path).0), Ok(Some(m)) if m.cloud.keep);
        let keep = (new || !c.marked) && !c.keep && !c.free && above();
        let mut stat = None;
        let done = (|| -> std::io::Result<()> {
            if !c.marked || !c.in_sync || keep {
                stat = Some(fs.mark(&path, &m.stat, b.content.as_ref(), keep)?);
                c.keep |= keep;
            }
            if c.free {
                stat = Some(fs.free(&path)?);
            }
            Ok(())
        })();
        if let Some(stat) = stat.filter(|_| !is_dir) {
            st.put_base(Base { stat, ..b })?;
        }
        match done {
            Err(e) if e.kind() == std::io::ErrorKind::ResourceBusy => Ok(Tended::Busy),
            // It stays an ordinary file, which is not wrong. The next full comparison tries again.
            Err(_) => Ok(Tended::Done),
            Ok(()) if !is_dir && c.keep && c.online => Ok(Tended::Fill(path, m.stat.size)),
            Ok(()) => Ok(Tended::Done),
        }
    }

    /// For someone who may only read: puts back what was changed here, and keeps the change beside it
    /// under another name (docs/protocol.md §7.5). Files that were added are left alone.
    pub fn revert(&mut self, marks: &Marks, opt: &Options) -> Result<Found> {
        self.reader = true;
        let mut diff = scan(&self.fs, &self.saved, marks, opt)?;
        for b in &diff.restat {
            self.saved.put_base(b.clone())?;
        }
        let mut found = Found {
            issues: std::mem::take(&mut diff.issues),
            again: std::mem::take(&mut diff.retry),
            unsettled: std::mem::take(&mut diff.unsettled),
            tend: std::mem::take(&mut diff.tend),
            incomplete: std::mem::take(&mut diff.incomplete),
            stale: std::mem::take(&mut diff.stale),
        };
        let why = "You can read this folder but not change it, so this stays on this computer only";
        for n in &diff.new {
            if n.kind == Kind::File {
                found.issues.push(Issue::new("read_only", &diff.seen[&n.id].path, why));
            }
        }
        for m in &diff.modified {
            // Under a new name it is a file that was added here.
            let path = &diff.seen[&m.id].path;
            let (dir, name) = split(path);
            let taken: BTreeSet<String> = self.fs.names(dir)?.iter().map(|n| name::key(n)).collect();
            let free =
                name::free_conflict(name, false, |c| Ok::<_, crate::Error>(taken.contains(&name::key(c))))?;
            match self.fs.rename(path, &join(dir, &free)) {
                Ok(()) => {
                    self.forget(&m.id)?;
                    found.issues.push(Issue::new("read_only", &join(dir, &free), why));
                }
                Err(e) => found.issues.push(Issue::from_io(path, &e)),
            }
        }
        // Where they went, they count as added.
        for id in diff.moved.iter().map(|m| &m.id).chain(&diff.gone) {
            self.forget(id)?;
        }
        Ok(found)
    }

    fn forget(&mut self, id: &str) -> Result<()> {
        // What is in a directory goes with it, or `base` would have it at no place that exists.
        let mut todo = vec![id.to_string()];
        while let Some(id) = todo.pop() {
            todo.extend(self.saved.base_children(Some(&id))?.into_iter().map(|b| b.id));
            self.saved.del_base(&id)?;
            self.saved.add_pending(&id)?;
        }
        Ok(())
    }
}

/// Whether a file is as it was.
pub fn untouched<F: Fs>(fs: &F, path: &str, stat: &Stat) -> bool {
    matches!(fs.stat(path), Ok(Some(m)) if m.stat.same_times(stat))
}
