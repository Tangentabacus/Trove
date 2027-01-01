//! Sharing a single file or directory (docs/keys.md §2).
//!
//! To the person it is shared with, a share is a small folder with an ID of its own, `shr_…`, which starts at
//! the shared item. `enter` turns that ID into the real folder and a `Scope`, and every lookup in files.rs
//! stays inside the scope. Operations that do not know about scopes are refused.

use crate::{
    auth::{denied, role_rank},
    db::Tx,
    error::{ApiError, Result},
    event::Event,
    files::{entry_json, entry_or_top, folder_of},
    folders::key_label,
    index::{self, Entry, Folder},
    keys::at,
    ops::{Call, Operation},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use trove_core::{id, proto::Kind};

/// What works inside a share. The role that each needs is the one it needs on a folder.
const INSIDE: &[&str] = &[
    "list_entries",
    "get_entry",
    "list_versions",
    "create_content_link",
    "download_file",
    "create_directory",
    "upload_file",
    "move_entry",
    "delete_entry",
    "restore_entry",
    "purge_entry",
    "list_shares",
    "set_share",
    "remove_share",
];

/// The part of a folder that a request may touch.
#[derive(Clone, Debug)]
pub struct Scope {
    pub id: String,
    pub folder: String,
    /// The shared item, or `None` for a whole folder.
    pub root: Option<Entry>,
    pub role: String,
    pub download: bool,
}

pub fn is_share(id: &str) -> bool {
    id.starts_with("shr_")
}

impl Scope {
    /// What paths start from: the shared directory, or the directory that holds the shared file.
    pub fn top(&self) -> Option<&str> {
        self.root
            .as_ref()
            .and_then(|r| if r.kind == Kind::Dir { Some(&r.id) } else { r.parent.as_ref() })
            .map(|s| s.as_str())
    }
    pub fn one_file(&self) -> Option<&Entry> {
        self.root.as_ref().filter(|r| r.kind == Kind::File)
    }
    pub fn is_root(&self, id: &str) -> bool {
        self.root.as_ref().is_some_and(|r| r.id == id)
    }
    /// Whether an entry is inside. A shared directory is not inside itself, but a shared file is.
    pub fn holds(&self, c: &Connection, e: &Entry) -> Result<bool> {
        if e.folder != self.folder {
            return Ok(false);
        }
        match &self.root {
            None => Ok(true),
            Some(r) if r.kind == Kind::File => Ok(e.id == r.id),
            Some(r) => Ok(e.id != r.id && above(c, e.parent.as_deref())?.contains(&r.id)),
        }
    }
    pub fn no_download() -> ApiError {
        denied("role", "download", "Downloading is turned off for what was shared with you.".into())
    }
}

/// A directory and everything it is in, innermost first.
fn above(c: &Connection, id: Option<&str>) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut next = id.map(String::from);
    let mut q = c.prepare_cached("SELECT parent_id FROM entry WHERE entry_id=?1")?;
    while let Some(id) = next.filter(|_| out.len() < 10_000) {
        next = q.query_row([&id], |r| r.get(0))?;
        out.push(id);
    }
    Ok(out)
}

/// The scope of a share, while it and the shared item exist.
pub fn resolve(c: &Connection, key: &str, id: &str) -> Result<Option<Scope>> {
    let row: Option<(String, String, String, bool)> = c
        .prepare_cached(
            "SELECT folder_id, entry_id, role, download FROM share JOIN folder USING (folder_id)
             WHERE share_id=?1 AND key_id=?2 AND removed_at IS NULL",
        )?
        .query_row([id, key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .optional()?;
    let Some((folder, entry, role, download)) = row else { return Ok(None) };
    let root = match entry.as_str() {
        "" => None,
        e => match index::entry(c, e)?.filter(|e| e.deleted_at.is_none()) {
            Some(e) => Some(e),
            None => return Ok(None),
        },
    };
    Ok(Some(Scope { id: id.into(), folder, root, role, download }))
}

/// Checks a request that names a share where others name a folder.
pub fn enter(c: &Connection, op: &Operation, key: &str, id: &str) -> Result<Scope> {
    let s = resolve(c, key, id)?.ok_or_else(|| ApiError::not_found("shared item"))?;
    let need = op.who.role().filter(|_| INSIDE.contains(&op.name)).ok_or_else(|| {
        ApiError::invalid(format!("{} works on whole folders and not on something shared from one", op.name))
    })?;
    if role_rank(&s.role) < role_rank(need) {
        return Err(denied(
            "role",
            need,
            format!("This was shared with you as {}, and that needs {need}.", s.role),
        ));
    }
    if op.name == "download_file" && !s.download {
        return Err(Scope::no_download());
    }
    Ok(s)
}

/// Whether a move would put something that must not be downloaded where the same person may download it.
pub fn leaks(c: &Connection, s: &Scope, key: &str, to: Option<&str>) -> Result<bool> {
    if s.download {
        return Ok(false);
    }
    let mut q = c.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM share WHERE key_id=?1 AND folder_id=?2 AND entry_id=?3 AND download=1)",
    )?;
    for d in above(c, to)? {
        if q.query_row([key, &s.folder, &d], |r| r.get(0))? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The shares of a key, for its open pages: share → (folder, role, download).
pub type Held = std::collections::BTreeMap<String, (String, String, bool)>;
pub fn held(c: &Connection, key: &str) -> Result<Held> {
    let mut q = c.prepare_cached(
        "SELECT share_id, folder_id, role, download FROM share JOIN folder USING (folder_id) WHERE key_id=?1 AND removed_at IS NULL",
    )?;
    let rows = q.query_map([key], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?))))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn list_people(call: &Call, c: &Connection) -> Result<Value> {
    let w = call.who();
    let may_share: bool = w.admin()
        || c.query_row(
            "SELECT EXISTS (SELECT 1 FROM access JOIN folder USING (folder_id) WHERE key_id=?1 AND role='owner' AND removed_at IS NULL)
             OR EXISTS (SELECT 1 FROM share s JOIN folder USING (folder_id) WHERE key_id=?1 AND role='owner' AND removed_at IS NULL
               AND (s.entry_id='' OR EXISTS (SELECT 1 FROM entry e WHERE e.entry_id=s.entry_id AND e.deleted_at IS NULL)))",
            [&w.key_id],
            |r| r.get(0),
        )?;
    if !may_share {
        return Err(denied(
            "role",
            "owner",
            "Only people who can share something see who else is here.".into(),
        ));
    }
    let mut q = c.prepare(
        "SELECT key_id, label FROM key WHERE revoked_at IS NULL AND key_id<>?1 AND key_id<>?2
         AND scopes NOT LIKE '%\"super\"%' ORDER BY label COLLATE NOCASE",
    )?;
    let rows = q.query_map([crate::db::SERVER_KEY, &call.who().key_id], |r| {
        Ok(json!({"key_id": r.get::<_, String>(0)?, "label": r.get::<_, String>(1)?}))
    })?;
    Ok(json!({"items": rows.collect::<rusqlite::Result<Vec<_>>>()?, "next": null}))
}

pub fn list_shared(call: &Call, c: &Connection) -> Result<Value> {
    let w = call.who();
    let mut q = c.prepare(
        "SELECT share_id, label, share.created_at, folder.name FROM share JOIN folder USING (folder_id) JOIN key ON key.key_id=shared_by
         WHERE share.key_id=?1 AND removed_at IS NULL ORDER BY share.created_at DESC",
    )?;
    let rows: Vec<(String, String, i64, String)> = q
        .query_map([&w.key_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut items = Vec::new();
    for (id, by, when, folder) in rows {
        let Some(s) = resolve(c, &w.key_id, &id)? else { continue };
        // Someone who has the whole folder finds it there.
        if w.role(c, &s.folder)?.is_some_and(|r| role_rank(&r) >= role_rank(&s.role)) {
            continue;
        }
        let mut v = json!({
            "folder_id": id, "entry_id": null, "name": folder, "type": "dir", "role": s.role, "download": s.download,
            "shared_by": by, "shared_at": at(Some(when)),
        });
        if let Some(e) = &s.root {
            v["entry_id"] = e.id.as_str().into();
            v["name"] = e.name.as_str().into();
            v["type"] = e.kind.as_str().into();
            if e.kind == Kind::File {
                v["size"] = e.size.into();
                v["mtime"] = at(Some(e.mtime));
            }
        }
        items.push(v);
    }
    Ok(json!({"items": items, "next": null}))
}

pub fn list_shares(call: &Call, c: &Connection) -> Result<Value> {
    let f = folder_of(call, c)?;
    let one = call.has("entry_id").then(|| entry_or_top(call, c)).transpose()?;
    let over = match &one {
        Some(e) => above(c, Some(&e.id))?,
        None => vec![],
    };
    let mut q = c.prepare(
        "SELECT s.share_id, s.entry_id, s.key_id, k.label, s.role, s.download, s.created_at, b.label
         FROM share s JOIN key k USING (key_id) JOIN key b ON b.key_id=s.shared_by
         WHERE s.folder_id=?1 AND s.entry_id<>'' AND k.revoked_at IS NULL ORDER BY k.label COLLATE NOCASE, s.created_at",
    )?;
    let rows: Vec<(String, Value)> = q
        .query_map([&f.id], |r| {
            Ok((
                r.get(1)?,
                json!({
                    "share_id": r.get::<_, String>(0)?, "key_id": r.get::<_, String>(2)?, "label": r.get::<_, String>(3)?,
                    "role": r.get::<_, String>(4)?, "download": r.get::<_, bool>(5)?, "shared_at": at(Some(r.get(6)?)),
                    "shared_by": r.get::<_, String>(7)?,
                }),
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut items = Vec::new();
    for (entry, mut v) in rows {
        if one.is_some() && !over.contains(&entry) {
            continue;
        }
        let Some(e) = index::entry(c, &entry)?.filter(|e| e.deleted_at.is_none()) else { continue };
        let inside = match &call.scope {
            Some(s) => s.is_root(&e.id) || s.holds(c, &e)?,
            None => true,
        };
        if inside {
            let shown = entry_json(c, call.scope.as_ref(), &e)?;
            v["entry_id"] = shown["entry_id"].clone();
            v["type"] = shown["type"].clone();
            v["path"] = shown["path"].clone();
            items.push(v);
        }
    }
    Ok(json!({"items": items, "next": null}))
}

pub type Before = Option<(String, bool)>;
/// The role in a share and whether it allows downloads, before a change.
pub fn before(c: &Connection, folder: &str, entry: &str, key: &str) -> Result<Before> {
    Ok(c.query_row(
        "SELECT role, download FROM share WHERE folder_id=?1 AND entry_id=?2 AND key_id=?3",
        [folder, entry, key],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()?)
}

/// Writes a share, whatever there was before. `entry` is empty for a whole folder.
pub fn put(
    tx: &mut Tx,
    folder: &str,
    entry: &str,
    key: &str,
    role: &str,
    download: bool,
    by: &str,
) -> Result<()> {
    tx.c.execute(
        "INSERT INTO share (share_id, folder_id, entry_id, key_id, role, download, shared_by, created_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8) ON CONFLICT (key_id, folder_id, entry_id) DO UPDATE SET role=?5, download=?6",
        params![id::new("shr_", tx.now), folder, entry, key, role, download, by, tx.now],
    )?;
    tx.fx.access.insert(key.into());
    Ok(())
}

pub fn drop_share(tx: &mut Tx, folder: &str, entry: &str, key: &str) -> Result<Before> {
    let was = before(tx.c, folder, entry, key)?;
    if was.is_some() {
        tx.c.execute(
            "DELETE FROM share WHERE folder_id=?1 AND entry_id=?2 AND key_id=?3",
            [folder, entry, key],
        )?;
        tx.fx.access.insert(key.into());
    }
    Ok(was)
}

fn event(
    kind: &'static str,
    f: &Folder,
    c: &Connection,
    e: &Entry,
    msg: String,
    data: Value,
) -> Result<Event> {
    let mut ev = Event::new(kind, msg).folder(&f.id, &f.name).data(data);
    (ev.entry_id, ev.path) = (Some(e.id.clone()), Some(index::path(c, e.parent.as_deref(), &e.name)?));
    Ok(ev)
}

fn shown(b: &Before) -> Value {
    b.as_ref().map_or(Value::Null, |(r, d)| json!({"role": r, "download": d}))
}

pub fn set_share(call: &Call, tx: &mut Tx) -> Result<Value> {
    let (f, e) = (folder_of(call, tx.c)?, entry_or_top(call, tx.c)?);
    let (key, role, me) = (call.need("key_id"), call.need("role"), &call.who().key_id);
    let download = !call.has("download") || call.flag("download");
    if e.deleted_at.is_some() {
        return Err(ApiError::invalid("It is deleted. Restore it first."));
    }
    if key == me {
        return Err(ApiError::invalid("You cannot share something with yourself."));
    }
    // Nobody hands on more than they have.
    if download && call.scope.as_ref().is_some_and(|s| !s.download) {
        return Err(Scope::no_download());
    }
    let label = key_label(tx.c, key)?;
    let was = before(tx.c, &f.id, &e.id, key)?;
    let now = Some((role.to_string(), download));
    if was != now {
        put(tx, &f.id, &e.id, key, role, download, me)?;
        let less = if download { "" } else { ", without downloading" };
        // The name and not the path, because the person may not see what it is in.
        let msg = format!("{} shared {} with {label} as {role}{less}", tx.who.label(), e.name);
        let data = json!({"target_key_id": key, "before": shown(&was), "after": shown(&now)});
        tx.event(event("share.set", &f, tx.c, &e, msg, data)?)?;
    }
    Ok(json!({"entry_id": e.id, "key_id": key, "label": label, "role": role, "download": download}))
}

pub fn remove_share(call: &Call, tx: &mut Tx) -> Result<Value> {
    let (f, e) = (folder_of(call, tx.c)?, entry_or_top(call, tx.c)?);
    let key = call.need("key_id");
    let label = key_label(tx.c, key)?;
    let was = drop_share(tx, &f.id, &e.id, key)?;
    if was.is_some() {
        let msg = format!("{} stopped sharing {} with {label}", tx.who.label(), e.name);
        let data = json!({"target_key_id": key, "before": shown(&was)});
        tx.event(event("share.removed", &f, tx.c, &e, msg, data)?)?;
    }
    Ok(json!({}))
}
