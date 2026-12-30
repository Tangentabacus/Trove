//! Health, settings and snapshots (docs/api.md §3, §7, docs/storage.md §8).

use crate::{
    app::App,
    config::{Config, DAY},
    db::{Tx, meta, set_meta},
    error::{ApiError, Result},
    event::{Actor, Event},
    http::{Body, Response, blocking, json_reply},
    keys::at,
    ops::{Call, Later},
};
use rusqlite::{Connection, params};
use serde_json::{Map, Value, json};
use std::{
    fs,
    sync::{Arc, Mutex, atomic::Ordering},
    time::Instant,
};
use trove_core::time::now_ms;

pub fn get_health(call: &Call, _: &Connection) -> Result<Value> {
    let status = if call.app.open_setup() { "setup_required" } else { "ok" };
    Ok(json!({"status": status, "version": env!("CARGO_PKG_VERSION"), "api": ["v1"]}))
}

/// Free and total bytes of the disk that holds a path.
pub fn space(path: &std::path::Path) -> Option<(u64, u64)> {
    let s = rustix::fs::statvfs(path).ok()?;
    Some((s.f_bavail * s.f_frsize, s.f_blocks * s.f_frsize))
}

pub fn get_status(call: &Call, c: &Connection) -> Result<Value> {
    let app = &call.app;
    app.flush_log();
    let config = app.config();
    let one =
        |sql: &str| -> Result<i64> { Ok(c.query_row(sql, [], |r| r.get::<_, Option<i64>>(0))?.unwrap_or(0)) };
    let mut disks: Vec<Value> = Vec::new();
    let (mut missing, mut issues, mut indexing) = (Vec::new(), 0, Vec::new());
    let mut add = |path: &std::path::Path, holds: &str| {
        use std::os::unix::fs::MetadataExt;
        let (Some((free, total)), Ok(m)) = (space(path), fs::metadata(path)) else { return };
        if let Some(d) = disks.iter_mut().find(|d| d["dev"] == m.dev()) {
            d["holds"].as_array_mut().expect("a list").push(holds.into());
            return;
        }
        let want = config.min_free(total);
        disks.push(json!({
            "dev": m.dev(), "path": path, "free_bytes": free, "total_bytes": total, "min_free_bytes": want,
            "low": free < want, "holds": [holds]
        }));
    };
    add(&app.data, "Trove's own data");
    for h in app.handles() {
        let s = h.state();
        let name: String =
            c.query_row("SELECT name FROM folder WHERE folder_id=?1", [&h.id], |r| r.get(0))?;
        if s.missing {
            missing.push(json!({"folder_id": h.id, "name": name, "directory": h.directory}));
        } else {
            add(&h.directory, &name);
        }
        if s.indexing {
            indexing.push(name);
        }
        issues += s.issues.len();
    }
    for d in &mut disks {
        d.as_object_mut().expect("an object").remove("dev");
    }
    let mut reports = c.prepare(
        "SELECT status FROM device_folder JOIN device USING (device_id) JOIN folder USING (folder_id)
         WHERE revoked_at IS NULL AND removed_at IS NULL",
    )?;
    for s in reports.query_map([], |r| r.get::<_, String>(0))? {
        let v: Value = serde_json::from_str(&s?).unwrap_or_default();
        issues += v["issues"].as_array().map_or(0, Vec::len);
    }
    let limit = call.now - config.silent_after_days * DAY;
    let mut q = c.prepare(
        "SELECT d.device_id, d.name, k.label, d.last_seen_at FROM device d JOIN key k USING (key_id)
         WHERE d.kind='sync' AND d.revoked_at IS NULL AND d.last_seen_at<?1 ORDER BY d.last_seen_at",
    )?;
    let silent = q
        .query_map([limit], |r| {
            Ok(json!({"device_id": r.get::<_, String>(0)?, "name": r.get::<_, String>(1)?,
                "key_label": r.get::<_, String>(2)?, "last_seen_at": at(r.get(3)?)}))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let recent = |result: &str| -> Result<i64> {
        Ok(c.query_row(
            "SELECT count(*) FROM event WHERE at>?1 AND result=?2",
            params![call.now - DAY, result],
            |r| r.get(0),
        )?)
    };
    let when = |name: &str| -> Result<Value> { Ok(at(meta(c, name)?.and_then(|v| v.parse().ok()))) };
    Ok(json!({
        "version": env!("CARGO_PKG_VERSION"), "server_name": config.server_name,
        "uptime_seconds": (call.now - app.started) / 1000,
        "disks": disks,
        "counts": {
            "keys": one("SELECT count(*) FROM key WHERE revoked_at IS NULL AND key_id<>'key_server'")?,
            "devices": one("SELECT count(*) FROM device WHERE revoked_at IS NULL AND kind='sync'")?,
            "folders": one("SELECT count(*) FROM folder WHERE removed_at IS NULL")?,
            "files": one("SELECT count(*) FROM entry JOIN folder USING (folder_id) WHERE removed_at IS NULL AND deleted_at IS NULL AND type='file'")?,
        },
        "files_bytes": one("SELECT sum(size) FROM entry JOIN folder USING (folder_id) WHERE removed_at IS NULL AND deleted_at IS NULL")?,
        "old_versions_bytes": one("SELECT sum(size) FROM version JOIN content USING (content_hash)")?,
        "last_snapshot_at": when("snapshot_at")?,
        "last_scrub_at": at(Some(app.last_scrub.load(Ordering::Relaxed)).filter(|t| *t > 0)),
        "damaged_files": one("SELECT count(*) FROM library WHERE damaged=1")?,
        "missing_folders": missing, "indexing_folders": indexing, "silent_devices": silent, "open_issues": issues,
        "last_24_hours": {"denied": recent("denied")?, "failed": recent("failed")?},
        "machine": {"cores": app.machine.cores, "memory_bytes": app.machine.memory, "aes": app.machine.aes},
        "backup_paths": backup_paths(app, c)?, "away": crate::away::summary(app, c)?,
    }))
}

pub fn get_config(call: &Call, _: &Connection) -> Result<Value> {
    Ok(call.app.config().json())
}

pub fn update_config(call: &Call, tx: &mut Tx) -> Result<Value> {
    let (before, after) = Config::update(tx.c, &call.args)?;
    if !after.is_empty() {
        config_event(tx, before, after)?;
    }
    Ok(Config::load(tx.c)?.json())
}

pub fn config_event(tx: &mut Tx, before: Map<String, Value>, after: Map<String, Value>) -> Result<()> {
    let names: Vec<&str> = after.keys().map(String::as_str).collect();
    let msg = format!("{} changed {}", tx.who.label(), names.join(", "));
    tx.event(Event::new("config.updated", msg).data(json!({"before": before, "after": after})))?;
    tx.fx.config = true;
    Ok(())
}

/// Every directory that a full backup needs.
fn backup_paths(app: &App, c: &Connection) -> Result<Vec<String>> {
    let mut out = vec![app.data.display().to_string()];
    let mut q = c.prepare("SELECT directory FROM folder WHERE removed_at IS NULL ORDER BY directory")?;
    for d in q.query_map([], |r| r.get::<_, String>(0))? {
        let d = d?;
        use std::os::unix::fs::MetadataExt;
        let dev = |p: &std::path::Path| fs::metadata(p).map(|m| m.dev()).ok();
        // Directories mounted inside /data are easily left out of a copy of it.
        let inside = std::path::Path::new(&d).starts_with(&app.data)
            && dev(std::path::Path::new(&d)) == dev(&app.data);
        if !inside {
            out.push(d);
        }
    }
    Ok(out)
}

/// Writes `backup/trove.db`, a consistent copy that does not stop anybody.
pub fn snapshot(app: &App, who: Actor) -> Result<(u64, u64)> {
    static ONE: Mutex<()> = Mutex::new(());
    let _one = crate::app::lock(&ONE);
    let started = Instant::now();
    let dir = app.data.join("backup");
    fs::create_dir_all(&dir)?;
    let (tmp, to) = (dir.join("trove.db.tmp"), dir.join("trove.db"));
    let _ = fs::remove_file(&tmp);
    let c = Connection::open(&app.db.path)?;
    c.busy_timeout(std::time::Duration::from_secs(30))?;
    c.execute(
        "VACUUM INTO ?1",
        [tmp.to_str().ok_or_else(|| ApiError::invalid("The data path is not valid Unicode"))?],
    )?;
    let bytes = fs::metadata(&tmp)?.len();
    fs::File::open(&tmp)?.sync_all()?;
    fs::rename(&tmp, &to)?;
    fs::write(dir.join("paths.txt"), app.db.read(|c| backup_paths(app, c))?.join("\n") + "\n")?;
    let _ = fs::File::open(&dir).and_then(|d| d.sync_all());
    let ms = started.elapsed().as_millis() as u64;
    app.db.write(who, |tx| {
        set_meta(tx.c, "snapshot_at", &now_ms().to_string())?;
        tx.event(
            Event::new("server.snapshot", "A snapshot of the database was written")
                .data(json!({"bytes": bytes, "ms": ms})),
        )
    })?;
    Ok((bytes, ms))
}

pub fn create_snapshot(call: Call, _: Body) -> Later<Response> {
    Box::pin(async move {
        let v = blocking(move || {
            let app: Arc<App> = call.app.clone();
            let (bytes, ms) = snapshot(&app, call.actor)?;
            Ok(json!({"bytes": bytes, "ms": ms}))
        })
        .await?;
        Ok(json_reply(200, &v))
    })
}
