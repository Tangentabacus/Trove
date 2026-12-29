//! One folder on a device that reaches the index through an API (docs/protocol.md §7.2).
//!
//! Transfers, timers and storage of the state come with the client in Phase 2. This is the loop itself.

use crate::{
    Issue, Result,
    apply::{self, Outcome, Source},
    fs::{Fs, STAGING, join},
    plan::plan,
    record::{fix, record},
    scan::{Diff, Marks, Options, scan},
    state::{MemState, Remote, State},
};
use std::collections::{BTreeSet, HashMap};
use trove_core::{
    hash::{Content, Hash},
    id::EntryId,
    proto::{Batch, BatchResponse, ChangePage, Op},
};

/// The server, as far as the loop is concerned. `None` means no answer arrived.
pub trait Api {
    fn list_changes(&mut self, cursor: &str) -> Option<ChangePage>;
    fn submit(&mut self, batch: &Batch) -> Option<BatchResponse>;
}

/// A batch that was sent, and what it was made from.
#[derive(Clone)]
struct Outbox {
    batch: Batch,
    diff: Diff,
}

/// What survives a restart. In Phase 2 this lives in SQLite.
#[derive(Clone)]
pub struct Saved {
    pub st: MemState,
    pub cursor: String,
    pub need: i64,
    pub batch: u64,
    pub pending: BTreeSet<EntryId>,
    outbox: Option<Outbox>,
}

pub struct Client<F: Fs> {
    pub fs: F,
    pub saved: Saved,
    pub issues: Vec<Issue>,
}

fn seq(cursor: &str) -> i64 {
    cursor.split('-').next().and_then(|s| s.parse().ok()).unwrap_or(0)
}

impl<F: Fs> Client<F> {
    pub fn new(fs: F) -> Client<F> {
        let saved = Saved {
            st: MemState::default(),
            cursor: "0".into(),
            need: 0,
            batch: 0,
            pending: BTreeSet::new(),
            outbox: None,
        };
        Client { fs, saved, issues: vec![] }
    }

    pub fn idle(&self) -> bool {
        self.saved.outbox.is_none() && self.saved.pending.is_empty()
    }

    /// After a crash.
    pub fn restart(&mut self) -> Result<()> {
        let st = &self.saved.st;
        let fs = &self.fs;
        let forget = apply::recover(fs, st, |id, path, hash| {
            // The server has every content that `remote` or `base` ever named.
            let known = st.remote.values().any(|r| r.content == Some(*hash))
                || st.base(id)?.is_some_and(|b| b.content == Some(*hash));
            if known {
                fs.remove(path)?;
            }
            Ok(known)
        })?;
        for id in forget {
            self.saved.st.del_base(&id)?;
            self.saved.pending.insert(id);
        }
        Ok(())
    }

    pub fn pull(&mut self, api: &mut impl Api, pages: usize) -> bool {
        for _ in 0..pages {
            let Some(page) = api.list_changes(&self.saved.cursor) else { return false };
            for c in page.changes {
                self.saved.pending.insert(c.entry_id.clone());
                let r = Remote {
                    id: c.entry_id.clone(),
                    parent: c.parent_id,
                    name: c.name,
                    kind: c.kind,
                    content: c.content_hash,
                    mtime: c.mtime.unwrap_or(0),
                    deleted: c.deleted,
                };
                self.saved.st.remote.insert(c.entry_id, r);
            }
            self.saved.cursor = page.cursor;
            if !page.has_more {
                return true;
            }
        }
        false
    }

    /// Scans, plans a batch and saves it, unless one is still waiting for its answer. `upload` says
    /// whether the server has the content of a file by now.
    pub fn prepare(
        &mut self,
        now_ms: i64,
        mut stuck: impl FnMut(&Op) -> bool,
        mut upload: impl FnMut(&F, &Content, &str) -> bool,
    ) -> Result<()> {
        if self.saved.outbox.is_some() {
            return Ok(());
        }
        let opt = Options { settle_ms: 0, ..Options::new(now_ms) };
        let diff = scan(&self.fs, &self.saved.st, &Marks::everything(), &opt)?;
        self.issues = diff.issues.clone();
        for b in &diff.restat {
            // Restats of moved files keep the old place until the move is recorded.
            self.saved.st.put_base(b.clone())?;
        }
        let mut ready: HashMap<Hash, bool> = HashMap::new();
        let mut ops = plan(&self.saved.st, &diff, |op| {
            if stuck(op) {
                return true;
            }
            let Some(d) = op.data() else { return false };
            let path = &diff.seen[op.entry_id()].path;
            let c = Content { hash: d.content_hash, size: d.size, blocks: d.blocks.clone() };
            !*ready.entry(d.content_hash).or_insert_with(|| upload(&self.fs, &c, path))
        })?;
        ops.truncate(1000);
        if !ops.is_empty() {
            self.saved.batch += 1;
            self.saved.outbox = Some(Outbox { batch: Batch { batch: self.saved.batch, ops }, diff });
        }
        Ok(())
    }

    pub fn outgoing(&self) -> Option<&Batch> {
        self.saved.outbox.as_ref().map(|o| &o.batch)
    }

    pub fn push(&mut self, api: &mut impl Api) -> Result<()> {
        let Some(o) = &self.saved.outbox else { return Ok(()) };
        let Some(answer) = api.submit(&o.batch) else { return Ok(()) };
        let o = self.saved.outbox.take().expect("checked above");
        let st = &mut self.saved.st;
        let rec = record(st, &o.diff, &o.batch.ops, &answer.results, &mut HashMap::new())?;
        self.saved.pending.extend(rec.touched);
        self.saved.need = self.saved.need.max(seq(&answer.cursor));
        let fs = &self.fs;
        // The server has the content, so the duplicate can go.
        for id in fix(fs, st, &o.diff, rec.fixes, |path, _| Ok(fs.remove(path)?))? {
            st.del_base(&id)?;
            self.saved.pending.insert(id);
        }
        Ok(())
    }

    /// Applies what is ready. `fetch` puts a content into staging and says whether it could.
    pub fn apply(&mut self, mut fetch: impl FnMut(&F, &Hash, &str) -> bool) -> Result<()> {
        if self.saved.outbox.is_some() || seq(&self.saved.cursor) < self.saved.need {
            return Ok(());
        }
        let fs = &self.fs;
        let sel = apply::select(fs, &self.saved.st, self.saved.pending.iter().cloned(), |hash| {
            let part = join(STAGING, &format!("{hash}.part"));
            Ok(fetch(fs, hash, &part).then_some(Source::Take(part)))
        })?;
        for id in &sel.settled {
            self.saved.pending.remove(id);
        }
        for id in &sel.forget {
            self.saved.st.del_base(id)?;
        }
        for Outcome { action, result, retired, strayed } in apply::execute(fs, sel.actions) {
            match result {
                Ok(Some(b)) => self.saved.st.put_base(b)?,
                Ok(None) => self.saved.st.del_base(&action.id)?,
                Err(i) => {
                    if retired.is_some() {
                        // It got as far as replacing the file, so a scan has to find what is there now.
                        self.saved.st.del_base(&action.id)?;
                    } else if let Some(b) = strayed {
                        self.saved.st.put_base(b)?;
                    }
                    self.issues.push(i);
                }
            }
            if let Some(r) = retired {
                fs.remove(&r.path)?;
            }
        }
        Ok(())
    }
}
