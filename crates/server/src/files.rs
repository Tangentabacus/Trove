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
    shares::{self, Scope},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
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

/// An entry of the folder, or of the part of it that is shared with the caller.
fn within(call: &Call, c: &Connection, id: &str) -> Result<Option<Entry>> {
    let Some(e) = index::entry(c, id)?.filter(|e| e.folder == call.need("folder_id")) else {
        return Ok(None);
    };
    let inside = match &call.scope {
        Some(s) => s.holds(c, &e)?,
        None => true,
    };
    Ok(inside.then_some(e))
}

/// The entry that a request names, live or deleted.
pub fn entry_of(call: &Call, c: &Connection) -> Result<Entry> {
    within(call, c, call.need("entry_id"))?.ok_or_else(|| ApiError::not_found("file or directory"))
}

/// The same, where a shared directory may be named as a whole.
pub fn entry_or_top(call: &Call, c: &Connection) -> Result<Entry> {
    match call.scope.as_ref().and_then(|s| s.root.as_ref()).filter(|r| r.id == call.need("entry_id")) {
        Some(r) => Ok(r.clone()),
        None => entry_of(call, c),
    }
}

/// An entry as the caller may see it. In a share, nothing gives away what the shared item is in.
pub fn entry_json(c: &Connection, scope: Option<&Scope>, e: &Entry) -> Result<Value> {
    let top = scope.and_then(Scope::top);
    // A shared directory itself has no place above it.
    let parent = e.parent.as_deref().filter(|p| Some(*p) != top && !scope.is_some_and(|s| s.is_root(&e.id)));
    let mut v = json!({
        "entry_id": e.id, "folder_id": scope.map_or(&e.folder, |s| &s.id), "parent_id": parent, "name": e.name,
        "type": e.kind.as_str(), "path": index::path_from(c, top, parent, &e.name)?, "rev": e.rev,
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

/// The live entry at a path below `top`. `None` is the top level.
pub fn at_path(c: &Connection, folder: &str, top: Option<Entry>, path: &str) -> Result<Option<Entry>> {
    let mut here = top;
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
    let (deleted, recursive) = (call.flag("deleted"), call.flag("recursive"));
    let scope = call.scope.as_ref();
    if let Some(e) = scope.and_then(Scope::one_file) {
        let items = if deleted { vec![] } else { vec![entry_json(c, scope, e)?] };
        return Ok(json!({"items": items, "next": null}));
    }
    let top = scope.and_then(|s| s.root.clone());
    let parent = match (call.text("parent_id"), call.text("path")) {
        (Some(id), _) => Some(
            within(call, c, id)?
                .filter(|e| e.kind == Kind::Dir)
                .ok_or_else(|| ApiError::not_found("directory"))?,
        ),
        (_, Some(p)) => at_path(c, folder, top, p)?,
        _ => top,
    };
    let at_top = parent.as_ref().is_none_or(|p| scope.is_some_and(|s| s.is_root(&p.id)));
    if parent.as_ref().is_some_and(|e| e.kind == Kind::File) {
        return Err(ApiError::invalid("That is a file and not a directory"));
    }
    let limit = call.whole("limit").unwrap_or(100);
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
        // The trash of a shared directory, in the same way as below.
        (false, Some(_), true) if at_top => {
            "(SELECT deleted_at FROM entry p WHERE p.entry_id=entry.parent_id) IS NULL AND
             entry_id IN (WITH RECURSIVE sub(id) AS (SELECT entry_id FROM entry WHERE parent_id=?2 UNION
             SELECT e.entry_id FROM entry e JOIN sub ON e.parent_id=sub.id) SELECT id FROM sub)"
        }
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
        let mut v = entry_json(c, scope, e)?;
        if call.flag("changes") {
            add_change(c, e, &mut v)?;
        }
        if let Some(d) = e.deleted_at {
            v["recoverable_until"] = at(Some(d + retention(call)));
        }
        items.push(v);
    }
    let mut out = json!({"items": items, "next": next});
    if let Some(p) = parent.filter(|_| !at_top) {
        out["parent"] = entry_json(c, scope, &p)?;
    }
    Ok(out)
}

/// Says who changed an entry last, and when.
fn add_change(c: &Connection, e: &Entry, v: &mut Value) -> Result<()> {
    let last: Option<(i64, String, String, String)> = c
        .prepare_cached(
            "SELECT at, k.key_id, k.label, d.name FROM change JOIN key k USING (key_id)
             JOIN device d ON d.device_id=change.device_id WHERE seq=?1",
        )?
        .query_row([e.rev], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .optional()?;
    if let Some((when, id, key, device)) = last {
        v["changed_at"] = at(Some(when));
        v["changed_by"] = json!({"key_id": id, "key_label": key, "device_name": device});
    }
    Ok(())
}

pub fn get_entry(call: &Call, c: &Connection) -> Result<Value> {
    let e = entry_of(call, c)?;
    let mut v = entry_json(c, call.scope.as_ref(), &e)?;
    add_change(c, &e, &mut v)?;
    if e.kind == Kind::Dir && call.flag("totals") {
        let (files, size): (i64, i64) = c.query_row(
            "WITH RECURSIVE sub(id) AS (SELECT ?1 UNION SELECT e.entry_id FROM entry e JOIN sub ON e.parent_id=sub.id
             WHERE e.deleted_at IS NULL AND e.type='dir')
             SELECT count(*), ifnull(sum(size),0) FROM entry JOIN sub ON parent_id=sub.id WHERE deleted_at IS NULL AND type='file'",
            [&e.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        v["totals"] = json!({"files": files, "size": size});
    }
    if e.kind == Kind::File && e.deleted_at.is_none() {
        let damaged: Option<bool> =
            c.query_row("SELECT damaged FROM library WHERE entry_id=?1", [&e.id], |r| r.get(0)).optional()?;
        v["damaged"] = damaged.unwrap_or(false).into();
    }
    Ok(v)
}

/// What people call files, by the ends of their names.
pub const KINDS: &[(&str, &[&str])] = &[
    (
        "picture",
        &[
            "jpg", "jpeg", "png", "gif", "webp", "avif", "bmp", "heic", "tif", "tiff", "svg", "psd", "raw",
            "cr2", "cr3", "nef", "arw", "dng",
        ],
    ),
    ("film", &["mp4", "m4v", "mov", "webm", "mkv", "ogv", "avi", "wmv", "mts", "mpg", "mpeg"]),
    ("sound", &["mp3", "m4a", "aac", "ogg", "opus", "oga", "flac", "wav", "wma", "aif", "aiff"]),
    (
        "document",
        &[
            "pdf", "doc", "docx", "odt", "rtf", "xls", "xlsx", "ods", "csv", "ppt", "pptx", "odp", "txt",
            "md", "pages", "numbers", "key",
        ],
    ),
    ("archive", &["zip", "7z", "rar", "tar", "gz", "bz2", "xz", "zst", "iso", "dmg"]),
];

/// Files in all folders, for an admin who looks for something and does not know whose it is.
pub fn find_files(call: &Call, c: &Connection) -> Result<Value> {
    let limit = call.whole("limit").unwrap_or(100);
    let from: i64 = match call.text("page") {
        Some(p) => p
            .parse()
            .ok()
            .filter(|n| *n >= 0)
            .ok_or_else(|| ApiError::invalid("page is not from an answer"))?,
        None => 0,
    };
    // The endings are from the list above, so they can stand in the query as they are.
    let kind = match call.text("kind").and_then(|k| KINDS.iter().find(|(n, _)| *n == k)) {
        Some((_, ends)) => {
            let any: Vec<_> = ends.iter().map(|e| format!("e.name_key LIKE '%.{e}'")).collect();
            format!("AND e.type='file' AND ({})", any.join(" OR "))
        }
        None => String::new(),
    };
    let order = match call.text("sort").unwrap_or("changed") {
        "name" => "e.name_key, e.entry_id",
        "size" => "e.size DESC, e.entry_id",
        // Every change has a higher number than the one before.
        _ => "e.rev DESC",
    };
    let sql = format!(
        "SELECT e.entry_id, f.name FROM entry e JOIN folder f USING (folder_id) JOIN change h ON h.seq=e.rev
         WHERE e.deleted_at IS NULL AND f.removed_at IS NULL {kind}
         AND (?1 IS NULL OR instr(e.name_key, ?1)>0) AND (?2 IS NULL OR e.folder_id=?2)
         AND (?3 IS NULL OR e.folder_id IN (SELECT folder_id FROM access WHERE role='owner' AND key_id IN (SELECT value FROM json_each(?3)))
              OR (?9 AND e.folder_id NOT IN (SELECT folder_id FROM access JOIN key USING (key_id) WHERE role='owner' AND revoked_at IS NULL)))
         AND (?4 IS NULL OR h.key_id=?4) AND (?5 IS NULL OR e.size>=?5) AND (?6 IS NULL OR h.at>=?6)
         ORDER BY {order} LIMIT ?7 OFFSET ?8"
    );
    let owners = call.texts("owner");
    let mut q = c.prepare(&sql)?;
    let mut rows: Vec<(String, String)> = q
        .query_map(
            params![
                call.text("q").map(name::key),
                call.text("folder_id"),
                call.has("owner").then(|| json!(owners).to_string()),
                call.text("changed_by"),
                call.whole("min_size"),
                call.time("since"),
                limit + 1,
                from,
                owners.contains(&"nobody")
            ],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?
        .collect::<rusqlite::Result<_>>()?;
    let more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    let mut items = Vec::with_capacity(rows.len());
    for (id, folder) in rows {
        let Some(e) = index::entry(c, &id)? else { continue };
        let mut v = entry_json(c, None, &e)?;
        v["folder_name"] = folder.into();
        add_change(c, &e, &mut v)?;
        items.push(v);
    }
    Ok(json!({"items": items, "next": more.then(|| (from + limit).to_string())}))
}

/// One content that a file has had: which one in order, and who brought it when.
struct Made {
    number: i64,
    seq: i64,
    at: i64,
    key: String,
    device: String,
    restored_from: Option<i64>,
}

impl Made {
    fn json(&self) -> Value {
        json!({
            "number": self.number, "saved_at": at(Some(self.at)), "key_label": self.key, "device_name": self.device,
            "restored_from": self.restored_from,
        })
    }
}

/// Every content a file has had, oldest first. Counted from its changes, which are never deleted, so that a
/// number stays the same when other versions go.
fn contents(c: &Connection, entry: &str) -> Result<Vec<Made>> {
    let mut q = c.prepare_cached(
        "SELECT seq, at, change.kind, content_hash, k.label, d.name FROM change JOIN key k USING (key_id)
         JOIN device d ON d.device_id=change.device_id WHERE entry_id=?1 ORDER BY seq",
    )?;
    let mut rows = q.query([entry])?;
    let mut out: Vec<Made> = Vec::new();
    let (mut last, mut seen) = (None, HashMap::new());
    while let Some(r) = rows.next()? {
        let hash = index::hash_col(r, 3)?;
        // Renaming, moving, deleting and bringing back leave the content as it is.
        if hash.is_none() || hash == last {
            continue;
        }
        last = hash;
        let number = out.len() as i64 + 1;
        let before = seen.insert(hash, number);
        out.push(Made {
            number,
            seq: r.get(0)?,
            at: r.get(1)?,
            key: r.get(4)?,
            device: r.get(5)?,
            restored_from: before.filter(|_| r.get::<_, String>(2).is_ok_and(|k| k == "restore")),
        });
    }
    Ok(out)
}

pub fn list_versions(call: &Call, c: &Connection) -> Result<Value> {
    let e = entry_of(call, c)?;
    let keep = retention(call);
    let made = contents(c, &e.id)?;
    let mut current = Value::Null;
    let mut shown = HashSet::new();
    if let Some(m) = made.last().filter(|_| e.deleted_at.is_none()) {
        current = m.json();
        current["size"] = e.size.into();
        current["mtime"] = at(Some(e.mtime));
        current["content_hash"] = json!(e.content);
        shown.insert(m.number);
    }
    let mut q = c.prepare(
        "SELECT v.version_id, c.size, v.mtime, v.content_hash, v.superseded_at, v.seq FROM version v
         JOIN content c ON c.content_hash=v.content_hash WHERE v.entry_id=?1 ORDER BY v.seq DESC, v.superseded_at DESC",
    )?;
    let mut rows = q.query([&e.id])?;
    let mut items = Vec::new();
    while let Some(r) = rows.next()? {
        let seq: i64 = r.get(5)?;
        let Some(m) = made[..made.partition_point(|m| m.seq <= seq)].last() else { continue };
        // A file that was deleted and brought back can have the same version twice.
        if !shown.insert(m.number) {
            continue;
        }
        let superseded: i64 = r.get(4)?;
        let mut v = m.json();
        v["version_id"] = r.get::<_, String>(0)?.into();
        v["size"] = r.get::<_, i64>(1)?.into();
        v["mtime"] = at(Some(r.get(2)?));
        v["content_hash"] = json!(index::hash_col(r, 3)?);
        v["superseded_at"] = at(Some(superseded));
        v["recoverable_until"] = at(Some(superseded + keep));
        items.push(v);
    }
    Ok(json!({"current": current, "items": items, "next": null}))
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

/// Whether a link may be used: without downloading, only for what the browser shows.
pub fn viewable(s: &Scope, e: &Entry, inline: bool) -> bool {
    s.download || (inline && e.kind == Kind::File && crate::transfer::inline_type(&e.name).is_some())
}

const MOST_TOGETHER: usize = 10_000;

/// What several entries are called together: like the place where the first of them is. For somebody it was
/// shared with, a shared item is in no place.
pub fn together(c: &Connection, first: &Entry, scope: Option<&Scope>) -> Result<String> {
    if scope.is_some_and(|s| s.is_root(&first.id)) {
        return Ok(first.name.clone());
    }
    let parent = first.parent.as_deref().map(|p| index::entry(c, p)).transpose()?.flatten();
    Ok(match parent {
        Some(p) => p.name,
        None => index::folder(c, &first.folder)?.map_or_else(|| "Trove".into(), |f| f.name),
    })
}

pub fn create_content_link(call: &Call, c: &Connection) -> Result<Value> {
    let e = entry_or_top(call, c)?;
    if let Some(s) = &call.scope
        && !viewable(s, &e, call.flag("inline") && !call.has("also"))
    {
        return Err(Scope::no_download());
    }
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
        if within(call, c, id)?.is_none_or(|e| e.deleted_at.is_some()) {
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
            share: call.scope.as_ref().map(|s| s.id.clone()),
            entry: e.id.clone(),
            also: also.iter().map(|s| s.to_string()).collect(),
            version: v.map(String::from),
            inline: call.flag("inline"),
            expires,
        },
    );
    drop(links);
    let name = if !also.is_empty() {
        format!("{}.zip", together(c, &e, call.scope.as_ref())?)
    } else if e.kind == Kind::Dir {
        format!("{}.zip", e.name)
    } else {
        e.name
    };
    let path = format!("/c/{code}/{}", percent_encode(&name));
    Ok(json!({"url": format!("{}{path}", call.app.origin()), "path": path, "expires_at": at(Some(expires))}))
}

/// Where paths start: the top level, or the shared directory.
pub fn start(call: &Call, c: &Connection, parts: &[&str]) -> Result<Option<EntryId>> {
    let Some(s) = &call.scope else { return Ok(None) };
    if s.one_file().is_some() {
        return Err(ApiError::invalid(
            "Only this one file is shared with you, so nothing can be put beside it",
        ));
    }
    if index::depth(c, s.top())? + parts.len() > name::MAX_DEPTH {
        return Err(ApiError::invalid("The path is too deep"));
    }
    Ok(s.top().map(String::from))
}

/// Finds or makes every directory on the way. Existing files in the way are an error.
pub fn make_dirs(commit: &mut Commit, top: Option<EntryId>, parts: &[&str]) -> Result<Option<EntryId>> {
    let mut parent = top;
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

fn show(call: &Call, tx: &Tx, id: &str) -> Result<Value> {
    let e = index::entry(tx.c, id)?.ok_or_else(|| ApiError::not_found("file or directory"))?;
    entry_json(tx.c, call.scope.as_ref(), &e)
}

pub fn create_directory(call: &Call, tx: &mut Tx) -> Result<Value> {
    let parts = split_path(call.need("path"))?;
    if parts.is_empty() {
        return Err(ApiError::invalid("path must name a directory"));
    }
    let f = folder_of(call, tx.c)?;
    let top = start(call, tx.c, &parts)?;
    let id = make_dirs(&mut Commit::new(tx, f)?, top, &parts)?.expect("there is at least one part");
    show(call, tx, &id)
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
    let parent_id = match (&call.scope, call.text("parent_id")) {
        _ if !call.has("parent_id") => e.parent.clone(),
        (Some(s), _) if s.one_file().is_some() => {
            return Err(ApiError::invalid("Only this one file is shared with you, so it cannot be moved"));
        }
        (Some(s), None) => s.top().map(String::from),
        (_, Some(p)) => Some(within(call, tx.c, p)?.ok_or_else(|| ApiError::not_found("directory"))?.id),
        (None, None) => None,
    };
    if let Some(s) = &call.scope
        && parent_id != e.parent
        && shares::leaks(tx.c, s, &call.who().key_id, parent_id.as_deref())?
    {
        return Err(Scope::no_download());
    }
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
    show(call, tx, &e.id)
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
    // Whoever may edit one shared file may change it, and not take it away from everybody.
    if let Some(s) = call.scope.as_ref().filter(|s| s.is_root(&e.id) && s.role != "owner") {
        return Err(crate::auth::denied(
            "role",
            "owner",
            format!("This file was shared with you as {}, and deleting it needs owner.", s.role),
        ));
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
        return show(call, tx, &e.id);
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
    let mut v = show(call, tx, &id)?;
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
