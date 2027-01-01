//! The super admin (docs/keys.md §2 and §11): one key that runs the server and has no files.
//!
//! What is left to it is decided in `only`, and each time takes a code of its own. Its key alone opens
//! nothing. It signs in on the web page, together with a code from an authenticator app (codes.rs).

use crate::{
    app::{App, lock},
    auth::{Caller, denied},
    db::Tx,
    error::{ApiError, Result},
    event::Event,
    keys,
    ops::Call,
    problems::Problem,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::sync::Mutex;
use trove_core::{hash::Hash, secret};

pub const SCOPE: &str = "super";
/// How long a session lasts without anybody using the page, and in all.
pub const IDLE: i64 = 900_000;
pub const LONGEST: i64 = 12 * 3_600_000;
const PENDING: i64 = 3_600_000;

/// A key that was shown to an admin and is not in use yet: who that is, its hash and until when it counts.
pub type Shown = Mutex<Option<(String, Hash, i64)>>;

pub fn find(c: &Connection) -> Result<Option<String>> {
    let mut q =
        c.prepare_cached("SELECT key_id FROM key WHERE revoked_at IS NULL AND scopes LIKE '%\"super\"%'")?;
    Ok(q.query_row([], |r| r.get(0)).optional()?)
}

/// Whether the caller may do what is left to the super admin. Servers from before 0.7 have none at first. Until
/// somebody makes one, their admins go on as before.
pub fn may(c: &Connection, who: &Caller) -> Result<bool> {
    Ok(who.has(SCOPE) || (who.admin() && find(c)?.is_none()))
}

pub fn refused(what: &str) -> ApiError {
    let mut e = denied("scope", SCOPE, format!("Only the super admin can {what}."));
    e.hint = Some("Sign in on the web page with the super admin's key.".into());
    e
}

/// Changing any of these could weaken the server for everybody or hide what somebody did.
/// The address is where new computers and lost keys are sent.
const SETTINGS: &[&str] = &["address", "chip_check", "trusted_proxies", "tls_names", "event_retention_days"];
/// What changes or ends the key in `key_id`, and the device in `device_id`.
const KEYS: &[&str] = &[
    "roll_key",
    "revoke_key",
    "create_deploy_link",
    "remove_deploy_link",
    "approve_key_request",
    "remove_code",
];
const DEVICES: &[&str] = &["update_device", "revoke_device", "reset_chip"];

/// Whether a request does something that is left to the super admin. This is the only place that decides it:
/// `http::permit` asks for every request, before anything runs.
pub fn only(call: &Call, c: &Connection, who: &Caller) -> Result<bool> {
    let op = call.op.name;
    if call.op.who.0 == SCOPE {
        return Ok(true);
    }
    if op == "update_config" {
        return Ok(SETTINGS.iter().any(|s| call.has(s)));
    }
    // They also tell about the super admin, and about admins.
    if op == "update_alerts" {
        return Ok(true);
    }
    let gives = call.texts("scopes").contains(&"admin");
    if op == "create_key" {
        return Ok(gives);
    }
    let key: Option<String> = if op == "update_key" || KEYS.contains(&op) {
        call.text("key_id").map(String::from)
    } else if DEVICES.contains(&op) && call.need("device_id") != who.device_id {
        c.query_row("SELECT key_id FROM device WHERE device_id=?1", [call.need("device_id")], |r| r.get(0))
            .optional()?
    } else {
        None
    };
    let Some(key) = key else { return Ok(false) };
    let scopes: Option<String> =
        c.query_row("SELECT scopes FROM key WHERE key_id=?1", [&key], |r| r.get(0)).optional()?;
    let admin = scopes.is_some_and(|s| s.contains("\"admin\""));
    if op == "update_key" {
        // The role itself, also one's own, and the name of an admin. Colors and groups are for everybody.
        let named = call.has("label") && admin && key != who.key_id;
        return Ok(named || (call.has("scopes") && (gives || admin) && gives != admin));
    }
    Ok(admin && (key != who.key_id || who.has(SCOPE)))
}

/// Refuses to give the super admin files or computers.
pub fn no_files(c: &Connection, key: &str) -> Result<()> {
    if find(c)?.as_deref() == Some(key) {
        return Err(ApiError::invalid(
            "The super admin runs the server and has no files or computers of its own.",
        )
        .hint("Use the key of a person."));
    }
    Ok(())
}

pub fn insert(tx: &mut Tx) -> Result<(String, String)> {
    keys::insert_key(tx, "Super admin", &["admin".into(), SCOPE.into()], &[])
}

/// On a server that has no super admin yet. The first call shows a key and changes nothing. Only the second,
/// with that key, puts it in force, so that nobody is left with a super admin whose key they did not keep.
pub fn create_super_admin(call: &Call, tx: &mut Tx) -> Result<Value> {
    if find(tx.c)?.is_some() {
        return Err(ApiError::invalid("This server has a super admin already.").hint(LOST));
    }
    let by = &call.who().key_id;
    let Some(given) = call.text("key") else {
        let s = secret::new(secret::KEY);
        *lock(&call.app.super_key) = Some((by.clone(), secret::stored(&s), call.now + PENDING));
        return Ok(json!({"secret": s, "created": false}));
    };
    let hash = secret::parse(given).ok().map(|s| secret::stored(&s));
    let fits =
        lock(&call.app.super_key).as_ref().is_some_and(|p| p.0 == *by && p.2 > call.now && Some(p.1) == hash);
    let Some(hash) = hash.filter(|_| fits) else {
        return Err(ApiError::invalid(
            "That is not the key that was shown last. Start again to get a new one.",
        ));
    };
    let (key, _) = insert(tx)?;
    tx.c.execute("UPDATE key_secret SET secret_hash=?2 WHERE key_id=?1", params![key, hash.as_bytes()])?;
    Ok(json!({"created": true, "key_id": key}))
}

pub const LOST: &str =
    "If its key or its phone is lost, run this on the server: trove-server recover-super-admin";

/// `trove-server recover-super-admin`: a new key for the super admin, who then sets up a code again.
pub fn renew(tx: &mut Tx) -> Result<String> {
    let Some(key) = find(tx.c)? else {
        return Ok(insert(tx)?.1);
    };
    tx.c.execute(
        "UPDATE key_secret SET expires_at=?2 WHERE key_id=?1 AND (expires_at IS NULL OR expires_at>?2)",
        params![key, tx.now],
    )?;
    crate::codes::forget(tx.c, &key)?;
    tx.c.execute(
        "UPDATE device SET revoked_at=?2 WHERE key_id=?1 AND kind<>'direct' AND revoked_at IS NULL",
        params![key, tx.now],
    )?;
    let s = keys::new_secret(tx.c, &key, tx.now)?;
    tx.event(
        Event::new("auth.super", "The super admin's key was replaced by a command on the server itself")
            .data(json!({"target_key_id": key, "how": "command"})),
    )?;
    Ok(s)
}

/// Tells people about every sign-in of the super admin and every wrong code. It is news and not a problem that
/// can be solved, so it is told once and not shown on the overview.
pub fn news(_: &App, c: &Connection, now: i64) -> Result<Vec<Problem>> {
    let mut q = c.prepare_cached(
        "SELECT id, type, message, ip FROM event WHERE at>?1 AND (type='auth.super' OR
         (type='auth.denied' AND data LIKE '%\"reason\":\"code\"%'
         AND EXISTS (SELECT 1 FROM key k WHERE k.key_id=event.key_id AND k.scopes LIKE '%\"super\"%'))) ORDER BY id",
    )?;
    let rows = q.query_map([now - crate::config::DAY], |r| {
        let (id, denied, message, ip): (i64, bool, String, Option<String>) =
            (r.get(0)?, r.get::<_, String>(1)? == "auth.denied", r.get(2)?, r.get(3)?);
        let text = if denied {
            format!("Somebody at {} has the super admin's key and gave a wrong code.", ip.unwrap_or_default())
        } else {
            format!("{message}.")
        };
        Ok(Problem {
            kind: NEWS,
            about: id.to_string(),
            serious: false,
            wait: 0,
            title: if denied { "Wrong code for the super admin" } else { "Super admin" },
            text: format!(
                "{text} If that was not you, run this on the server: trove-server recover-super-admin"
            ),
            detail: None,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}
pub const NEWS: &str = "super_admin";
