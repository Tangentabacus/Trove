//! What people can do about the backup (docs/api.md §3).

use super::{
    KEEP_DAYS, Mark, Plan, held, held_for, job, mark,
    place::{Place, Target},
    plan, put_mark, report,
    restore::{Kit, stage},
    seal::Held,
    secret, server_id, set_held, set_secret,
};
use crate::{
    app::{App, lock},
    db::{Tx, set_meta},
    error::{ApiError, Result},
    event::Event,
    http::{Body, Response, blocking, json_reply},
    keys::at,
    machine,
    ops::{Call, Later},
};
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::{
    collections::HashSet,
    fs, io,
    os::unix::fs::MetadataExt,
    path::PathBuf,
    sync::{Arc, atomic::Ordering},
};
use trove_core::{id, time::now_ms};

#[derive(Default, Deserialize)]
#[serde(default)]
struct Form {
    code: String,
    kind: String,
    path: String,
    endpoint: String,
    region: String,
    bucket: String,
    prefix: String,
    access_key: String,
    secret_key: String,
    keep_days: Option<i64>,
    encrypted: Option<bool>,
    password: String,
}

fn bad(e: &io::Error) -> ApiError {
    let hint = if e.kind() == io::ErrorKind::PermissionDenied {
        "Give the user that Trove runs as permission to write there."
    } else {
        "Nothing was changed."
    };
    ApiError::invalid(super::sentence(e)).hint(hint)
}

/// Disks and shares that a backup could go to: what is mounted, and is not where the files are.
fn choices(app: &App, c: &Connection) -> Result<Vec<Value>> {
    let mut used: Vec<PathBuf> = vec![app.data.clone()];
    let mut q = c.prepare("SELECT directory FROM folder WHERE removed_at IS NULL")?;
    used.extend(q.query_map([], |r| r.get::<_, String>(0))?.flatten().map(PathBuf::from));
    let disks: HashSet<u64> = used.iter().filter_map(|p| fs::metadata(p).ok()).map(|m| m.dev()).collect();
    let mut out: Vec<Value> = Vec::new();
    let extra = lock(&app.backup.extra).clone();
    for m in extra.into_iter().chain(crate::setup::mounts_for_files()) {
        if used.iter().any(|u| u.starts_with(&m) || m.starts_with(u))
            || out.iter().any(|v| v["path"] == json!(m))
        {
            continue;
        }
        let (Some((free, total)), Ok(meta)) = (crate::status::space(&m), fs::metadata(&m)) else { continue };
        out.push(json!({
            "path": m, "free_bytes": free, "total_bytes": total, "same_disk": disks.contains(&meta.dev()),
            "network": matches!(machine::risky_for_database(&m), Some("NFS" | "SMB")),
        }));
    }
    Ok(out)
}

fn target(app: &App, c: &Connection, f: &Form) -> Result<Target> {
    Ok(if f.kind == "s3" {
        Target::S3 {
            endpoint: f.endpoint.trim().into(),
            region: f.region.trim().into(),
            bucket: f.bucket.trim().into(),
            prefix: f.prefix.trim().into(),
            access_key: f.access_key.trim().into(),
        }
    } else {
        // Only what was mounted for it, so that an admin key cannot make Trove write anywhere on the machine.
        if !choices(app, c)?.iter().any(|v| v["path"] == f.path.as_str()) {
            return Err(ApiError::invalid(format!("{} cannot be used for a backup", f.path)).hint(
                "It has to be another disk or share that is mounted on the server. In Docker, add it to the container as /backup. Without Docker, any directory can be named in TROVE_BACKUP.",
            ));
        }
        Target::Directory { path: f.path.clone().into() }
    })
}

async fn form(call: &Call, mut body: Body) -> Result<Form> {
    let v: Map<String, Value> = body.json(1 << 16).await?;
    let v = call.op.check(v)?;
    Ok(serde_json::from_value(Value::Object(v))?)
}

pub fn get_backup(call: &Call, c: &Connection) -> Result<Value> {
    let mut v = summary(&call.app, c)?;
    v["choices"] = choices(&call.app, c)?.into();
    v["host"] = machine::host().into();
    Ok(v)
}

/// How the backup is doing, also for `get_status`.
pub fn summary(app: &App, c: &Connection) -> Result<Value> {
    let (p, r, j) = (plan(c)?, report(c)?, job(c)?);
    let progress = lock(&app.backup.progress).clone();
    Ok(json!({
        "target": p.as_ref().map(|p| &p.target),
        "where": p.as_ref().map(|p| p.target.words()),
        "keep_days": p.as_ref().map(|p| p.keep_days),
        "encrypted": p.as_ref().is_some_and(|p| p.encrypted), "open_copy": r.open_copy,
        "finished_at": at(r.finished_at), "tried_at": at(r.tried_at), "error": r.error,
        "files": r.files, "bytes": r.bytes, "copied": r.copied, "left_out": r.left_out, "examples": r.examples,
        "check": r.check.map(|c| json!({"at": at(Some(c.at)), "files": c.files, "bytes": c.bytes, "damaged": c.damaged})),
        "progress": progress,
        "restoring": j.map(|j| json!({"folders": j.folders.len(), "error": j.error})),
    }))
}

pub fn set_backup(call: Call, body: Body) -> Later<Response> {
    Box::pin(async move {
        let f = form(&call, body).await?;
        let v = blocking(move || set(&call, &f)).await?;
        Ok(json_reply(200, &v))
    })
}

fn set(call: &Call, f: &Form) -> Result<Value> {
    let app = &call.app;
    let (target, old) = app.db.read(|c| Ok((target(app, c, f)?, plan(c)?)))?;
    let secret = if f.secret_key.is_empty() { secret(&app.data) } else { f.secret_key.clone() };
    if target.is_cloud() && (secret.trim().is_empty() || f.access_key.trim().is_empty()) {
        return Err(ApiError::invalid("The key ID and the secret key of the storage are missing"));
    }
    let encrypted = f.encrypted.unwrap_or(old.as_ref().is_some_and(|o| o.encrypted));
    if !encrypted && !f.password.is_empty() {
        return Err(ApiError::invalid("There is a password, but the backup is not to be encrypted"));
    }
    let mut place = Place::open(&target, &secret, encrypted).map_err(|e| bad(&e))?;
    let here = server_id(app)?;
    let there = mark(&place).map_err(|e| bad(&e))?;
    if let Some(m) = there.as_ref().filter(|m| m.server_id != here) {
        return Err(ApiError::invalid(format!(
            "The backup of another server, {}, is there already",
            m.server_name
        ))
        .hint("Choose another disk. In a bucket, choose another directory."));
    }
    let backup_id = there.as_ref().map_or_else(|| id::new("bak_", call.now), |m| m.backup_id.clone());
    let key = if encrypted {
        let h = key(app, there.as_ref(), &backup_id, &f.password)?;
        place.unlock(h.seal().map_err(|e| bad(&e))?);
        Some(h)
    } else {
        None
    };
    place.probe().map_err(|e| bad(&e))?;
    let lock = key.as_ref().map(|k| k.lock.clone());
    if let Some(m) = there.as_ref().filter(|m| m.lock != lock) {
        put_mark(&place, &Mark { lock: lock.clone(), ..m.clone() }).map_err(|e| bad(&e))?;
    }
    if there.is_none() {
        let m = Mark {
            lock,
            backup_id: backup_id.clone(),
            server_id: here,
            server_name: app.config().server_name.clone(),
            finished_at: None,
            files: 0,
            bytes: 0,
        };
        put_mark(&place, &m).map_err(|e| bad(&e))?;
    }
    if target.is_cloud() {
        set_secret(&app.data, &secret)?;
    }
    if let Some(k) = &key {
        set_held(&app.data, k)?;
    }
    let same = old.as_ref().is_some_and(|o| o.backup_id == backup_id);
    let new = Plan {
        backup_id,
        keep_days: f.keep_days.or(old.as_ref().map(|o| o.keep_days)).unwrap_or(KEEP_DAYS),
        encrypted,
        since: old.filter(|_| same).map_or(call.now, |o| o.since),
        target,
    };
    let words = new.target.words();
    app.db.write(call.actor.clone(), |tx| {
        set_meta(tx.c, "backup", &serde_json::to_string(&new)?)?;
        if !same {
            set_meta(tx.c, "backup_report", "{}")?;
        }
        let msg = format!("{} set up the backup to {words}", tx.who.label());
        tx.event(
            Event::new("config.updated", msg).data(
                json!({"after": {"backup": words, "keep_days": new.keep_days, "encrypted": encrypted}}),
            ),
        )
    })?;
    app.backup.cancel.store(true, Ordering::Relaxed);
    app.backup.asked.store(true, Ordering::Relaxed);
    app.db.read(|c| get_backup(call, c))
}

/// The key of an encrypted backup: a new one, the one that this server has, or the one that the password opens.
fn key(app: &App, there: Option<&Mark>, backup_id: &str, password: &str) -> Result<Held> {
    let Some(m) = there else { return Held::new(backup_id, password).map_err(|e| bad(&e)) };
    let known = held(&app.data).filter(|h| h.backup_id == backup_id);
    match (known, &m.lock) {
        (Some(h), _) if password.is_empty() => Ok(h),
        (Some(h), _) => h.change(password).map_err(|e| bad(&e)),
        (None, _) if password.is_empty() => {
            Err(ApiError::invalid("There is an encrypted backup of this server already. Type its password"))
        }
        (None, Some(l)) => Held::open(backup_id, l, password).map_err(|e| bad(&e)),
        (None, None) => Err(ApiError::invalid("The file backup.json in the backup is damaged")),
    }
}

pub fn remove_backup(call: &Call, tx: &mut Tx) -> Result<Value> {
    if let Some(p) = plan(tx.c)? {
        for n in ["backup", "backup_report"] {
            tx.c.execute("DELETE FROM meta WHERE name=?1", [n])?;
        }
        let msg = format!("{} turned off the backup to {}", tx.who.label(), p.target.words());
        tx.event(Event::new("config.updated", msg).data(json!({"before": {"backup": p.target.words()}})))?;
        let _ = fs::remove_file(super::secret_path(&call.app.data));
        call.app.backup.cancel.store(true, Ordering::Relaxed);
    }
    Ok(json!({}))
}

pub fn run_backup(call: &Call, c: &Connection) -> Result<Value> {
    if plan(c)?.is_none() && job(c)?.is_none() {
        return Err(ApiError::invalid("No backup is set up yet"));
    }
    call.app.backup.asked.store(true, Ordering::Relaxed);
    Ok(json!({"started": true}))
}

/// The finished backups at the place that somebody wants to restore from. Encrypted ones are not unlocked yet.
fn all_found(app: &App, f: &Form) -> Result<(Target, Vec<(Place, Mark)>)> {
    let target = app.db.read(|c| target(app, c, f))?;
    let mut all = Vec::new();
    for encrypted in [false, true].into_iter().filter(|e| f.encrypted.is_none_or(|f| f == *e)) {
        let place = Place::open(&target, &f.secret_key, encrypted).map_err(|e| bad(&e))?;
        if let Some(m) = mark(&place).map_err(|e| bad(&e))?.filter(|m| m.finished_at.is_some()) {
            all.push((place, m));
        }
    }
    if all.is_empty() {
        return Err(ApiError::invalid(format!("There is no finished backup at {}", target.words())));
    }
    Ok((target, all))
}

/// The one that is meant. Never guessed: whoever can write to the place can put an ordinary backup with a
/// later date beside an encrypted one.
fn found(app: &App, f: &Form) -> Result<(Target, Place, Mark)> {
    let (target, mut all) = all_found(app, f)?;
    if all.len() > 1 {
        return Err(ApiError::invalid(
            "There is an encrypted backup and one that is not. Say which with encrypted",
        ));
    }
    let (place, m) = all.remove(0);
    Ok((target, place, m))
}

fn offer(m: &Mark, encrypted: bool) -> Value {
    json!({
        "encrypted": encrypted, "server_name": m.server_name,
        "finished_at": m.finished_at, "files": m.files, "bytes": m.bytes,
    })
}

fn unlock(place: &mut Place, m: &Mark, password: &str) -> Result<Option<Held>> {
    let Some(lock) = m.lock.as_ref().filter(|_| place.encrypted) else { return Ok(None) };
    if password.is_empty() {
        return Err(ApiError::invalid("This backup is encrypted. Type its password"));
    }
    let h = Held::open(&m.backup_id, lock, password).map_err(|e| bad(&e))?;
    place.unlock(h.seal().map_err(|e| bad(&e))?);
    Ok(Some(h))
}

pub fn check_restore(call: Call, body: Body) -> Later<Response> {
    Box::pin(async move {
        let f = form(&call, body).await?;
        let v = blocking(move || {
            crate::setup::open(&call.app, &f.code)?;
            if f.kind.is_empty() {
                let v = call.app.db.read(|c| choices(&call.app, c))?;
                let mut list = Vec::new();
                for (v, encrypted) in v.iter().flat_map(|v| [(v, false), (v, true)]) {
                    let t = Target::Directory { path: v["path"].as_str().unwrap_or_default().into() };
                    let m = Place::open(&t, "", encrypted).and_then(|p| mark(&p)).ok().flatten();
                    if let Some(m) = m.filter(|m| m.finished_at.is_some()) {
                        let mut o = offer(&m, encrypted);
                        o["path"] = v["path"].clone();
                        list.push(o);
                    }
                }
                // The last one first. A copy from before the encryption can lie beside it.
                list.sort_by(|a, b| b["finished_at"].as_str().cmp(&a["finished_at"].as_str()));
                return Ok(json!({"found": list}));
            }
            let (_, mut all) = all_found(&call.app, &f)?;
            if all.len() > 1 {
                let list: Vec<Value> = all.iter().map(|(p, m)| offer(m, p.encrypted)).collect();
                return Ok(json!({"found": list}));
            }
            let (mut place, m) = all.remove(0);
            if place.encrypted && f.password.is_empty() {
                return Ok(json!({"server_name": m.server_name, "finished_at": m.finished_at, "encrypted": true, "locked": true}));
            }
            unlock(&mut place, &m, &f.password)?;
            let kit = Kit::fetch(&place, &call.app.data.join("backup/check")).map_err(|e| bad(&e))?;
            let folders: Vec<Value> = kit.folders().map_err(|e| bad(&e))?.into_iter()
                .map(|(n, files, bytes)| json!({"name": n, "files": files, "bytes": bytes})).collect();
            Ok(json!({"server_name": m.server_name, "finished_at": m.finished_at, "encrypted": place.encrypted, "folders": folders}))
        })
        .await?;
        Ok(json_reply(200, &v))
    })
}

/// Fetches the database and starts the server again with it.
fn begin(
    app: &Arc<App>,
    target: Target,
    place: &Place,
    m: &Mark,
    secret: &str,
    key: Option<&Held>,
    keep_days: i64,
) -> Result<Value> {
    let encrypted = place.encrypted;
    let plan = Plan { backup_id: m.backup_id.clone(), target, keep_days, since: now_ms(), encrypted };
    stage(&app.data, place, m, &plan, secret, key).map_err(|e| bad(&e))?;
    app.backup.cancel.store(true, Ordering::Relaxed);
    app.restart.notify_one();
    Ok(json!({"restarting": true}))
}

pub fn run_restore(call: Call, body: Body) -> Later<Response> {
    Box::pin(async move {
        let f = form(&call, body).await?;
        let v = blocking(move || {
            crate::setup::open(&call.app, &f.code)?;
            let (target, mut place, m) = found(&call.app, &f)?;
            let key = unlock(&mut place, &m, &f.password)?;
            begin(&call.app, target, &place, &m, &f.secret_key, key.as_ref(), KEEP_DAYS)
        })
        .await?;
        Ok(json_reply(200, &v))
    })
}

pub fn restore_backup(call: Call, _: Body) -> Later<Response> {
    Box::pin(async move {
        let v = blocking(move || {
            let app = &call.app;
            let p = app.db.read(plan)?.ok_or_else(|| ApiError::invalid("No backup is set up yet"))?;
            let secret = secret(&app.data);
            let place = super::open(app, &p).map_err(|e| bad(&e))?;
            let m = mark(&place).map_err(|e| bad(&e))?.filter(|m| m.finished_at.is_some());
            let m = m.ok_or_else(|| ApiError::invalid("No backup has finished yet"))?;
            let key =
                p.encrypted.then(|| held_for(&app.data, &p.backup_id)).transpose().map_err(|e| bad(&e))?;
            let v = begin(app, p.target.clone(), &place, &m, &secret, key.as_ref(), p.keep_days)?;
            let msg = format!(
                "{} brought the server back from the backup of {}",
                call.actor.label(),
                m.finished_at.unwrap_or_default()
            );
            app.log_event(
                &call.actor,
                Event::new("server.restored", msg).data(json!({"target": p.target.words()})),
            );
            Ok(v)
        })
        .await?;
        Ok(json_reply(200, &v))
    })
}
