//! Holds back a mass change that looks like an accident or an attack, until somebody says what it is
//! (docs/protocol.md §6.5).
//!
//! It concerns one computer in one folder, and there only replacing and deleting files of the suspicious
//! kind. Everything else goes on, also for that computer. A held operation is `rejected`, which every version
//! of the app takes as something to try again later, so no app has to know about this.

use crate::{
    app::{App, lock},
    db::Tx,
    error::{ApiError, Result},
    event::Event,
    index::{self, Commit, Entry},
    ops::Call,
    problems::Problem,
    rewind,
    shelf::locate,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    io::Read,
};
use trove_core::{
    hash::Hash,
    id::{self, EntryId},
    proto::{Kind, Op},
    time,
};

/// How far back changes count together. Files that are newer than this may come and go freely.
const WINDOW: i64 = 3_600_000;
/// So many files that turned from something readable into something that is not.
const DAMAGED: usize = 50;
const CHANGED: usize = 1000;
const DELETED: usize = 1000;
/// Enough if it is more than half of all files in the folder.
const DELETED_HALF: usize = 100;
/// After an answer, a computer has this long from when it is back to do what it was asked about.
const LAPSE: i64 = 3 * WINDOW;

/// New names from this long before are taken back too.
const RENAMES: i64 = 600_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Class {
    Damaged,
    Changed,
    Deleted,
}

impl Class {
    fn name(self) -> &'static str {
        ["damaged", "changed", "deleted"][self as usize]
    }
}

/// Whether a hold of a kind is about such an operation. A computer that damages files is not trusted to
/// delete any.
fn covers(kind: &str, class: Class) -> bool {
    match kind {
        "damaged" => class != Class::Changed,
        "changed" => class != Class::Deleted,
        _ => class == Class::Deleted,
    }
}

/// An operation that went through.
#[derive(Clone)]
pub struct Passed {
    at: i64,
    entry: EntryId,
    class: Class,
    /// The folder's last change before its batch.
    seq: i64,
}

/// What went through lately, by device and folder. A restart forgets it, and the count starts again.
pub type Recent = HashMap<(String, String), Vec<Passed>>;

struct Hold {
    id: String,
    kind: String,
    allowed: Option<bool>,
    seen_at: Option<i64>,
}

impl Hold {
    /// Whether nothing has to be asked about such an operation, because that was done, unless the answer
    /// was no. Then the next mass change is a new question.
    fn settles(&self, class: Class) -> bool {
        self.allowed != Some(false) && covers(&self.kind, class)
    }
}

pub enum Verdict {
    Go,
    Hold,
    /// Do it, and undo it at once. The computer then gets the old state like any other change.
    Undo,
}

pub struct Guard {
    device: String,
    folder: String,
    recent: Vec<Passed>,
    /// Files that would lose their format.
    damaged: HashSet<EntryId>,
    classes: HashMap<EntryId, Class>,
    holds: Vec<Hold>,
    seq: i64,
    passed: Vec<Passed>,
}

/// Whether the first bytes are those of a text or of a well-known format. What is encrypted looks like neither.
fn readable(head: &[u8]) -> bool {
    const KNOWN: &[(usize, &[u8])] = &[
        (0, b"PK"),
        (0, b"%PDF"),
        (0, b"\xff\xd8\xff"),
        (0, b"\x89PNG"),
        (0, b"GIF8"),
        (0, b"RIFF"),
        (0, b"FORM"),
        (4, b"ftyp"),
        (4, b"moov"),
        (4, b"mdat"),
        (0, b"ID3"),
        (0, b"\xff\xfb"),
        (0, b"\xff\xf3"),
        (0, b"\xff\xf2"),
        (0, b"\xff\xf1"),
        (0, b"\xff\xf9"),
        (0, b"OggS"),
        (0, b"fLaC"),
        (0, b"\x1a\x45\xdf\xa3"),
        (0, b"\x00\x00\x01\xba"),
        (0, b"\x00\x00\x01\xb3"),
        (0, b"\x00\x00\x01\x00"),
        (0, b"\x1f\x8b"),
        (0, b"BZh"),
        (0, b"\xfd7zXZ"),
        (0, b"7z\xbc\xaf"),
        (0, b"Rar!"),
        (0, b"\x28\xb5\x2f\xfd"),
        (0, b"\xd0\xcf\x11\xe0"),
        (0, b"SQLite format 3"),
        (0, b"II*\0"),
        (0, b"MM\0*"),
        (0, b"BM"),
        (0, b"8BPS"),
        (0, b"\x7fELF"),
        (0, b"MZ"),
        (0, b"\xcf\xfa\xed\xfe"),
        (0, b"\xca\xfe\xba\xbe"),
        (0, b"\xff\xfe"),
        (0, b"\xfe\xff"),
        (0, b"wOF"),
        (0, b"!<arch>"),
    ];
    if KNOWN.iter().any(|(at, m)| head.get(*at..).is_some_and(|h| h.starts_with(m))) {
        return true;
    }
    let text = match std::str::from_utf8(head) {
        Ok(t) => t,
        // The last letter may be cut in two.
        Err(e) if e.error_len().is_none() => std::str::from_utf8(&head[..e.valid_up_to()]).unwrap_or(""),
        Err(_) => return false,
    };
    !text.is_empty() && !text.chars().any(|c| c.is_control() && !"\t\n\r\x0c\x1b\x08".contains(c))
}

/// Whether a file loses its format when its content changes from one to the other.
fn damages(app: &App, folder: &str, old: &Hash, new: &Hash) -> Result<bool> {
    let Ok(disk) = app.disk(folder) else { return Ok(false) };
    let head = |hash: &Hash| -> Result<Option<Vec<u8>>> {
        let Some(p) = app.db.read(|c| locate(&*disk, c, folder, hash))? else { return Ok(None) };
        let Ok(f) = disk.open_file(&p.path) else { return Ok(None) };
        let mut head = Vec::new();
        Ok(f.take(4096).read_to_end(&mut head).is_ok().then_some(head))
    };
    Ok(head(old)?.is_some_and(|h| readable(&h)) && head(new)?.is_some_and(|h| !readable(&h)))
}

/// What is known before a batch is committed. It reads a little of each changed file, so the database is not
/// locked meanwhile.
pub fn look(app: &App, folder: &str, device: &str, ops: &[Op], now: i64) -> Result<Guard> {
    let key = (device.to_string(), folder.to_string());
    let recent: Vec<Passed> = {
        let mut all = lock(&app.recent);
        all.retain(|_, v| {
            v.retain(|p| p.at > now - WINDOW);
            !v.is_empty()
        });
        all.get(&key).cloned().unwrap_or_default()
    };
    let mut damaged = HashSet::new();
    for op in ops {
        if let Op::Modify { entry_id, base_content, data } = op
            && damages(app, folder, base_content, &data.content_hash)?
        {
            damaged.insert(entry_id.clone());
        }
    }
    Ok(Guard {
        device: key.0,
        folder: key.1,
        recent,
        damaged,
        classes: HashMap::new(),
        holds: vec![],
        seq: 0,
        passed: vec![],
    })
}

fn holds(c: &Connection, folder: &str, device: &str) -> Result<Vec<Hold>> {
    let mut q = c.prepare_cached(
        "SELECT hold_id, kind, allowed, seen_at FROM hold WHERE folder_id=?1 AND device_id=?2 ORDER BY hold_id",
    )?;
    let rows = q.query_map([folder, device], |r| {
        Ok(Hold { id: r.get(0)?, kind: r.get(1)?, allowed: r.get(2)?, seen_at: r.get(3)? })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn remove(c: &Connection, hold: &str) -> Result<()> {
    c.execute("DELETE FROM hold_item WHERE hold_id=?1", [hold])?;
    c.execute("DELETE FROM hold WHERE hold_id=?1", [hold])?;
    Ok(())
}

/// The file that an operation would destroy, and what would take its place.
fn target<'a>(op: &'a Op, e: &Entry) -> Option<Option<&'a Hash>> {
    let (base, new) = match op {
        Op::Modify { base_content, data, .. } => (base_content, Some(&data.content_hash)),
        Op::Delete { base_content: Some(b), .. } => (b, None),
        _ => return None,
    };
    // In a conflict both are kept anyway.
    let hit = e.kind == Kind::File && e.deleted_at.is_none() && e.content == Some(*base);
    (hit && e.content.as_ref() != new).then_some(new)
}

impl Guard {
    /// Looks at a batch as a whole, so that a mass change is noticed before any of it is done.
    pub fn open(&mut self, tx: &mut Tx, folder: &index::Folder, ops: &[Op]) -> Result<()> {
        let c = tx.c;
        self.seq =
            c.query_row("SELECT ifnull(max(rev),0) FROM entry WHERE folder_id=?1", [&self.folder], |r| {
                r.get(0)
            })?;
        for h in holds(c, &self.folder, &self.device)? {
            match (h.allowed, h.seen_at) {
                (Some(_), None) => {
                    c.execute("UPDATE hold SET seen_at=?2 WHERE hold_id=?1", params![h.id, tx.now])?;
                }
                (Some(_), Some(t)) if tx.now - t > LAPSE => {
                    remove(c, &h.id)?;
                    continue;
                }
                _ => {}
            }
            self.holds.push(h);
        }
        let mut count: HashMap<Class, usize> = HashMap::new();
        self.recent.iter().for_each(|p| *count.entry(p.class).or_default() += 1);
        let mut since = c.prepare_cached(
            "SELECT at FROM change WHERE entry_id=?1 AND kind IN ('create','modify','restore') ORDER BY seq DESC LIMIT 1",
        )?;
        for op in ops {
            let id = op.entry_id();
            let Some(e) = index::entry(c, id)?.filter(|e| e.folder == self.folder) else { continue };
            let Some(new) = target(op, &e) else { continue };
            let class = match new {
                None => Class::Deleted,
                Some(_) if self.damaged.contains(id) => Class::Damaged,
                Some(_) => Class::Changed,
            };
            // What came only just now is work in progress, or a copy that was not wanted after all.
            let at: i64 = since.query_row([id], |r| r.get(0)).optional()?.unwrap_or(0);
            if class != Class::Damaged && at > tx.now - WINDOW {
                continue;
            }
            if self.answered(c, id, new)?.is_some() {
                continue;
            }
            self.classes.insert(id.clone(), class);
            if !self.holds.iter().any(|h| h.settles(class)) {
                *count.entry(class).or_default() += 1;
            }
        }
        let n = |c| count.get(&c).copied().unwrap_or(0);
        let deleted = n(Class::Deleted);
        let half = || -> Result<bool> {
            let live: i64 = c.query_row(
                "SELECT count(*) FROM entry WHERE folder_id=?1 AND deleted_at IS NULL AND type='file'",
                [&self.folder],
                |r| r.get(0),
            )?;
            let gone = self.recent.iter().filter(|p| p.class == Class::Deleted).count();
            Ok(deleted * 2 > live as usize + gone)
        };
        let deletes = deleted >= DELETED || (deleted >= DELETED_HALF && half()?);
        if n(Class::Damaged) >= DAMAGED {
            self.start(tx, folder, Class::Damaged)?;
        } else if n(Class::Changed) + n(Class::Damaged) >= CHANGED {
            self.start(tx, folder, Class::Changed)?;
        }
        if deletes {
            self.start(tx, folder, Class::Deleted)?;
        }
        Ok(())
    }

    /// The answer about a held change, if this is it.
    fn answered(&self, c: &Connection, entry: &str, new: Option<&Hash>) -> Result<Option<&Hold>> {
        let mut q = c.prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM hold_item WHERE hold_id=?1 AND entry_id=?2 AND content_hash IS ?3 AND passed=0)",
        )?;
        for h in self.holds.iter().filter(|h| h.allowed.is_some()) {
            if q.query_row(params![h.id, entry, new.map(|h| &h.0[..])], |r| r.get(0))? {
                return Ok(Some(h));
            }
        }
        Ok(None)
    }

    fn start(&mut self, tx: &mut Tx, folder: &index::Folder, class: Class) -> Result<()> {
        let kind = class.name();
        // One that was answered covers what comes after it too, for a while.
        if self.holds.iter().any(|h| h.settles(class)) {
            return Ok(());
        }
        let id = id::new("hld_", tx.now);
        let (mine, rest): (Vec<_>, Vec<_>) =
            std::mem::take(&mut self.recent).into_iter().partition(|p| covers(kind, p.class));
        self.recent = rest;
        let seq = mine.iter().map(|p| p.seq).min().unwrap_or(self.seq);
        tx.c.execute(
            "INSERT INTO hold (hold_id, folder_id, device_id, kind, since_seq, created_at) VALUES (?1,?2,?3,?4,?5,?6)",
            params![id, self.folder, self.device, kind, seq, tx.now],
        )?;
        for p in &mine {
            tx.c.prepare_cached("INSERT OR IGNORE INTO hold_item VALUES (?1,?2,NULL,1)")?
                .execute([&id, &p.entry])?;
        }
        let what = match class {
            Class::Damaged => "many files turned into something unreadable",
            Class::Changed => "very many files were changed",
            Class::Deleted => "very many files were deleted",
        };
        let msg = format!("Held back changes to {}{}, because {what} at once", folder.name, tx.who.from());
        let ev = Event::new("folder.held", msg).folder(&folder.id, &folder.name);
        tx.event(ev.data(json!({"hold_id": id, "kind": kind})))?;
        self.holds.push(Hold { id, kind: kind.into(), allowed: None, seen_at: None });
        Ok(())
    }

    /// Whether an operation on a file may go on.
    pub fn judge(&mut self, tx: &Tx, op: &Op, e: &Entry) -> Result<Verdict> {
        let c = tx.c;
        if e.kind == Kind::Dir {
            // It is not empty only because of what is held in it.
            let held = self.holds.iter().any(|h| h.allowed.is_none() && covers(&h.kind, Class::Deleted));
            let hold = held && matches!(op, Op::Delete { .. }) && index::has_children(c, &e.id)?;
            return Ok(if hold { Verdict::Hold } else { Verdict::Go });
        }
        let Some(new) = target(op, e) else { return Ok(Verdict::Go) };
        if let Some(h) = self.answered(c, &e.id, new)? {
            c.prepare_cached("DELETE FROM hold_item WHERE hold_id=?1 AND entry_id=?2")?
                .execute([&h.id, &e.id])?;
            return Ok(if h.allowed == Some(true) { Verdict::Go } else { Verdict::Undo });
        }
        let new = new.map(|h| &h.0[..]);
        let Some(class) = self.classes.get(&e.id).copied() else { return Ok(Verdict::Go) };
        if let Some(h) = self.holds.iter().find(|h| h.allowed.is_none() && covers(&h.kind, class)) {
            c.prepare_cached(
                "INSERT INTO hold_item VALUES (?1,?2,?3,0) ON CONFLICT DO UPDATE SET content_hash=?3, passed=0",
            )?
            .execute(params![h.id, e.id, new])?;
            return Ok(Verdict::Hold);
        }
        if !self.holds.iter().any(|h| h.allowed == Some(true) && covers(&h.kind, class)) {
            self.passed.push(Passed { at: tx.now, entry: e.id.clone(), class, seq: self.seq });
        }
        Ok(Verdict::Go)
    }

    /// Remembers what went through, once it is committed.
    pub fn done(self, app: &App) {
        let mut all = lock(&app.recent);
        let mut v = self.recent;
        v.extend(self.passed);
        // One file counts once.
        let mut seen = HashSet::new();
        v.retain(|p| seen.insert(p.entry.clone()));
        if v.is_empty() {
            all.remove(&(self.device, self.folder));
        } else {
            all.insert((self.device, self.folder), v);
        }
    }
}

struct Row {
    id: String,
    folder: String,
    folder_name: String,
    device: String,
    device_name: String,
    kind: String,
    seq: i64,
    created_at: i64,
}

/// The holds that wait for an answer.
fn waiting(c: &Connection) -> Result<Vec<(Row, String)>> {
    let mut q = c.prepare_cached(
        "SELECT hold_id, h.folder_id, f.name, h.device_id, d.name, h.kind, since_seq, h.created_at, d.key_id
         FROM hold h JOIN folder f USING (folder_id) JOIN device d USING (device_id)
         WHERE allowed IS NULL AND f.removed_at IS NULL AND d.revoked_at IS NULL ORDER BY hold_id",
    )?;
    let rows = q.query_map([], |r| {
        let row = Row {
            id: r.get(0)?,
            folder: r.get(1)?,
            folder_name: r.get(2)?,
            device: r.get(3)?,
            device_name: r.get(4)?,
            kind: r.get(5)?,
            seq: r.get(6)?,
            created_at: r.get(7)?,
        };
        Ok((row, r.get(8)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Those that the caller may answer: about their own computers, in folders they own, or all for an admin.
fn mine(call: &Call, c: &Connection) -> Result<Vec<Row>> {
    let w = call.who();
    let mut out = Vec::new();
    for (r, key) in waiting(c)? {
        if w.admin() || key == w.key_id || w.role(c, &r.folder)?.as_deref() == Some("owner") {
            out.push(r);
        }
    }
    Ok(out)
}

pub fn list_holds(call: &Call, c: &Connection) -> Result<Value> {
    let mut items = Vec::new();
    for r in mine(call, c)? {
        let n: i64 = c.query_row("SELECT count(*) FROM hold_item WHERE hold_id=?1", [&r.id], |r| r.get(0))?;
        let some: Vec<String> = c
            .prepare_cached("SELECT entry_id FROM hold_item WHERE hold_id=?1 LIMIT 20")?
            .query_map([&r.id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut paths = Vec::new();
        for id in some {
            if let Some(e) = index::entry(c, &id)? {
                paths.push(index::path(c, e.parent.as_deref(), &e.name)?);
            }
        }
        items.push(json!({
            "hold_id": r.id, "folder_id": r.folder, "folder_name": r.folder_name, "device_id": r.device,
            "device_name": r.device_name, "kind": r.kind, "files": n, "paths": paths,
            "created_at": time::format(r.created_at),
        }));
    }
    Ok(json!({"items": items, "next": null}))
}

pub fn answer_hold(call: &Call, tx: &mut Tx) -> Result<Value> {
    let r = mine(call, tx.c)?
        .into_iter()
        .find(|r| r.id == call.need("hold_id"))
        .ok_or_else(|| ApiError::not_found("open question"))?;
    let allow = call.need("answer") == "allow";
    let f = index::folder(tx.c, &r.folder)?.ok_or_else(|| ApiError::not_found("folder"))?;
    tx.c.execute("UPDATE hold SET allowed=?2 WHERE hold_id=?1", params![r.id, allow])?;
    let ids: Vec<EntryId> =
        tx.c.prepare("SELECT entry_id FROM hold_item WHERE hold_id=?1")?
            .query_map([&r.id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
    // What went through before it was noticed comes back now. The rest does when the computer tries again.
    let back = if allow {
        0
    } else {
        let mut seqs = vec![r.seq];
        if r.kind != "deleted" {
            // Ransomware gives files other names too, and those arrive before the new contents do.
            seqs.insert(0, rewind::seq_at(tx.c, &r.folder, r.created_at - RENAMES)?.min(r.seq));
        }
        rewind::undo(&mut Commit::new(tx, f.clone())?, &ids, &r.device, &seqs)?
    };
    tx.c.execute("DELETE FROM hold_item WHERE hold_id=?1 AND passed=1", [&r.id])?;
    let did = if allow { "let through" } else { "undid" };
    let msg = format!(
        "{} {did} the held changes to {} from {}, {} files",
        tx.who.label(),
        r.folder_name,
        r.device_name,
        ids.len()
    );
    let data = json!({"hold_id": r.id, "kind": r.kind, "answer": call.need("answer"), "files": ids.len()});
    tx.event(Event::new("folder.answered", msg).folder(&f.id, &f.name).data(data))?;
    // The computer looks at the folder again when it hears this.
    tx.fx.heads.insert(f.id);
    Ok(json!({"files": ids.len(), "restored_now": back}))
}

/// For the alerts. Names of files stay out of it.
pub fn problems(_: &App, c: &Connection, _: i64) -> Result<Vec<Problem>> {
    let mut out = Vec::new();
    for (r, _) in waiting(c)? {
        let n: i64 = c.query_row("SELECT count(*) FROM hold_item WHERE hold_id=?1", [&r.id], |r| r.get(0))?;
        let what = match r.kind.as_str() {
            "damaged" => "became unreadable, which is what ransomware does",
            "deleted" => "were deleted",
            _ => "were changed",
        };
        out.push(Problem {
            kind: "change_held",
            about: r.id,
            serious: true,
            wait: 0,
            title: "Many files changed at once",
            text: format!(
                "{n} files in {} {what}, all at once on {}. Trove has held this back, so the server still has the files as they were. Open Trove to say whether it was meant.",
                r.folder_name, r.device_name
            ),
            detail: None,
        });
    }
    Ok(out)
}

/// Forgets questions that nobody can answer any more, and answers that nobody came back for.
pub fn prune(tx: &Tx) -> Result<()> {
    let old: Vec<String> =
        tx.c.prepare(
            "SELECT hold_id FROM hold JOIN folder USING (folder_id) JOIN device USING (device_id)
             WHERE folder.removed_at IS NOT NULL OR device.revoked_at IS NOT NULL OR seen_at<?1",
        )?
        .query_map([tx.now - LAPSE], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    old.iter().try_for_each(|h| remove(tx.c, h))
}

#[cfg(test)]
mod tests {
    use super::readable;

    #[test]
    fn formats() {
        for ok in [
            &b"hello"[..],
            "Gr\u{fc}\u{df}e".as_bytes(),
            &"Gr\u{fc}".as_bytes()[..3],
            b"\xff\xd8\xff\xe0",
            b"PK\x03\x04",
            b"\0\0\0\x20ftypisom",
        ] {
            assert!(readable(ok), "{ok:?}");
        }
        let mut noise = [0u8; 4096];
        blake3::Hasher::new().update(b"x").finalize_xof().fill(&mut noise);
        assert!(!readable(&noise) && !readable(b"") && !readable(&[0; 100]));
    }
}
