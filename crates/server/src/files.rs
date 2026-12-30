//! Files for people, scripts and agents (docs/api.md §6).

use crate::{
    app::{Link, lock},
    config::DAY,
    db::Tx,
    error::{ApiError, Code, Result},
    http::percent_encode,
    index::{self, Commit, Entry, Folder, available, has_children, live_at},
    keys::at,
    ops::Call,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use trove_core::{
    hash::Hash,
    id::{self, EntryId},
    name,
    proto::{Data, Kind, Op, OpResult, Status},
    secret,
};

pub fn folder_of(call: &Call, c: &Connection) -> Result<Folder> {
    index::folder(c, call.need("folder_id"))?.ok_or_else(|| ApiError::not_found("folder"))
}

/// The entry that a request names, live or deleted.
pub fn entry_of(call: &Call, c: &Connection) -> Result<Entry> {
    entry_in(call, c, call.need("entry_id"))
}

/// An entry of the folder that a request names.
fn entry_in(call: &Call, c: &Connection, id: &str) -> Result<Entry> {
    index::entry(c, id)?
        .filter(|e| e.folder == call.need("folder_id"))
        .ok_or_else(|| ApiError::not_found("file or directory"))
}

pub fn entry_json(c: &Connection, e: &Entry) -> Result<Value> {
    let mut v = json!({
        "entry_id": e.id, "folder_id": e.folder, "parent_id": e.parent, "name": e.name, "type": e.kind.as_str(),
        "path": index::path(c, e.parent.as_deref(), &e.name)?, "rev": e.rev,
    });
    if e.kind == Kind::File {
        v["size"] = e.size.into();
        v["mtime"] = at(Some(e.mtime));
        v["content_hash"] = json!(e.content);
    }
    if let Some(d) = e.deleted_at {
        v["deleted_at"] = at(Some(d));
    }
    Ok(v)
}

/// `/Taxes/2026` → its names. Slashes at either end do not matter.
pub fn split_path(path: &str) -> Result<Vec<&str>> {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    if let Some(bad) = parts.iter().find(|p| !name::valid(p) || name::ignored(p)) {
        return Err(ApiError::invalid(format!("{bad:?} cannot be used as a name")));
    }
    if parts.len() > name::MAX_DEPTH {
        return Err(ApiError::invalid("The path is too deep"));
    }
    Ok(parts)
}

/// The live entry at a path. `None` is the top level.
pub fn at_path(c: &Connection, folder: &str, path: &str) -> Result<Option<Entry>> {
    let mut here: Option<Entry> = None;
    for part in split_path(path)? {
        let parent = here.as_ref().map(|e| e.id.as_str());
        let next = live_at(c, folder, parent, part)?;
        here = Some(next.ok_or_else(|| ApiError::new(Code::NotFound, format!("There is no {path}.")))?);
    }
    Ok(here)
}

fn retention(call: &Call) -> i64 {
    call.app.config().retention_days * DAY
}

pub fn list_entries(call: &Call, c: &Connection) -> Result<Value> {
    let folder = call.need("folder_id");
    if call.has("parent_id") && call.has("path") {
        return Err(ApiError::invalid("Give parent_id or path, and not both"));
    }
    let parent = match (call.text("parent_id"), call.text("path")) {
        (Some(id), _) => Some(
            index::entry(c, id)?
                .filter(|e| e.folder == folder && e.kind == Kind::Dir)
                .ok_or_else(|| ApiError::not_found("directory"))?,
        ),
        (_, Some(p)) => at_path(c, folder, p)?,
        _ => None,
    };
    if parent.as_ref().is_some_and(|e| e.kind == Kind::File) {
        return Err(ApiError::invalid("That is a file and not a directory"));
    }
    let limit = call.whole("limit").unwrap_or(100);
    let (deleted, recursive) = (call.flag("deleted"), call.flag("recursive"));
    let pid = parent.as_ref().map(|e| e.id.as_str());
    let find = call.text("q").map(name::key);
    let page = call.text("page");
    let state = if deleted {
        // Only what can still be brought back.
        "deleted_at>?5 AND (type='dir' OR EXISTS (SELECT 1 FROM version v WHERE v.entry_id=entry.entry_id AND v.content_hash=entry.content_hash))"
    } else {
        "deleted_at IS NULL AND ?5 IS NOT NULL"
    };
    let place = match (recursive, pid, deleted) {
        (true, None, _) => "?2 IS NULL",
        (true, Some(_), _) => {
            "entry_id IN (WITH RECURSIVE sub(id) AS (SELECT entry_id FROM entry WHERE parent_id=?2 UNION
             SELECT e.entry_id FROM entry e JOIN sub ON e.parent_id=sub.id) SELECT id FROM sub)"
        }
        (false, Some(_), _) => "parent_id=?2",
        // The trash shows a deleted directory once, and not everything that was in it.
        (false, None, true) => {
            "?2 IS NULL AND (parent_id IS NULL OR (SELECT deleted_at FROM entry p WHERE p.entry_id=entry.parent_id) IS NULL)"
        }
        (false, None, false) => "?2 IS NULL AND parent_id IS NULL",
    };
    // Positions that stay right while entries come and go: the last item, in the order shown.
    let (after, order) = match (deleted, recursive) {
        (true, _) => (
            "(?4 IS NULL OR printf('%020d', 9e18-deleted_at) || entry_id > ?4)",
            "printf('%020d', 9e18-deleted_at) || entry_id",
        ),
        (_, true) => ("(?4 IS NULL OR entry_id>?4)", "entry_id"),
        _ => ("(?4 IS NULL OR name_key>?4)", "name_key"),
    };
    let tail = format!(
        "WHERE folder_id=?1 AND {state} AND {place} AND (?3 IS NULL OR instr(name_key, ?3)>0) AND {after} ORDER BY {order} LIMIT ?6"
    );
    let mut rows =
        index::entries(c, &tail, params![folder, pid, find, page, call.now - retention(call), limit + 1])?;
    let more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    let next = rows.last().filter(|_| more).map(|e| match (deleted, recursive) {
        (true, _) => format!("{:020}{}", 9_000_000_000_000_000_000 - e.deleted_at.unwrap_or(0), e.id),
        (_, true) => e.id.clone(),
        _ => name::key(&e.name),
    });
    let mut items = Vec::with_capacity(rows.len());
    for e in &rows {
        let mut v = entry_json(c, e)?;
        if let Some(d) = e.deleted_at {
            v["recoverable_until"] = at(Some(d + retention(call)));
        }
        items.push(v);
    }
    let mut out = json!({"items": items, "next": next});
    if let Some(p) = parent {
        out["parent"] = entry_json(c, &p)?;
    }
    Ok(out)
}

pub fn get_entry(call: &Call, c: &Connection) -> Result<Value> {
    let e = entry_of(call, c)?;
    let mut v = entry_json(c, &e)?;
    let last: Option<(i64, String, String)> = c
        .query_row(
            "SELECT at, k.label, d.name FROM change JOIN key k USING (key_id) JOIN device d ON d.device_id=change.device_id
             WHERE seq=?1",
            [e.rev],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    if let Some((when, key, device)) = last {
        v["changed_at"] = at(Some(when));
        v["changed_by"] = json!({"key_label": key, "device_name": device});
    }
    if e.kind == Kind::File && e.deleted_at.is_none() {
        let damaged: Option<bool> =
            c.query_row("SELECT damaged FROM library WHERE entry_id=?1", [&e.id], |r| r.get(0)).optional()?;
        v["damaged"] = damaged.unwrap_or(false).into();
    }
    Ok(v)
}

pub fn list_versions(call: &Call, c: &Connection) -> Result<Value> {
    let e = entry_of(call, c)?;
    let keep = retention(call);
    let mut q = c.prepare(
        "SELECT v.version_id, c.size, v.mtime, v.content_hash, v.superseded_at, k.label, d.name FROM version v
         JOIN content c ON c.content_hash=v.content_hash JOIN key k ON k.key_id=v.key_id JOIN device d ON d.device_id=v.device_id
         WHERE v.entry_id=?1 ORDER BY v.superseded_at DESC, v.seq DESC",
    )?;
    let rows = q.query_map([&e.id], |r| {
        let superseded: i64 = r.get(4)?;
        Ok(json!({
            "version_id": r.get::<_, String>(0)?, "size": r.get::<_, i64>(1)?, "mtime": at(Some(r.get(2)?)),
            "content_hash": index::hash_col(r, 3)?, "superseded_at": at(Some(superseded)),
            "recoverable_until": at(Some(superseded + keep)), "key_label": r.get::<_, String>(5)?,
            "device_name": r.get::<_, String>(6)?,
        }))
    })?;
    Ok(json!({"items": rows.collect::<rusqlite::Result<Vec<_>>>()?, "next": null}))
}

/// An old version of an entry: its content, size and time.
pub fn version(c: &Connection, entry: &str, id: &str) -> Result<(Hash, i64)> {
    let row = c
        .query_row(
            "SELECT content_hash, mtime FROM version WHERE version_id=?1 AND entry_id=?2",
            [id, entry],
            |r| Ok((index::hash_col(r, 0)?, r.get(1)?)),
        )
        .optional()?;
    match row {
        Some((Some(h), t)) => Ok((h, t)),
        _ => Err(ApiError::of(Code::Gone).hint("list_versions shows what is left.")),
    }
}

const MOST_TOGETHER: usize = 10_000;

/// What several entries are called together: like the place where the first of them is.
pub fn together(c: &Connection, first: &Entry) -> Result<String> {
    let parent = first.parent.as_deref().map(|p| index::entry(c, p)).transpose()?.flatten();
    Ok(match parent {
        Some(p) => p.name,
        None => index::folder(c, &first.folder)?.map_or_else(|| "Trove".into(), |f| f.name),
    })
}

pub fn create_content_link(call: &Call, c: &Connection) -> Result<Value> {
    let e = entry_of(call, c)?;
    let v = call.text("version_id");
    if let Some(v) = v {
        version(c, &e.id, v)?;
    } else if e.deleted_at.is_some() {
        return Err(ApiError::invalid("It is deleted. Restore it first, or name a version_id."));
    }
    let also = call.texts("also");
    if also.len() >= MOST_TOGETHER {
        return Err(ApiError::invalid(format!("At most {MOST_TOGETHER} can be downloaded together")));
    }
    if v.is_some() && !also.is_empty() {
        return Err(ApiError::invalid("Give version_id or also, and not both"));
    }
    for id in &also {
        if entry_in(call, c, id)?.deleted_at.is_some() {
            return Err(ApiError::not_found("file or directory"));
        }
    }
    let expires = call.now + 3_600_000;
    let code = secret::new(secret::LINK);
    let mut links = lock(&call.app.links);
    if links.len() > 1000 {
        links.retain(|_, l| l.expires > call.now);
    }
    links.insert(
        secret::stored(&code),
        Link {
            device_id: call.who().device_id.clone(),
            actor: call.actor.clone(),
            folder: e.folder.clone(),
            entry: e.id.clone(),
            also: also.iter().map(|s| s.to_string()).collect(),
            version: v.map(String::from),
            inline: call.flag("inline"),
            expires,
        },
    );
    drop(links);
    let name = if !also.is_empty() {
        format!("{}.zip", together(c, &e)?)
    } else if e.kind == Kind::Dir {
        format!("{}.zip", e.name)
    } else {
        e.name
    };
    let path = format!("/c/{code}/{}", percent_encode(&name));
    Ok(json!({"url": format!("{}{path}", call.app.origin()), "path": path, "expires_at": at(Some(expires))}))
}

/// Finds or makes every directory on the way. Existing files in the way are an error.
pub fn make_dirs(commit: &mut Commit, parts: &[&str]) -> Result<Option<EntryId>> {
    let mut parent: Option<EntryId> = None;
    for part in parts {
        let there = live_at(commit.tx.c, &commit.folder.id, parent.as_deref(), part)?;
        parent = Some(match there {
            Some(e) if e.kind == Kind::Dir => e.id,
            Some(_) => {
                return Err(ApiError::new(
                    Code::NameTaken,
                    format!("{part:?} is a file and not a directory."),
                ));
            }
            None => {
                let id = id::new("ent_", commit.tx.now);
                commit.create(&id, Kind::Dir, parent, part, None)?.entry_id
            }
        });
    }
    Ok(parent)
}

fn show(tx: &Tx, id: &str) -> Result<Value> {
    let e = index::entry(tx.c, id)?.ok_or_else(|| ApiError::not_found("file or directory"))?;
    entry_json(tx.c, &e)
}

pub fn create_directory(call: &Call, tx: &mut Tx) -> Result<Value> {
    let parts = split_path(call.need("path"))?;
    if parts.is_empty() {
        return Err(ApiError::invalid("path must name a directory"));
    }
    let f = folder_of(call, tx.c)?;
    let id = make_dirs(&mut Commit::new(tx, f)?, &parts)?.expect("there is at least one part");
    show(tx, &id)
}

/// Turns the outcome of a sync operation into an answer for a person.
fn done(r: &OpResult) -> Result<()> {
    match (r.status, r.reason.as_deref()) {
        (Status::Rejected | Status::Superseded, Some(why)) => Err(ApiError::invalid(match why {
            "would_cycle" => "A directory cannot be moved into itself",
            "invalid_name" => "That name cannot be used",
            "too_deep" => "That is too deep",
            "unknown_parent" => "There is no such directory to move to",
            "deleted" => "It is deleted. Restore it first",
            _ => "It cannot be done",
        })),
        _ => Ok(()),
    }
}

pub fn move_entry(call: &Call, tx: &mut Tx) -> Result<Value> {
    let e = entry_of(call, tx.c)?;
    if !call.has("name") && !call.has("parent_id") {
        return Err(ApiError::invalid("Give name, parent_id or both"));
    }
    let parent_id =
        if call.has("parent_id") { call.text("parent_id").map(String::from) } else { e.parent.clone() };
    let name = call.text("name").unwrap_or(&e.name).to_string();
    if live_at(tx.c, &e.folder, parent_id.as_deref(), &name)?.is_some_and(|o| o.id != e.id) {
        return Err(ApiError::new(Code::NameTaken, format!("There is already a {name:?} there.")));
    }
    if let Some(p) = &parent_id
        && !index::entry(tx.c, p)?
            .is_some_and(|p| p.folder == e.folder && p.kind == Kind::Dir && p.deleted_at.is_none())
    {
        return Err(ApiError::not_found("directory"));
    }
    let f = folder_of(call, tx.c)?;
    let r = Commit::new(tx, f)?.submit(&[Op::Move { entry_id: e.id.clone(), parent_id, name }])?;
    done(&r[0])?;
    show(tx, &e.id)
}

/// Everything below a directory that `keep` accepts, parents before children.
fn below(c: &Connection, top: &Entry, keep: impl Fn(&Entry) -> bool) -> Result<Vec<Entry>> {
    let mut out = Vec::new();
    let mut todo = vec![top.id.clone()];
    while let Some(d) = todo.pop() {
        for e in index::entries(c, "WHERE parent_id=?1", [&d])? {
            if keep(&e) {
                if e.kind == Kind::Dir {
                    todo.push(e.id.clone());
                }
                out.push(e);
            }
        }
    }
    Ok(out)
}

pub fn delete_entry(call: &Call, tx: &mut Tx) -> Result<Value> {
    let e = entry_of(call, tx.c)?;
    if e.deleted_at.is_some() {
        return Err(ApiError::not_found("file or directory"));
    }
    if e.kind == Kind::Dir && !call.flag("recursive") && has_children(tx.c, &e.id)? {
        return Err(ApiError::of(Code::NotEmpty));
    }
    let mut all = vec![e.clone()];
    all.extend(below(tx.c, &e, |x| x.deleted_at.is_none())?);
    let f = folder_of(call, tx.c)?;
    let n = all.len();
    let mut commit = Commit::new(tx, f)?;
    for x in all.into_iter().rev() {
        let base = x.content;
        commit.delete(x, base.as_ref())?;
    }
    Ok(json!({"deleted": n, "recoverable_until": at(Some(call.now + retention(call)))}))
}

/// Whether the content of a deleted file can still be had.
fn recoverable(c: &Connection, e: &Entry) -> Result<bool> {
    match &e.content {
        None => Ok(true),
        Some(h) => Ok(available(c, &e.folder, h)?
            || c.query_row(
                "SELECT EXISTS (SELECT 1 FROM version WHERE entry_id=?1 AND content_hash=?2)",
                params![e.id, h.as_bytes()],
                |r| r.get(0),
            )?),
    }
}

/// A directory is deleted by deleting what is in it first, which can take a device several batches.
const TOGETHER: i64 = 120_000;

pub fn restore_entry(call: &Call, tx: &mut Tx) -> Result<Value> {
    let e = entry_of(call, tx.c)?;
    let f = folder_of(call, tx.c)?;
    if let Some(v) = call.text("version_id") {
        let (hash, _) = version(tx.c, &e.id, v)?;
        let (size, blocks) = index::content(tx.c, &hash)?.ok_or_else(|| ApiError::of(Code::Gone))?;
        // It counts as an edit made now, or a device with older clocks would think little of it.
        let d = Data { size, mtime: call.now, content_hash: hash, blocks };
        Commit::new(tx, f)?.restore_version(e.clone(), &d)?;
        return show(tx, &e.id);
    }
    let Some(when) = e.deleted_at else {
        return Err(ApiError::invalid("It is not deleted. Name a version_id to bring back an old version."));
    };
    if !recoverable(tx.c, &e)? {
        return Err(ApiError::of(Code::Gone));
    }
    let inside = if e.kind == Kind::Dir {
        below(tx.c, &e, |x| x.deleted_at.is_some_and(|d| d <= when && d >= when - TOGETHER))?
    } else {
        vec![]
    };
    let mut lost = 0;
    let mut commit = Commit::new(tx, f)?;
    let parent = commit.parent(e.parent.as_deref())?.unwrap_or(None);
    let id = commit.undelete(e, parent)?;
    let mut n = 1;
    for x in inside {
        if recoverable(commit.tx.c, &x)? {
            // Its parent came back just before, under the same ID.
            let parent = commit.parent(x.parent.as_deref())?.unwrap_or(None);
            commit.undelete(x, parent)?;
            n += 1;
        } else {
            lost += 1;
        }
    }
    let mut v = show(tx, &id)?;
    v["restored"] = n.into();
    if lost > 0 {
        v["not_recoverable"] = lost.into();
    }
    Ok(v)
}

pub fn purge_entry(call: &Call, tx: &mut Tx) -> Result<Value> {
    let e = entry_of(call, tx.c)?;
    if e.deleted_at.is_none() {
        return Err(ApiError::invalid("It is not deleted. Only what is in the trash can be purged."));
    }
    let mut all = vec![e.clone()];
    all.extend(below(tx.c, &e, |x| x.deleted_at.is_some())?);
    let mut versions = Vec::new();
    for x in &all {
        let mut q = tx.c.prepare_cached("SELECT version_id FROM version WHERE entry_id=?1")?;
        versions
            .extend(q.query_map([&x.id], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?);
    }
    let f = folder_of(call, tx.c)?;
    let (n, bytes) = crate::library::purge(tx, &f, &versions, "request")?;
    Ok(json!({"versions": n, "bytes": bytes}))
}
