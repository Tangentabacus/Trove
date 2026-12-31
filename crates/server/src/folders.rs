//! Folders and who may use them (docs/api.md §5, docs/storage.md §2).

use crate::{
    app::App,
    db::{SERVER_KEY, Tx, meta, set_meta},
    error::{ApiError, Code, Result},
    event::Event,
    index::{self, Folder},
    keys::{at, clean_label},
    library, machine, mounts,
    ops::Call,
    superadmin,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    fs, io,
    path::{Component, Path, PathBuf},
};
use trove_core::id;

/// The directories that folders may live in. The first is where new ones are made.
pub fn roots(app: &App, c: &Connection) -> Result<Vec<PathBuf>> {
    let mut all: Vec<PathBuf> =
        meta(c, "library_roots")?.and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default();
    let own = app.data.join("files");
    if !all.contains(&own) {
        all.push(own);
    }
    Ok(all)
}

/// Adds a directory that folders may live in. Only the server's own command line and first setup do this.
pub fn add_root(app_data: &Path, c: &Connection, dir: &Path, first: bool) -> Result<PathBuf> {
    let dir = fs::canonicalize(dir)
        .map_err(|e| ApiError::invalid(format!("{} cannot be used: {e}", dir.display())))?;
    if !dir.is_dir() || dir == Path::new("/") {
        return Err(ApiError::invalid(format!("{} is not a directory for files", dir.display())));
    }
    let data = fs::canonicalize(app_data)?;
    if data.starts_with(&dir) || (dir.starts_with(&data) && !dir.starts_with(data.join("files"))) {
        return Err(ApiError::invalid(
            "The library cannot contain Trove's own data. Choose a directory beside it.",
        ));
    }
    let mut all: Vec<PathBuf> =
        meta(c, "library_roots")?.and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default();
    all.retain(|r| *r != dir);
    all.insert(if first { 0 } else { all.len() }, dir.clone());
    set_meta(c, "library_roots", &serde_json::to_string(&all)?)?;
    Ok(dir)
}

fn live(c: &Connection) -> Result<Vec<Folder>> {
    let mut q =
        c.prepare("SELECT folder_id, name, directory FROM folder WHERE removed_at IS NULL ORDER BY name")?;
    let rows = q.query_map([], |r| Ok(Folder { id: r.get(0)?, name: r.get(1)?, directory: r.get(2)? }))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn find(call: &Call, c: &Connection) -> Result<Folder> {
    index::folder(c, call.need("folder_id"))?.ok_or_else(|| ApiError::not_found("folder"))
}

/// Who can use a folder, the owners first.
fn people(c: &Connection, id: &str) -> Result<Vec<Value>> {
    let mut q = c.prepare_cached(
        "SELECT key_id, label, color, role FROM access JOIN key USING (key_id) LEFT JOIN key_look USING (key_id)
         WHERE folder_id=?1 AND revoked_at IS NULL ORDER BY role='owner' DESC, label COLLATE NOCASE",
    )?;
    let rows = q.query_map([id], |r| {
        let key: String = r.get(0)?;
        let color = crate::keys::color(&key, r.get(2)?);
        Ok(json!({"key_id": key, "label": r.get::<_, String>(1)?, "color": color, "role": r.get::<_, String>(3)?}))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn folder_json(app: &App, c: &Connection, id: &str, role: Option<&str>) -> Result<Value> {
    let (name, directory, created): (String, String, i64) =
        c.query_row("SELECT name, directory, created_at FROM folder WHERE folder_id=?1", [id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
    let (files, size): (i64, i64) = c
        .prepare_cached(
            "SELECT count(*), ifnull(sum(size),0) FROM entry WHERE folder_id=?1 AND deleted_at IS NULL AND type='file'",
        )?
        .query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let state = app.handle(id).map(|h| h.state()).unwrap_or_default();
    Ok(json!({
        "folder_id": id, "name": name, "directory": directory, "role": role, "created_at": at(Some(created)),
        "files": files, "size": size, "missing": state.missing, "indexing": state.indexing,
    }))
}

pub fn list_folders(call: &Call, c: &Connection) -> Result<Value> {
    let w = call.who();
    let mut items = Vec::new();
    for f in live(c)? {
        let role = w.role(c, &f.id)?;
        if role.is_some() || w.has("audit.read") {
            let mut v = folder_json(&call.app, c, &f.id, role.as_deref())?;
            if w.has("audit.read") {
                v["people"] = people(c, &f.id)?.into();
            }
            items.push(v);
        }
    }
    Ok(json!({"items": items, "next": null}))
}

pub fn get_folder(call: &Call, c: &Connection) -> Result<Value> {
    let f = find(call, c)?;
    let role = call.who().role(c, &f.id)?;
    let mut v = folder_json(&call.app, c, &f.id, role.as_deref())?;
    let state = call.app.handle(&f.id).map(|h| h.state()).unwrap_or_default();
    let damaged: i64 =
        c.query_row("SELECT count(*) FROM library WHERE folder_id=?1 AND damaged=1", [&f.id], |r| r.get(0))?;
    let old: i64 = c.query_row(
        "SELECT ifnull(sum(k.size),0) FROM version v JOIN entry e USING (entry_id) JOIN content k ON k.content_hash=v.content_hash
         WHERE e.folder_id=?1",
        [&f.id],
        |r| r.get(0),
    )?;
    let mut devices = Vec::new();
    let (mut behind, mut issues) = (0, state.issues.len());
    for d in crate::keys::devices(
        c,
        "WHERE revoked_at IS NULL AND kind='sync' AND device_id IN
         (SELECT device_id FROM device_folder WHERE folder_id=?1) ORDER BY name",
        [&f.id],
    )? {
        let here =
            d["folders"].as_array().and_then(|a| a.iter().find(|x| x["folder_id"] == f.id.as_str())).cloned();
        let Some(here) = here else { continue };
        behind += usize::from(here["behind"].as_i64().unwrap_or(0) > 0);
        issues += here["issues"].as_array().map_or(0, Vec::len);
        devices.push(json!({
            "device_id": d["device_id"], "name": d["name"], "key_label": d["key_label"], "last_seen_at": d["last_seen_at"],
            "behind": here["behind"], "state": here["state"], "issues": here["issues"], "pending": here["pending"],
            "synced_at": here["synced_at"],
        }));
    }
    let shown: Vec<Value> = state
        .issues
        .iter()
        .take(100)
        .map(|i| json!({"issue": i.issue, "path": i.path, "detail": i.detail}))
        .collect();
    if call.who().has("audit.read") {
        v["people"] = people(c, &f.id)?.into();
    }
    v["old_versions_size"] = old.into();
    v["devices"] = devices.into();
    v["server_issues"] = shown.into();
    v["compared_at"] = at(state.compared_at);
    v["file_events"] = json!(state.events);
    v["health"] = json!({"devices_behind": behind, "open_issues": issues, "damaged_files": damaged, "disk_present": !state.missing});
    Ok(v)
}

/// Whether a directory holds Trove's own data or is part of it, under whatever path it was mounted.
fn private(app: &App, dir: &Path) -> bool {
    mounts::holds(dir, &app.data)
        || (mounts::holds(&app.data, dir) && !mounts::holds(&app.data.join("files"), dir))
}

/// Where a directory really is, if a folder may be there.
fn allowed(app: &App, c: &Connection, dir: &Path) -> Result<PathBuf> {
    let no = |why: &str| Err(ApiError::invalid(format!("{} cannot be used: {why}", dir.display())));
    if !dir.is_absolute() || dir.components().any(|p| p == Component::ParentDir) {
        return no("it must be a complete path");
    }
    let real = match fs::canonicalize(dir) {
        Ok(p) if p.is_dir() => p,
        Ok(_) => return no("it is not a directory"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return no("it does not exist"),
        Err(e) => return no(&e.to_string()),
    };
    // A mount outside the library is a folder as a whole.
    let mut inside = mounts::given(app).contains(&real);
    for r in roots(app, c)? {
        // The library itself holds folders, and is not one, unless somebody chose it for that.
        inside |= fs::canonicalize(&r).is_ok_and(|r| real.starts_with(&r) && real != r);
    }
    if !inside {
        return Err(ApiError::invalid(format!("{} is not in the library", dir.display())).hint(
            "In Docker, mount it into the container. Otherwise run trove-server add-library on the server.",
        ));
    }
    if real.components().any(|p| p.as_os_str() == ".trove") {
        return no("it belongs to Trove itself");
    }
    if private(app, &real) {
        return no("Trove's own data is there. Choose a directory beside that, or a single share");
    }
    let first = fs::canonicalize(roots(app, c)?.remove(0));
    if first.is_ok_and(|r| r.starts_with(&real) || mounts::holds(&real, &r)) {
        return no("new folders are made in it, so it cannot be a folder itself");
    }
    for f in live(c)? {
        let other = PathBuf::from(&f.directory);
        if real == other {
            return Err(ApiError::new(
                Code::NameTaken,
                format!("{} is already the folder {}.", dir.display(), f.name),
            ));
        }
        // Two folders over the same files would undo each other's work.
        if real.starts_with(&other)
            || other.starts_with(&real)
            || mounts::holds(&other, &real)
            || mounts::holds(&real, &other)
        {
            return no(&format!("it overlaps with the folder {}", f.name));
        }
    }
    Ok(real)
}

/// Nextcloud's server-side encryption leaves files that only Nextcloud can read.
fn encrypted(dir: &Path) -> bool {
    use std::io::Read;
    let mut todo = vec![(dir.to_path_buf(), 0)];
    let mut left = 50;
    while let Some((d, depth)) = todo.pop() {
        for e in fs::read_dir(d).into_iter().flatten().flatten() {
            let Ok(t) = e.file_type() else { continue };
            if t.is_dir() && depth < 3 {
                todo.push((e.path(), depth + 1));
            } else if t.is_file() {
                let mut head = [0; 7];
                if fs::File::open(e.path()).and_then(|mut f| f.read_exact(&mut head)).is_ok()
                    && &head == b"HBEGIN:"
                {
                    return true;
                }
                left -= 1;
                if left == 0 {
                    return false;
                }
            }
        }
    }
    false
}

/// Creates a folder in a new directory, or in place around an existing one. No event yet.
pub fn add(tx: &mut Tx, app: &App, name: &str, adopt: Option<&str>) -> Result<Folder> {
    let name = clean_label("name", name)?;
    let id = id::new("fld_", tx.now);
    let dir = match adopt {
        Some(d) => {
            let d = allowed(app, tx.c, Path::new(d))?;
            if encrypted(&d) {
                return Err(ApiError::invalid(
                    "The files there are encrypted by Nextcloud, so nothing else can read them.",
                )
                .hint("Turn server-side encryption off in Nextcloud first: occ encryption:decrypt-all"));
            }
            d
        }
        None => {
            let root = roots(app, tx.c)?.remove(0);
            fs::create_dir_all(&root)?;
            // The name as a directory. Characters that some system cannot store are replaced.
            let base: String = name
                .chars()
                .map(|c| if "/\\:*?\"<>|".contains(c) || c.is_control() { '-' } else { c })
                .collect();
            let base = base.trim_matches(|c| c == '.' || c == ' ').to_string();
            let base =
                if base.is_empty() || !trove_core::name::valid(&base) { "Folder".into() } else { base };
            let mut n = 1;
            loop {
                let dir = root.join(if n == 1 { base.clone() } else { format!("{base} {n}") });
                match fs::create_dir(&dir) {
                    Ok(()) => break fs::canonicalize(dir)?,
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists && n < 1000 => n += 1,
                    Err(e) => {
                        return Err(ApiError::new(
                            Code::Internal,
                            format!("Cannot create {}: {e}", dir.display()),
                        ));
                    }
                }
            }
        }
    };
    let Some(text) = dir.to_str() else { return Err(ApiError::invalid("The path is not valid Unicode")) };
    library::prepare(&dir, &id).map_err(|e| {
        ApiError::invalid(format!("Trove cannot write to {}: {e}", dir.display())).hint(PERMISSION)
    })?;
    tx.c.execute(
        "INSERT INTO folder (folder_id, name, directory, created_at) VALUES (?1,?2,?3,?4)",
        params![id, name, text, tx.now],
    )?;
    tx.fx.folders = true;
    Ok(Folder { id, name, directory: text.into() })
}

const PERMISSION: &str =
    "Give the user that Trove runs as permission to write there. On Unraid that is nobody:users.";

pub fn announce(tx: &mut Tx, f: &Folder, adopted: bool) -> Result<()> {
    let verb = if adopted { "started syncing" } else { "created" };
    let msg = format!("{} {verb} the folder {}", tx.who.label(), f.name);
    tx.event(
        Event::new("folder.created", msg)
            .folder(&f.id, &f.name)
            .data(json!({"directory": f.directory, "adopted": adopted})),
    )
}

pub fn create_folder(call: &Call, tx: &mut Tx) -> Result<Value> {
    let adopt = call.text("directory");
    if adopt.is_some() && !call.who().admin() {
        return Err(crate::auth::denied(
            "scope",
            "admin",
            "Using an existing directory needs the admin scope.".into(),
        ));
    }
    let w = call.who();
    let owner = call.text("owner").filter(|o| *o != w.key_id);
    if owner.is_some() && !w.admin() {
        return Err(crate::auth::denied(
            "scope",
            "admin",
            "Only an admin can make folders for others.".into(),
        ));
    }
    let f = add(tx, &call.app, call.need("name"), adopt)?;
    announce(tx, &f, adopt.is_some())?;
    // The super admin has no files, so its folders wait for an owner.
    match owner {
        Some(o) => grant(tx, &f, o, "owner")?,
        None if w.has(superadmin::SCOPE) => {}
        None => grant(tx, &f, &w.key_id, "owner")?,
    }
    let role = w.role(tx.c, &f.id)?;
    folder_json(&call.app, tx.c, &f.id, role.as_deref())
}

pub fn update_folder(call: &Call, tx: &mut Tx) -> Result<Value> {
    let f = find(call, tx.c)?;
    let name = clean_label("name", call.need("name"))?;
    if name != f.name {
        tx.c.execute("UPDATE folder SET name=?2 WHERE folder_id=?1", [&f.id, &name])?;
        let msg = format!("{} renamed the folder {} to {name}", tx.who.label(), f.name);
        let data = json!({"before": {"name": f.name}, "after": {"name": name}});
        tx.event(Event::new("folder.updated", msg).folder(&f.id, &name).data(data))?;
        tx.fx.folders = true;
    }
    let role = call.who().role(tx.c, &f.id)?;
    folder_json(&call.app, tx.c, &f.id, role.as_deref())
}

pub fn remove_folder(call: &Call, tx: &mut Tx) -> Result<Value> {
    let f = find(call, tx.c)?;
    let role = call.who().role(tx.c, &f.id)?;
    let v = folder_json(&call.app, tx.c, &f.id, role.as_deref())?;
    tx.c.execute("UPDATE folder SET removed_at=?2 WHERE folder_id=?1", params![f.id, tx.now])?;
    let msg =
        format!("{} stopped syncing the folder {}. Its files stay where they are", tx.who.label(), f.name);
    tx.event(
        Event::new("folder.removed", msg).folder(&f.id, &f.name).data(json!({"directory": f.directory})),
    )?;
    tx.fx.folders = true;
    Ok(v)
}

/// Directories that could be made into folders: those directly in the library, and what else was mounted.
pub fn unsynced(app: &App, c: &Connection) -> Result<Vec<Value>> {
    let taken = live(c)?;
    let roots: Vec<PathBuf> = roots(app, c)?.iter().filter_map(|r| fs::canonicalize(r).ok()).collect();
    let mut all: Vec<PathBuf> = Vec::new();
    for real in &roots {
        let mut names: Vec<PathBuf> = fs::read_dir(real)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().is_dir() && !e.file_name().to_string_lossy().starts_with('.'))
            .map(|e| e.path())
            .collect();
        names.sort();
        all.append(&mut names);
    }
    all.extend(mounts::given(app).into_iter().filter(|m| !roots.iter().any(|r| r.starts_with(m))));
    let mut out: Vec<Value> = Vec::new();
    for p in all.into_iter().filter(|p| !taken.iter().any(|f| Path::new(&f.directory).starts_with(p))) {
        let Some(text) = p.to_str().filter(|_| !private(app, &p)) else { continue };
        if out.iter().any(|v| v["directory"] == text) {
            continue;
        }
        let items = fs::read_dir(&p).map(|d| d.take(1000).count()).unwrap_or(0);
        out.push(json!({"directory": text, "name": mounts::name(&p), "items": items}));
    }
    Ok(out)
}

pub fn list_directories(call: &Call, c: &Connection) -> Result<Value> {
    Ok(json!({"items": unsynced(&call.app, c)?, "next": null, "host": machine::host()}))
}

pub fn list_access(call: &Call, c: &Connection) -> Result<Value> {
    let mut q = c.prepare(
        "SELECT key_id, label, role, 1 FROM access JOIN key USING (key_id) WHERE folder_id=?1 AND revoked_at IS NULL
         UNION ALL SELECT key_id, label, role, download FROM share JOIN key USING (key_id)
         WHERE folder_id=?1 AND entry_id='' AND revoked_at IS NULL ORDER BY label",
    )?;
    let rows = q.query_map([call.need("folder_id")], |r| {
        Ok(json!({"key_id": r.get::<_, String>(0)?, "label": r.get::<_, String>(1)?, "role": r.get::<_, String>(2)?,
            "download": r.get::<_, bool>(3)?}))
    })?;
    Ok(json!({"items": rows.collect::<rusqlite::Result<Vec<_>>>()?, "next": null}))
}

/// The name of a key that can be given files.
pub fn key_label(c: &Connection, key: &str) -> Result<String> {
    superadmin::no_files(c, key)?;
    c.query_row(
        "SELECT label FROM key WHERE key_id=?1 AND revoked_at IS NULL AND key_id<>?2",
        [key, SERVER_KEY],
        |r| r.get(0),
    )
    .optional()?
    .ok_or_else(|| ApiError::not_found("key"))
}

/// Gives a key a role, whatever it had before.
pub fn grant(tx: &mut Tx, f: &Folder, key: &str, role: &str) -> Result<()> {
    let label = key_label(tx.c, key)?;
    let before: Option<String> = tx
        .c
        .query_row("SELECT role FROM access WHERE folder_id=?1 AND key_id=?2", [&f.id, key], |r| r.get(0))
        .optional()?;
    crate::shares::drop_share(tx, &f.id, "", key)?;
    if before.as_deref() == Some(role) {
        return Ok(());
    }
    tx.c.execute(
        "INSERT INTO access VALUES (?1,?2,?3) ON CONFLICT DO UPDATE SET role=?3",
        [&f.id, key, role],
    )?;
    let msg = format!("{} made {label} {role} of the folder {}", tx.who.label(), f.name);
    let data = json!({"target_key_id": key, "before": before, "after": role});
    tx.event(Event::new("access.set", msg).folder(&f.id, &f.name).data(data))?;
    tx.fx.access.insert(key.into());
    Ok(())
}

pub fn set_access(call: &Call, tx: &mut Tx) -> Result<Value> {
    let f = find(call, tx.c)?;
    let (key, role) = (call.need("key_id"), call.need("role"));
    let download = !call.has("download") || call.flag("download");
    if download {
        grant(tx, &f, key, role)?;
    } else {
        // Without a row in `access` nothing can sync it, whatever the version of the app.
        let label = key_label(tx.c, key)?;
        let had: Option<String> =
            tx.c.query_row(
                "DELETE FROM access WHERE folder_id=?1 AND key_id=?2 RETURNING role",
                [&f.id, key],
                |r| r.get(0),
            )
            .optional()?;
        // The share keeps its ID, because links and bookmarks name it.
        let was = crate::shares::before(tx.c, &f.id, "", key)?;
        crate::shares::put(tx, &f.id, "", key, role, false, &call.who().key_id)?;
        if was.as_ref().is_none_or(|w| w.0 != role) {
            let msg = format!(
                "{} made {label} {role} of the folder {}, without downloading",
                tx.who.label(),
                f.name
            );
            let data = json!({"target_key_id": key, "before": had.or(was.map(|w| w.0)), "after": role, "download": false});
            tx.event(Event::new("access.set", msg).folder(&f.id, &f.name).data(data))?;
        }
    }
    Ok(json!({"folder_id": f.id, "key_id": key, "role": role, "download": download}))
}

pub fn remove_access(call: &Call, tx: &mut Tx) -> Result<Value> {
    let f = find(call, tx.c)?;
    let key = call.need("key_id");
    let label = key_label(tx.c, key)?;
    let before: Option<String> = tx
        .c
        .query_row("SELECT role FROM access WHERE folder_id=?1 AND key_id=?2", [&f.id, key], |r| r.get(0))
        .optional()?;
    let shared = crate::shares::drop_share(tx, &f.id, "", key)?;
    if let Some(before) = before.or(shared.map(|s| s.0)) {
        tx.c.execute("DELETE FROM access WHERE folder_id=?1 AND key_id=?2", [&f.id, key])?;
        let msg = format!("{} took away {label}'s access to the folder {}", tx.who.label(), f.name);
        let data = json!({"target_key_id": key, "before": before});
        tx.event(Event::new("access.removed", msg).folder(&f.id, &f.name).data(data))?;
        tx.fx.access.insert(key.into());
    }
    Ok(json!({}))
}
