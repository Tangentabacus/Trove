//! Keys and devices (docs/keys.md §3, §4; docs/api.md §4).

use crate::{
    app::{Handoff, lock},
    auth::{BROWSER_IDLE, Via},
    codes,
    db::{SERVER_KEY, Tx},
    error::{ApiError, Code, Result},
    event::Event,
    ops::Call,
    superadmin,
};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::{Map, Value, json};
use trove_core::{id, secret, time};

pub fn at(ms: Option<i64>) -> Value {
    ms.map_or(Value::Null, |m| time::format(m).into())
}

pub fn clean_label(what: &str, s: &str) -> Result<String> {
    let s = s.trim();
    if s.is_empty() || s.chars().count() > 100 || s.contains(char::is_control) {
        return Err(ApiError::invalid(format!("{what} must be 1 to 100 characters on one line")));
    }
    Ok(s.into())
}

fn access_of(c: &Connection, key: &str) -> Result<Value> {
    let mut q = c.prepare_cached(
        "SELECT folder_id, name, role FROM access JOIN folder USING (folder_id) WHERE key_id=?1 AND removed_at IS NULL ORDER BY name",
    )?;
    let rows = q.query_map([key], |r| {
        Ok(json!({"folder_id": r.get::<_, String>(0)?, "name": r.get::<_, String>(1)?, "role": r.get::<_, String>(2)?}))
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?.into())
}

struct Key {
    id: String,
    label: String,
    scopes: Vec<String>,
    created_at: i64,
    revoked_at: Option<i64>,
}

fn key_row(r: &Row) -> rusqlite::Result<Key> {
    Ok(Key {
        id: r.get(0)?,
        label: r.get(1)?,
        scopes: serde_json::from_str(r.get_ref(2)?.as_str()?).unwrap_or_default(),
        created_at: r.get(3)?,
        revoked_at: r.get(4)?,
    })
}

fn find_key(c: &Connection, id: &str) -> Result<Key> {
    c.query_row(
        "SELECT key_id, label, scopes, created_at, revoked_at FROM key WHERE key_id=?1",
        [id],
        key_row,
    )
    .optional()?
    .filter(|k| k.id != SERVER_KEY)
    .ok_or_else(|| ApiError::not_found("key"))
}
fn live_key(c: &Connection, id: &str) -> Result<Key> {
    let k = find_key(c, id)?;
    if k.revoked_at.is_some() {
        return Err(ApiError::invalid("This key is revoked. Create a new one instead."));
    }
    Ok(k)
}

/// The colors that users can have. The page knows how each looks on a light and on a dark background.
pub const COLORS: &[&str] =
    &["teal", "blue", "indigo", "purple", "pink", "red", "orange", "amber", "green", "slate"];

/// The color somebody chose, or one that follows from the key.
/// Slate is never picked for a person, so it stands for the super admin.
pub fn color(key: &str, chosen: Option<String>) -> String {
    let n = blake3::hash(key.as_bytes()).as_bytes()[0] as usize % (COLORS.len() - 1);
    chosen.unwrap_or_else(|| COLORS[n].into())
}

fn look_of(key: &str, scopes: &[String], chosen: Option<String>) -> String {
    match chosen {
        None if standing(scopes) == "super" => "slate".into(),
        c => color(key, c),
    }
}

/// What somebody is to the server.
fn standing(scopes: &[String]) -> &'static str {
    let has = |w: &str| scopes.iter().any(|s| s == w);
    if has(superadmin::SCOPE) {
        "super"
    } else if has("admin") {
        "admin"
    } else {
        "user"
    }
}

fn look(c: &Connection, key: &str) -> Result<(Option<String>, Option<String>)> {
    let mut q = c.prepare_cached("SELECT color, team FROM key_look WHERE key_id=?1")?;
    Ok(q.query_row([key], |r| Ok((r.get(0)?, r.get(1)?))).optional()?.unwrap_or_default())
}

fn key_json(c: &Connection, k: &Key) -> Result<Value> {
    let (chosen, group) = look(c, &k.id)?;
    let (codes, recovery) = codes::state(c, &k.id)?;
    let since: Option<i64> =
        c.query_row("SELECT max(created_at) FROM key_secret WHERE key_id=?1", [&k.id], |r| r.get(0))?;
    let (seen, devices): (Option<i64>, i64) = c.query_row(
        "SELECT max(last_seen_at), sum(kind IN ('sync','browser') AND revoked_at IS NULL) FROM device WHERE key_id=?1",
        [&k.id],
        |r| Ok((r.get(0)?, r.get::<_, Option<i64>>(1)?.unwrap_or(0))),
    )?;
    let grace: Option<i64> = c
        .query_row(
            "SELECT max(expires_at) FROM key_secret WHERE key_id=?1 AND expires_at>?2",
            params![k.id, time::now_ms()],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let deploy: Option<i64> = c
        .query_row("SELECT created_at FROM deploy_code WHERE key_id=?1", [&k.id], |r| r.get(0))
        .optional()?;
    Ok(json!({
        "key_id": k.id, "label": k.label, "scopes": k.scopes, "created_at": at(Some(k.created_at)),
        "revoked_at": at(k.revoked_at), "last_used_at": at(seen), "device_count": devices,
        "role": standing(&k.scopes), "color": look_of(&k.id, &k.scopes, chosen), "group": group,
        "secret_since": at(since), "code_since": codes, "recovery_codes_left": recovery, "old_secret_until": at(grace), "deploy_link_since": at(deploy), "access": access_of(c, &k.id)?,
    }))
}

pub fn get_self(call: &Call, c: &Connection) -> Result<Value> {
    let w = call.who();
    let device = c.query_row(
        &format!("SELECT {DEVICE_COLS} FROM device WHERE device_id=?1"),
        [&w.device_id],
        device_row,
    )?;
    let (codes, recovery) = codes::state(c, &w.key_id)?;
    let (chosen, group) = look(c, &w.key_id)?;
    Ok(json!({
        "color": look_of(&w.key_id, &w.scopes, chosen), "group": group,
        "role": standing(&w.scopes), "code_since": codes, "recovery_codes_left": recovery,
        // Servers from before 0.7 have no super admin until somebody makes one.
        "super_admin": superadmin::find(c)?.is_some(),
        "key_id": w.key_id, "label": w.key_label, "scopes": w.scopes, "access": access_of(c, &w.key_id)?,
        "device": device, "server_name": call.app.config().server_name, "version": env!("CARGO_PKG_VERSION"),
        "away": crate::away::address(c)?, "settings": settings_of(c, &w.key_id)?,
    }))
}

fn settings_of(c: &Connection, key: &str) -> Result<Value> {
    let mut q =
        c.prepare_cached("SELECT name, \"on\", version FROM key_setting WHERE key_id=?1 ORDER BY name")?;
    let all = q.query_map([key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    let (mut values, mut version) = (Map::new(), 0);
    for s in all {
        let (name, on, v): (String, bool, i64) = s?;
        values.insert(name, on.into());
        version = version.max(v);
    }
    Ok(json!({"version": version, "values": values}))
}

/// Remembers one setting of the app for all computers of the calling key.
pub fn put_setting(call: &Call, tx: &mut Tx) -> Result<Value> {
    let (key, name, on) = (&call.who().key_id, call.need("name"), call.flag("on"));
    if name.is_empty() || name.len() > 40 || !name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') {
        return Err(ApiError::invalid("A setting's name has up to 40 letters from a to z and underscores"));
    }
    let before = settings_of(tx.c, key)?;
    let values = before["values"].as_object().expect("it was made just now");
    if values.get(name).is_some_and(|v| *v == on) {
        return Ok(before);
    }
    if values.len() >= 100 && !values.contains_key(name) {
        return Err(ApiError::invalid("There are too many settings already"));
    }
    // The clock keeps it growing also after the server went back to a backup.
    let version = tx.now.max(before["version"].as_i64().unwrap_or(0) + 1);
    tx.c.execute(
        "INSERT INTO key_setting VALUES (?1,?2,?3,?4) ON CONFLICT DO UPDATE SET \"on\"=?3, version=?4",
        params![key, name, on, version],
    )?;
    tx.fx.settings.insert(key.clone());
    settings_of(tx.c, key)
}

pub fn list_keys(_: &Call, c: &Connection) -> Result<Value> {
    let mut q = c.prepare(
        "SELECT key_id, label, scopes, created_at, revoked_at FROM key WHERE key_id<>?1 ORDER BY key_id",
    )?;
    let keys: Vec<Key> = q.query_map([SERVER_KEY], key_row)?.collect::<rusqlite::Result<_>>()?;
    let items = keys.iter().map(|k| key_json(c, k)).collect::<Result<Vec<_>>>()?;
    Ok(json!({"items": items, "next": null}))
}

pub fn get_key(call: &Call, c: &Connection) -> Result<Value> {
    let k = find_key(c, call.need("key_id"))?;
    let mut v = key_json(c, &k)?;
    v["devices"] = devices(c, "WHERE key_id=?1 ORDER BY created_at DESC", [&k.id])?.into();
    v["shared_with"] = shares(c, "s.key_id=?1", &k.id)?.into();
    v["shares"] = shares(c, "s.shared_by=?1", &k.id)?.into();
    Ok(v)
}

/// Single files and directories that were shared with a key, or by it.
fn shares(c: &Connection, which: &str, key: &str) -> Result<Vec<Value>> {
    let mut q = c.prepare(&format!(
        "SELECT f.folder_id, f.name, e.entry_id, e.name, s.role, s.download, s.created_at, w.key_id, w.label, b.key_id, b.label
         FROM share s JOIN folder f USING (folder_id) LEFT JOIN entry e ON e.entry_id=s.entry_id
         JOIN key w ON w.key_id=s.key_id JOIN key b ON b.key_id=s.shared_by
         WHERE {which} AND f.removed_at IS NULL AND e.deleted_at IS NULL AND w.revoked_at IS NULL
         ORDER BY s.created_at DESC LIMIT 500"
    ))?;
    let rows = q.query_map([key], |r| {
        let text = |i| r.get::<_, Option<String>>(i);
        Ok(json!({
            "folder_id": text(0)?, "folder_name": text(1)?, "entry_id": text(2)?, "name": text(3)?, "role": text(4)?,
            "download": r.get::<_, bool>(5)?, "shared_at": at(r.get(6)?),
            "with": {"key_id": text(7)?, "label": text(8)?}, "by": {"key_id": text(9)?, "label": text(10)?},
        }))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn rename_group(call: &Call, tx: &mut Tx) -> Result<Value> {
    let from = call.need("from");
    let to = call.text("to").map(|t| clean_label("to", t)).transpose()?;
    let n = tx.c.execute("UPDATE key_look SET team=?2 WHERE team=?1", params![from, to])?;
    if n == 0 {
        return Err(ApiError::not_found("group"));
    }
    let msg = match &to {
        Some(t) => format!("{} renamed the group {from} to {t}", tx.who.label()),
        None => format!("{} dissolved the group {from}", tx.who.label()),
    };
    let data = json!({"before": {"group": from}, "after": {"group": to}});
    tx.event(Event::new("key.updated", msg).data(data))?;
    Ok(json!({"changed": n}))
}

/// A new secret for a key, stored as its hash.
pub fn new_secret(c: &Connection, key: &str, now: i64) -> Result<String> {
    let s = secret::new(secret::KEY);
    c.execute(
        "INSERT INTO key_secret VALUES (?1,?2,?3,NULL)",
        params![secret::stored(&s).as_bytes(), key, now],
    )?;
    Ok(s)
}

pub fn key_json_by_id(c: &Connection, id: &str) -> Result<Value> {
    key_json(c, &find_key(c, id)?)
}

pub fn with_secret(app: &crate::app::App, mut v: Value, s: &str) -> Value {
    v["pairing_link"] = app.pairing_link(s).into();
    v["secret"] = s.into();
    v
}

/// Creates a key with its `direct` device. The new key acts itself when nobody else is there to act.
pub fn insert_key(
    tx: &mut Tx,
    label: &str,
    scopes: &[String],
    access: &[(String, String)],
) -> Result<(String, String)> {
    let key = id::new("key_", tx.now);
    tx.c.execute(
        "INSERT INTO key (key_id, label, scopes, created_at) VALUES (?1,?2,?3,?4)",
        params![key, label, serde_json::to_string(scopes)?, tx.now],
    )?;
    let device = id::new("dev_", tx.now);
    tx.c.execute(
        "INSERT INTO device (device_id, key_id, kind, name, created_at) VALUES (?1,?2,'direct',?3,?4)",
        params![device, key, label, tx.now],
    )?;
    let s = new_secret(tx.c, &key, tx.now)?;
    if tx.who.key_id.is_none() {
        tx.who.key_id = Some(key.clone());
        tx.who.key_label = Some(label.into());
        tx.who.device_id = Some(device);
        tx.who.device_name = Some(label.into());
    }
    let mut names = Vec::new();
    for (f, role) in access {
        let name: String = tx
            .c
            .query_row("SELECT name FROM folder WHERE folder_id=?1 AND removed_at IS NULL", [f], |r| r.get(0))
            .optional()?
            .ok_or_else(|| ApiError::not_found("folder"))?;
        let n = tx.c.execute("INSERT OR IGNORE INTO access VALUES (?1,?2,?3)", params![f, key, role])?;
        if n == 0 {
            return Err(ApiError::invalid("access names the same folder twice"));
        }
        names.push(json!({"folder_id": f, "name": name, "role": role}));
    }
    let msg = format!("{} created the key {label}", tx.who.label());
    tx.event(
        Event::new("key.created", msg).data(json!({"target_key_id": key, "scopes": scopes, "access": names})),
    )?;
    Ok((key, s))
}

pub fn create_key(call: &Call, tx: &mut Tx) -> Result<Value> {
    let label = clean_label("label", call.need("label"))?;
    let mut scopes: Vec<String> = call.texts("scopes").into_iter().map(String::from).collect();
    scopes.sort();
    scopes.dedup();
    let access: Vec<(String, String)> = call
        .args
        .get("access")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|a| (a["folder_id"].as_str().unwrap_or("").into(), a["role"].as_str().unwrap_or("").into()))
        .collect();
    let (key, s) = insert_key(tx, &label, &scopes, &access)?;
    Ok(with_secret(&call.app, key_json(tx.c, &find_key(tx.c, &key)?)?, &s))
}

/// Refuses a change that would leave nobody able to manage the server.
fn keep_an_admin(c: &Connection, except: &str) -> Result<()> {
    let mut q =
        c.prepare("SELECT key_id, label, scopes, created_at, revoked_at FROM key WHERE revoked_at IS NULL")?;
    let keys: Vec<Key> = q.query_map([], key_row)?.collect::<rusqlite::Result<_>>()?;
    if keys.iter().any(|k| k.id != except && k.scopes.iter().any(|s| s == "admin")) {
        return Ok(());
    }
    Err(ApiError::of(Code::LastAdmin).hint("Give another key the admin scope first."))
}

pub fn update_key(call: &Call, tx: &mut Tx) -> Result<Value> {
    let k = live_key(tx.c, call.need("key_id"))?;
    let (mut before, mut after) = (Map::new(), Map::new());
    if let Some(l) = call.text("label") {
        let l = clean_label("label", l)?;
        if l != k.label {
            before.insert("label".into(), k.label.clone().into());
            after.insert("label".into(), l.clone().into());
            tx.c.execute("UPDATE key SET label=?2 WHERE key_id=?1", [&k.id, &l])?;
            tx.c.execute("UPDATE device SET name=?2 WHERE key_id=?1 AND kind='direct'", [&k.id, &l])?;
        }
    }
    if call.has("scopes") {
        let mut s: Vec<String> = call.texts("scopes").into_iter().map(String::from).collect();
        if superadmin::find(tx.c)?.as_deref() == Some(&k.id) {
            return Err(ApiError::invalid("The super admin always has all rights. Nobody can change that"));
        }
        s.sort();
        s.dedup();
        let admin = |l: &[String]| l.iter().any(|s| s == "admin");
        if admin(&k.scopes) && !admin(&s) {
            keep_an_admin(tx.c, &k.id)?;
        }
        if s != k.scopes {
            before.insert("scopes".into(), json!(k.scopes));
            after.insert("scopes".into(), json!(s));
            tx.c.execute("UPDATE key SET scopes=?2 WHERE key_id=?1", [&k.id, &serde_json::to_string(&s)?])?;
            tx.fx.access.insert(k.id.clone());
        }
    }
    let (old_color, old_group) = look(tx.c, &k.id)?;
    let color = if call.has("color") { call.text("color").map(String::from) } else { old_color.clone() };
    let group = match call.text("group") {
        Some(g) => Some(clean_label("group", g)?),
        None if call.has("group") => None,
        None => old_group.clone(),
    };
    for (name, old, new) in [("color", &old_color, &color), ("group", &old_group, &group)] {
        if old != new {
            before.insert(name.into(), json!(old));
            after.insert(name.into(), json!(new));
        }
    }
    tx.c.execute(
        "INSERT INTO key_look VALUES (?1,?2,?3) ON CONFLICT DO UPDATE SET color=?2, team=?3",
        params![k.id, color, group],
    )?;
    if !after.is_empty() {
        // The role is what somebody looks for later, so it is said and not only in the data.
        let is = |v: Option<&Value>| v.is_some_and(|v| v.to_string().contains("\"admin\""));
        let (by, was, now) = (tx.who.label(), is(before.get("scopes")), is(after.get("scopes")));
        let msg = match (was, now) {
            (false, true) => format!("{by} made {} an admin", k.label),
            (true, false) => format!("{by} took the admin role from {}", k.label),
            _ => format!("{by} changed the key {}", k.label),
        };
        tx.event(
            Event::new("key.updated", msg)
                .data(json!({"target_key_id": k.id, "before": before, "after": after})),
        )?;
    }
    key_json(tx.c, &find_key(tx.c, &k.id)?)
}

pub fn roll_key(call: &Call, tx: &mut Tx) -> Result<Value> {
    let k = live_key(tx.c, call.need("key_id"))?;
    let (grace, revoke) = (call.whole("grace_seconds").unwrap_or(0), call.flag("revoke_devices"));
    if grace > 0 && k.scopes.iter().any(|s| s == superadmin::SCOPE) {
        return Err(ApiError::invalid("The old key of the super admin ends at once"));
    }
    if grace > 0 && revoke {
        return Err(ApiError::invalid(
            "revoke_devices cannot be combined with grace_seconds: a leaked key must stop now",
        ));
    }
    let msg = format!("{} replaced the secret of the key {}", tx.who.label(), k.label);
    replace_secret(call, tx, &k, grace, revoke, msg)
}

/// Gives a key a new secret, which the answer holds.
fn replace_secret(call: &Call, tx: &mut Tx, k: &Key, grace: i64, revoke: bool, msg: String) -> Result<Value> {
    let until = tx.now + grace * 1000;
    // An older secret that was still in its grace period ends here.
    tx.c.execute(
        "UPDATE key_secret SET expires_at=?2 WHERE key_id=?1 AND expires_at>?2",
        params![k.id, tx.now],
    )?;
    tx.c.execute(
        "UPDATE key_secret SET expires_at=?2 WHERE key_id=?1 AND expires_at IS NULL",
        params![k.id, until],
    )?;
    let s = new_secret(tx.c, &k.id, tx.now)?;
    // Codes made with the old secret end with it.
    lock(&call.app.handoffs).retain(|_, h| h.key_id != k.id || h.device_id.is_some());
    let own: Option<String> = tx
        .c
        .query_row("SELECT device_id FROM device WHERE key_id=?1 AND kind='direct'", [&k.id], |r| r.get(0))
        .optional()?;
    lock(&call.app.links).retain(|_, l| Some(&l.device_id) != own.as_ref());
    let gone = if revoke {
        // Otherwise whoever connected a computer with it could do so again.
        tx.c.execute("DELETE FROM deploy_code WHERE key_id=?1", [&k.id])?;
        tx.c.execute("DELETE FROM known_browser WHERE key_id=?1", [&k.id])?;
        revoke_devices(tx, "WHERE key_id=?1 AND kind IN ('sync','browser')", [&k.id], "key_rolled")?
    } else {
        vec![]
    };
    let grace_until = at((grace > 0).then_some(until));
    tx.event(
        Event::new("key.rolled", msg)
            .data(json!({"target_key_id": k.id, "grace_until": grace_until, "devices_revoked": gone})),
    )?;
    let mut v = key_json(tx.c, k)?;
    v["devices"] =
        devices(tx.c, "WHERE key_id=?1 AND revoked_at IS NULL AND kind<>'direct' ORDER BY name", [&k.id])?
            .into();
    Ok(with_secret(&call.app, v, &s))
}

/// How long a request for a new key waits for an admin.
const REQUEST_LIFE: i64 = 7 * crate::config::DAY;
/// How long a key can be collected again, in case the answer was lost on the way.
const CLAIM_AGAIN: i64 = 600_000;
/// Open requests in all, and from one address. Anybody can ask, so there has to be an end to it.
const REQUESTS: (usize, usize) = (50, 5);

/// Somebody who lost their key asks for a new one. This proves nothing about who they are: the code on their
/// screen does, once an admin has heard it from the owner of the key.
pub fn request_key(call: &Call, tx: &mut Tx) -> Result<Value> {
    let name = clean_label("name", call.need("name"))?;
    tx.c.execute("DELETE FROM key_request WHERE expires_at<=?1", [tx.now])?;
    let group = |ip: &Option<String>| ip.as_ref()?.parse().ok().map(crate::net::group);
    let from: Vec<Option<String>> =
        tx.c.prepare("SELECT ip FROM key_request")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
    let mine = group(&tx.who.ip);
    let here = from.iter().filter(|ip| group(ip) == mine).count();
    if from.len() >= REQUESTS.0 || here >= REQUESTS.1 {
        return Err(ApiError::new(Code::RateLimited, "Too many people are asking for a new key already")
            .hint("Talk to the person who runs this server."));
    }
    let (id, token) = (id::new("req_", tx.now), secret::new(secret::REQUEST));
    let code = secret::digits();
    let expires = tx.now + REQUEST_LIFE;
    tx.c.execute(
        "INSERT INTO key_request (request_id, name, code, token_hash, ip, created_at, expires_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7)",
        params![id, name, code, secret::stored(&token).as_bytes(), tx.who.ip, tx.now, expires],
    )?;
    let from = tx.who.ip.clone().unwrap_or_default();
    tx.event(
        Event::new("key.requested", format!("Somebody at {from} asked for a new key, as {name}"))
            .data(json!({"request_id": id, "name": name})),
    )?;
    Ok(json!({"request_id": id, "token": token, "code": code, "expires_at": at(Some(expires))}))
}

/// The new secret is made here and not on approval, so that it is never stored, and the admin never sees it.
pub fn claim_key(call: &Call, tx: &mut Tx) -> Result<Value> {
    let gone = || ApiError { denied: Some(("unknown", None)), ..ApiError::of(Code::Unauthorized) };
    let token = secret::parse(call.need("token")).map_err(|_| gone())?;
    type Row = (String, Option<String>, Option<String>);
    let row: Option<Row> = tx
        .c
        .query_row(
            "SELECT request_id, r.key_id, a.label FROM key_request r LEFT JOIN key a ON a.key_id=r.approved_by
             WHERE token_hash=?1 AND expires_at>?2",
            params![secret::stored(&token).as_bytes(), tx.now],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((id, key, by)) = row else { return Err(gone()) };
    let Some(key) = key else { return Ok(json!({"state": "waiting"})) };
    let k = live_key(tx.c, &key)?;
    tx.c.execute(
        "UPDATE key_request SET expires_at=min(expires_at,?2) WHERE request_id=?1",
        params![id, tx.now + CLAIM_AGAIN],
    )?;
    let msg = format!("The lost key of {} was replaced, as {} had approved", k.label, by.unwrap_or_default());
    let mut v = replace_secret(call, tx, &k, 0, false, msg)?;
    v["state"] = "approved".into();
    Ok(v)
}

const REQUEST_COLS: &str = "request_id, name, ip, created_at, expires_at, key_id";

fn request_row(r: &Row) -> rusqlite::Result<Value> {
    Ok(json!({
        "request_id": r.get::<_, String>(0)?, "name": r.get::<_, String>(1)?, "ip": r.get::<_, Option<String>>(2)?,
        "created_at": at(r.get(3)?), "expires_at": at(r.get(4)?), "key_id": r.get::<_, Option<String>>(5)?,
    }))
}

pub fn list_key_requests(call: &Call, c: &Connection) -> Result<Value> {
    let mut q = c.prepare(&format!(
        "SELECT {REQUEST_COLS} FROM key_request WHERE expires_at>?1 AND key_id IS NULL ORDER BY created_at"
    ))?;
    let items: Vec<Value> = q.query_map([call.now], request_row)?.collect::<rusqlite::Result<_>>()?;
    Ok(json!({"items": items, "next": null}))
}

/// A request that nobody has decided on yet, and its code.
fn open_request(call: &Call, tx: &Tx) -> Result<(Value, String)> {
    tx.c.query_row(
        &format!(
            "SELECT {REQUEST_COLS}, code FROM key_request WHERE request_id=?1 AND expires_at>?2 AND key_id IS NULL"
        ),
        params![call.need("request_id"), tx.now],
        |r| Ok((request_row(r)?, r.get(6)?)),
    )
    .optional()?
    .ok_or_else(|| ApiError::not_found("request"))
}

pub fn approve_key_request(call: &Call, tx: &mut Tx) -> Result<Value> {
    let (mut v, code) = open_request(call, tx)?;
    let k = live_key(tx.c, call.need("key_id"))?;
    if k.scopes.iter().any(|s| s == superadmin::SCOPE) {
        return Err(
            ApiError::invalid("The super admin's key is not given out this way.").hint(superadmin::LOST)
        );
    }
    let given: String = call.need("code").chars().filter(char::is_ascii_digit).collect();
    if given != code {
        return Err(ApiError::invalid("That is not the code on the screen of whoever asked.")
            .hint("Ask the owner of the key to read it to you. If they did not ask for a new key, somebody else did: dismiss the request."));
    }
    tx.c.execute(
        "UPDATE key_request SET key_id=?2, approved_by=?3 WHERE request_id=?1",
        params![v["request_id"].as_str(), k.id, call.who().key_id],
    )?;
    let msg = format!("{} approved a new key for {}", tx.who.label(), k.label);
    tx.event(
        Event::new("key.request_approved", msg)
            .data(json!({"request_id": v["request_id"], "target_key_id": k.id})),
    )?;
    v["key_id"] = k.id.into();
    Ok(v)
}

pub fn dismiss_key_request(call: &Call, tx: &mut Tx) -> Result<Value> {
    let (v, _) = open_request(call, tx)?;
    tx.c.execute("DELETE FROM key_request WHERE request_id=?1", [v["request_id"].as_str()])?;
    let msg = format!(
        "{} refused a new key to somebody who asked as {}",
        tx.who.label(),
        v["name"].as_str().unwrap_or("")
    );
    tx.event(
        Event::new("key.request_dismissed", msg)
            .data(json!({"request_id": v["request_id"], "name": v["name"]})),
    )?;
    Ok(v)
}

pub fn revoke_key(call: &Call, tx: &mut Tx) -> Result<Value> {
    let k = find_key(tx.c, call.need("key_id"))?;
    if superadmin::find(tx.c)?.as_deref() == Some(&k.id) {
        return Err(ApiError::of(Code::LastAdmin).hint("The super admin stays. Replace its key instead."));
    }
    if k.revoked_at.is_none() {
        if k.scopes.iter().any(|s| s == "admin") {
            keep_an_admin(tx.c, &k.id)?;
        }
        tx.c.execute("UPDATE key SET revoked_at=?2 WHERE key_id=?1", params![k.id, tx.now])?;
        tx.c.execute(
            "UPDATE key_secret SET expires_at=?2 WHERE key_id=?1 AND (expires_at IS NULL OR expires_at>?2)",
            params![k.id, tx.now],
        )?;
        tx.c.execute("DELETE FROM deploy_code WHERE key_id=?1", [&k.id])?;
        let gone = revoke_devices(tx, "WHERE key_id=?1", [&k.id], "key_revoked")?;
        tx.fx.access.insert(k.id.clone());
        let msg = format!("{} revoked the key {}", tx.who.label(), k.label);
        tx.event(
            Event::new("key.revoked", msg).data(json!({"target_key_id": k.id, "devices_revoked": gone})),
        )?;
    }
    key_json(tx.c, &find_key(tx.c, &k.id)?)
}

/// Makes the link that sets up many computers with a key. It ends the one before.
pub fn create_deploy_link(call: &Call, tx: &mut Tx) -> Result<Value> {
    let k = live_key(tx.c, call.need("key_id"))?;
    superadmin::no_files(tx.c, &k.id)?;
    let code = secret::new(secret::DEPLOY);
    tx.c.execute(
        "INSERT INTO deploy_code VALUES (?1,?2,?3) ON CONFLICT (key_id) DO UPDATE SET code_hash=?2, created_at=?3",
        params![k.id, secret::stored(&code).as_bytes(), tx.now],
    )?;
    let msg = format!("{} made a link that connects computers to the key {}", tx.who.label(), k.label);
    tx.event(Event::new("key.deploy_link", msg).data(json!({"target_key_id": k.id, "on": true})))?;
    Ok(json!({"key_id": k.id, "link": call.app.pairing_link(&code)}))
}

pub fn remove_deploy_link(call: &Call, tx: &mut Tx) -> Result<Value> {
    let k = find_key(tx.c, call.need("key_id"))?;
    if tx.c.execute("DELETE FROM deploy_code WHERE key_id=?1", [&k.id])? > 0 {
        let msg = format!("{} ended the link that connects computers to the key {}", tx.who.label(), k.label);
        tx.event(Event::new("key.deploy_link", msg).data(json!({"target_key_id": k.id, "on": false})))?;
    }
    key_json(tx.c, &k)
}

const DEVICE_COLS: &str = "device_id, key_id, kind, name, added_by, shared, platform, app_version, created_at, last_seen_at, last_ip,
    expires_at, revoked_at, (SELECT label FROM key WHERE key_id=device.key_id),
    (SELECT created_at FROM device_chip WHERE device_id=device.device_id)";

fn device_row(r: &Row) -> rusqlite::Result<Value> {
    let text = |i| r.get::<_, Option<String>>(i);
    Ok(json!({
        "device_id": text(0)?, "key_id": text(1)?, "kind": text(2)?, "name": text(3)?, "added_by": text(4)?,
        "shared": r.get::<_, bool>(5)?, "platform": text(6)?, "app_version": text(7)?, "created_at": at(r.get(8)?),
        "last_seen_at": at(r.get(9)?), "last_ip": text(10)?, "expires_at": at(r.get(11)?), "revoked_at": at(r.get(12)?),
        "key_label": text(13)?, "chip_since": at(r.get(14)?),
    }))
}

pub fn devices(c: &Connection, tail: &str, p: impl rusqlite::Params) -> Result<Vec<Value>> {
    let mut q = c.prepare(&format!("SELECT {DEVICE_COLS} FROM device {tail}"))?;
    let mut list: Vec<Value> = q.query_map(p, device_row)?.collect::<rusqlite::Result<_>>()?;
    for d in &mut list {
        d["folders"] = device_folders(c, d["device_id"].as_str().unwrap_or(""))?;
    }
    Ok(list)
}

/// What a device last said about each folder, and how far behind it is.
fn device_folders(c: &Connection, device: &str) -> Result<Value> {
    let mut q = c.prepare_cached(
        "SELECT f.folder_id, f.name, d.cursor, d.status, d.reported_at FROM device_folder d JOIN folder f USING (folder_id)
         WHERE d.device_id=?1 AND f.removed_at IS NULL AND d.reported_at IS NOT NULL ORDER BY f.name",
    )?;
    type Line = (String, String, String, String, i64);
    let rows: Vec<Line> = q
        .query_map([device], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for (folder, name, cursor, status, reported) in rows {
        let mut v: Value = serde_json::from_str(&status).unwrap_or_else(|_| json!({}));
        let seq: i64 = cursor.split('-').next().and_then(|s| s.parse().ok()).unwrap_or(0);
        let behind: i64 = c.query_row(
            "SELECT count(*) FROM entry WHERE folder_id=?1 AND rev>?2",
            params![folder, seq],
            |r| r.get(0),
        )?;
        v["folder_id"] = folder.into();
        v["name"] = name.into();
        v["behind"] = behind.into();
        v["reported_at"] = at(Some(reported));
        out.push(v);
    }
    Ok(out.into())
}

pub fn list_devices(call: &Call, c: &Connection) -> Result<Value> {
    let w = call.who();
    let key = call.text("key_id");
    if key.is_some_and(|k| k != w.key_id) && !w.has("audit.read") {
        return Err(ApiError::not_found("key"));
    }
    let key = if w.has("audit.read") { key.map(String::from) } else { Some(w.key_id.clone()) };
    let items = devices(
        c,
        "WHERE kind<>'library' AND (?1 IS NULL OR key_id=?1) AND (kind<>'browser' OR (revoked_at IS NULL AND expires_at>?3))
         AND (?2 IS NULL OR EXISTS (SELECT 1 FROM device_folder f WHERE f.device_id=device.device_id AND f.folder_id=?2))
         ORDER BY revoked_at IS NOT NULL, name",
        params![key, call.text("folder_id"), call.now],
    )?;
    Ok(json!({"items": items, "next": null}))
}

/// The public key of a computer's security chip.
pub fn chip_of(c: &Connection, device: &str) -> Result<Option<Vec<u8>>> {
    Ok(c.query_row("SELECT public_key FROM device_chip WHERE device_id=?1", [device], |r| r.get(0))
        .optional()?)
}

/// A device that the caller may see, or change when `change` is set.
pub fn device_for(call: &Call, c: &Connection, change: bool) -> Result<Value> {
    let w = call.who();
    let mut list = devices(c, "WHERE device_id=?1 AND kind<>'library'", [call.need("device_id")])?;
    let all = if change { w.admin() } else { w.has("audit.read") };
    list.pop()
        .filter(|d| all || d["key_id"] == w.key_id.as_str())
        .ok_or_else(|| ApiError::not_found("device"))
}

pub fn get_device(call: &Call, c: &Connection) -> Result<Value> {
    let mut d = device_for(call, c, false)?;
    d["added"] = devices(c, "WHERE added_by=?1 ORDER BY created_at", [call.need("device_id")])?.into();
    Ok(d)
}

pub fn update_device(call: &Call, tx: &mut Tx) -> Result<Value> {
    let d = device_for(call, tx.c, true)?;
    let name = clean_label("name", call.need("name"))?;
    if d["kind"] == "direct" {
        return Err(ApiError::invalid("This is the key itself. Rename it with update_key."));
    }
    if d["name"] != name.as_str() {
        tx.c.execute("UPDATE device SET name=?2 WHERE device_id=?1", [call.need("device_id"), &name])?;
        let msg =
            format!("{} renamed the device {} to {name}", tx.who.label(), d["name"].as_str().unwrap_or(""));
        tx.event(Event::new("device.updated", msg).data(json!({
            "target_device_id": d["device_id"], "before": {"name": d["name"]}, "after": {"name": name}
        })))?;
    }
    device_for(call, tx.c, true)
}

/// Ends devices, with an event for each. Returns their IDs.
pub fn revoke_devices(
    tx: &mut Tx,
    which: &str,
    p: impl rusqlite::Params,
    cause: &str,
) -> Result<Vec<String>> {
    let rows: Vec<(String, String)> =
        tx.c.prepare(&format!("SELECT device_id, name FROM device {which} AND revoked_at IS NULL"))?
            .query_map(p, |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
    for (id, name) in &rows {
        tx.c.execute("UPDATE device SET revoked_at=?2 WHERE device_id=?1", params![id, tx.now])?;
        let msg = format!("{} cut off the device {name}", tx.who.label());
        tx.event(Event::new("device.revoked", msg).data(json!({"target_device_id": id, "cause": cause})))?;
        tx.fx.revoked_devices.insert(id.clone());
    }
    Ok(rows.into_iter().map(|r| r.0).collect())
}

pub fn revoke_device(call: &Call, tx: &mut Tx) -> Result<Value> {
    let w = call.who();
    let d = device_for(call, tx.c, true)?;
    let id = call.need("device_id");
    if d["kind"] == "direct" {
        return Err(ApiError::invalid("This is the key itself. Use roll_key to replace its secret."));
    }
    // A stolen computer must not be able to cut off the rest, also not from a page that it opened.
    if (w.kind == "sync" || w.added) && id != w.device_id {
        let what = match w.kind.as_str() {
            "sync" => "A computer can only cut off itself.",
            _ => {
                "This page was opened from a computer, so it can only sign itself out. Sign out and in again with your key to cut off others."
            }
        };
        return Err(crate::auth::denied("scope", "a key or browser", what.into()));
    }
    let mut gone = revoke_devices(tx, "WHERE device_id=?1", [id], "request")?;
    if !call.flag("keep_added") {
        let mut todo = vec![id.to_string()];
        while let Some(by) = todo.pop() {
            let next = revoke_devices(tx, "WHERE added_by=?1", [&by], "added_by_revoked")?;
            todo.extend(next.iter().cloned());
            gone.extend(next);
        }
    }
    Ok(json!({"revoked": gone}))
}

pub fn register_device(call: &Call, tx: &mut Tx) -> Result<Value> {
    let w = call.who();
    if w.via == Via::Device {
        return Err(ApiError::new(
            Code::Forbidden,
            "Registering a device needs the key itself or a handoff code.",
        )
        .hint("Use create_handoff to add a device from this one."));
    }
    let kind = call.need("kind");
    if w.via == Via::Deploy && kind != "sync" {
        return Err(ApiError::invalid("This link only connects computers"));
    }
    let kept = codes::at_sign_in(call, tx)?;
    let mut added_by = None;
    if let Some((by, made_for, _)) = &w.handoff {
        if *made_for != kind {
            return Err(ApiError::invalid(format!("This code is for a {made_for} device")));
        }
        // A stolen computer must not leave a way back in behind it.
        if let Some(by) = by
            && !crate::auth::alive(tx.c, by, tx.now)?
        {
            return Err(ApiError::of(Code::Unauthorized));
        }
        added_by.clone_from(by);
    }
    let name = clean_label("name", call.need("name"))?;
    // So that a computer that is connected again, with another chip, is not in the list twice.
    if let Some(old) = call.text("replaces").and_then(|t| secret::parse(t).ok()) {
        let old = secret::stored(&old);
        revoke_devices(
            tx,
            "WHERE key_id=?1 AND kind='sync' AND token_hash=?2",
            params![w.key_id, old.as_bytes()],
            "replaced",
        )?;
    }
    let token = secret::new(secret::DEVICE);
    let id = id::new("dev_", tx.now);
    let idle = if w.has(superadmin::SCOPE) { superadmin::IDLE } else { BROWSER_IDLE };
    let expires = (kind == "browser").then_some(tx.now + idle);
    tx.c.execute(
        "INSERT INTO device (device_id, key_id, kind, name, token_hash, added_by, shared, platform, app_version, created_at,
         last_seen_at, last_ip, expires_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?10,?11,?12)",
        params![
            id,
            w.key_id,
            kind,
            name,
            secret::stored(&token).as_bytes(),
            added_by,
            call.flag("shared"),
            call.text("platform"),
            call.text("app_version"),
            tx.now,
            tx.who.ip,
            expires
        ],
    )?;
    // One use, also when two arrive at once: this transaction is the only one running.
    if let Some((_, _, code)) = &w.handoff
        && lock(&call.app.handoffs).remove(code).is_none()
    {
        return Err(ApiError::of(Code::Unauthorized));
    }
    let msg = format!(
        "{} added the {} {name}",
        tx.who.label(),
        if kind == "sync" { "computer" } else { "browser" }
    );
    (tx.who.device_id, tx.who.device_name) = (Some(id.clone()), Some(name));
    tx.event(Event::new("device.registered", msg).data(json!({
        "added_by": added_by, "kind": kind, "shared": call.flag("shared"), "platform": call.text("platform"),
        "app_version": call.text("app_version"), "deployed": w.via == Via::Deploy,
    })))?;
    let mut v =
        tx.c.query_row(&format!("SELECT {DEVICE_COLS} FROM device WHERE device_id=?1"), [&id], device_row)?;
    // Only a code covers what comes next, and not a browser that is known.
    if kept.as_object().is_some_and(|k| !k.is_empty()) {
        call.app.codes.cover(&id, tx.now);
    }
    for (name, value) in kept.as_object().into_iter().flatten() {
        v[name] = value.clone();
    }
    v["token"] = token.into();
    Ok(v)
}

pub fn create_handoff(call: &Call, tx: &mut Tx) -> Result<Value> {
    let w = call.who();
    superadmin::no_files(tx.c, &w.key_id)?;
    let (kind, life) = if call.need("kind") == "browser" { ("browser", 60_000) } else { ("sync", 600_000) };
    let code = secret::new(secret::HANDOFF);
    let expires = tx.now + life;
    // Made with the key itself, there is no device that vouches for the new one.
    let by = (w.via == Via::Device).then(|| w.device_id.clone());
    let h = Handoff { key_id: w.key_id.clone(), device_id: by, kind, expires };
    let mut all = lock(&call.app.handoffs);
    all.retain(|_, h| h.expires > tx.now);
    all.insert(secret::stored(&code), h);
    let link = match kind {
        "browser" => format!("{}/#code={code}", call.app.origin()),
        _ => call.app.pairing_link(&code),
    };
    Ok(json!({"link": link, "code": code, "expires_at": at(Some(expires))}))
}
