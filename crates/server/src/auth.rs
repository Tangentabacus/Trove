//! Who is calling, and what they may do (docs/keys.md §2, §8).

use crate::{
    app::{App, Later, lock},
    db::Tx,
    error::{ApiError, Code, Result},
    event::{Actor, Event},
    index::hash_col,
    superadmin,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::json;
use std::{collections::HashMap, net::IpAddr, sync::Mutex};
use trove_core::{hash::Hash, secret};

pub const BROWSER_IDLE: i64 = 12 * 3_600_000;
/// The scopes that an admin can give. The super admin has one more, which nobody can.
pub const SCOPES: &[&str] = &["admin", "audit.read", "config.write", "folders.create"];
pub const ROLES: &[&str] = &["viewer", "editor", "owner"];

pub fn role_rank(role: &str) -> usize {
    ROLES.iter().position(|r| *r == role).map_or(0, |i| i + 1)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Via {
    Key,
    Device,
    Handoff,
    /// The code that sets up many computers.
    Deploy,
}

#[derive(Clone, Debug)]
pub struct Caller {
    pub key_id: String,
    pub key_label: String,
    /// What this credential may use, which can be less than the key has.
    pub scopes: Vec<String>,
    pub device_id: String,
    pub device_name: String,
    pub kind: String,
    /// Whether another device opened it, as the app does with a browser.
    pub added: bool,
    pub via: Via,
    /// For a handoff: the device that made it, the kind of device it is for, and the code's hash.
    pub handoff: Option<(Option<String>, &'static str, Hash)>,
    /// Whether the server knows the security chip of this computer.
    pub chip: bool,
    /// Whether the computer has shown within the last hour that it has this chip.
    pub proven: bool,
    /// The hash of the token of a device, if that is what it sent.
    pub token: Option<Hash>,
    last_seen: Option<i64>,
    last_ip: Option<String>,
    /// When the session of a browser ends if it is not used.
    expires: Option<i64>,
}

impl Caller {
    pub fn has(&self, scope: &str) -> bool {
        self.scopes.iter().any(|s| s == scope || (s == "admin" && scope != superadmin::SCOPE))
    }
    pub fn admin(&self) -> bool {
        self.has("admin")
    }
    pub fn actor(&self, ip: IpAddr, request_id: &str, operation: &'static str) -> Actor {
        Actor {
            key_id: Some(self.key_id.clone()),
            key_label: Some(self.key_label.clone()),
            device_id: Some(self.device_id.clone()),
            device_name: Some(self.device_name.clone()),
            ip: Some(ip.to_string()),
            request_id: Some(request_id.into()),
            operation: Some(operation),
        }
    }
    pub fn role(&self, c: &Connection, folder: &str) -> Result<Option<String>> {
        let mut q = c.prepare_cached(
            "SELECT role FROM access JOIN folder USING (folder_id) WHERE folder_id=?1 AND key_id=?2 AND removed_at IS NULL",
        )?;
        Ok(q.query_row([folder, &self.key_id], |r| r.get(0)).optional()?)
    }
}

fn scopes_of(json: &str) -> Vec<String> {
    serde_json::from_str(json).unwrap_or_default()
}

/// What a device may use of its key's scopes. A browser opened from the tray gets none. A sync device can only
/// make folders, so that people can add their own Documents without having the key at hand.
fn device_scopes(json: &str, kind: &str, added: bool) -> Vec<String> {
    let scopes = scopes_of(json);
    if kind == "direct" || (kind == "browser" && !added) {
        return scopes;
    }
    let makes = kind == "sync" && scopes.iter().any(|s| s == "admin" || s == "folders.create");
    if makes { vec!["folders.create".into()] } else { vec![] }
}

/// The reason when a session has ended. The app makes a new one, so this is nothing for the log.
pub const SESSION_OVER: &str = "session";

/// Looks a secret up. The error is the reason, which only the log gets to see.
pub fn authenticate(
    app: &App,
    c: &Connection,
    token: &str,
    now: i64,
) -> Result<std::result::Result<Caller, &'static str>> {
    let canonical = match secret::parse(token) {
        Ok(t) => t,
        Err(secret::Bad::Checksum) => return Ok(Err("checksum")),
        Err(secret::Bad::Form) => return Ok(Err("unknown")),
    };
    let hash = secret::stored(&canonical);
    if canonical.starts_with(secret::KEY) {
        let mut q = c.prepare_cached(
            "SELECT k.key_id, k.label, k.scopes, k.revoked_at, s.expires_at, d.device_id, d.last_seen_at, d.last_ip
             FROM key_secret s JOIN key k USING (key_id) JOIN device d ON d.key_id=k.key_id AND d.kind='direct'
             WHERE s.secret_hash=?1",
        )?;
        let row = q
            .query_row([hash.as_bytes()], |r| {
                let label: String = r.get(1)?;
                let caller = Caller {
                    key_id: r.get(0)?,
                    device_name: label.clone(),
                    key_label: label,
                    scopes: scopes_of(r.get_ref(2)?.as_str()?),
                    device_id: r.get(5)?,
                    kind: "direct".into(),
                    added: false,
                    via: Via::Key,
                    handoff: None,
                    chip: false,
                    proven: false,
                    token: None,
                    last_seen: r.get(6)?,
                    last_ip: r.get(7)?,
                    expires: None,
                };
                Ok((caller, r.get::<_, Option<i64>>(3)?, r.get::<_, Option<i64>>(4)?))
            })
            .optional()?;
        return Ok(match row {
            None => Err("unknown"),
            Some((_, Some(_), _)) => Err("revoked"),
            Some((_, _, Some(end))) if end <= now => Err("expired"),
            Some((c, ..)) => Ok(c),
        });
    }
    let session = canonical.starts_with(secret::SESSION);
    if session || canonical.starts_with(secret::DEVICE) {
        let device = if session { app.chips.device(&hash, now) } else { None };
        if session && device.is_none() {
            return Ok(Err(SESSION_OVER));
        }
        let mut q = c.prepare_cached(
            "SELECT k.key_id, k.label, k.scopes, k.revoked_at, d.revoked_at, d.expires_at, d.device_id, d.name, d.kind,
             d.added_by, d.last_seen_at, d.last_ip, EXISTS (SELECT 1 FROM device_chip x WHERE x.device_id=d.device_id),
             d.created_at
             FROM device d JOIN key k USING (key_id) WHERE d.token_hash=?1 OR d.device_id=?2",
        )?;
        let row = q
            .query_row(params![(!session).then_some(hash.as_bytes()), device], |r| {
                let kind: String = r.get(8)?;
                let added = r.get::<_, Option<String>>(9)?.is_some();
                let scopes = device_scopes(r.get_ref(2)?.as_str()?, &kind, added);
                let caller = Caller {
                    key_id: r.get(0)?,
                    key_label: r.get(1)?,
                    scopes,
                    device_id: r.get(6)?,
                    device_name: r.get(7)?,
                    kind,
                    added,
                    via: Via::Device,
                    handoff: None,
                    chip: r.get(12)?,
                    proven: session,
                    token: (!session).then_some(hash),
                    last_seen: r.get(10)?,
                    last_ip: r.get(11)?,
                    expires: r.get(5)?,
                };
                let ended: Option<i64> = r.get::<_, Option<i64>>(3)?.or(r.get(4)?);
                let mut end: Option<i64> = r.get(5)?;
                if caller.has(superadmin::SCOPE) {
                    // However busy the page is, somebody has to come back with a code within the day.
                    let last = r.get::<_, i64>(13)? + superadmin::LONGEST;
                    end = Some(end.map_or(last, |e| e.min(last)));
                }
                Ok((caller, ended, end))
            })
            .optional()?;
        return Ok(match row {
            None => Err("unknown"),
            Some((_, Some(_), _)) => Err("revoked"),
            Some((_, _, Some(end))) if end <= now => Err("expired"),
            Some((c, ..)) => Ok(c),
        });
    }
    if canonical.starts_with(secret::HANDOFF) {
        let Some(h) = lock(&app.handoffs).get(&hash).cloned() else { return Ok(Err("unknown")) };
        if h.expires <= now {
            return Ok(Err("expired"));
        }
        let label: Option<String> = c
            .query_row("SELECT label FROM key WHERE key_id=?1 AND revoked_at IS NULL", [&h.key_id], |r| {
                r.get(0)
            })
            .optional()?;
        let Some(label) = label else { return Ok(Err("revoked")) };
        let device_id = match &h.device_id {
            Some(d) => d.clone(),
            None => direct_device(c, &h.key_id)?,
        };
        return Ok(Ok(Caller {
            key_id: h.key_id,
            device_name: label.clone(),
            key_label: label,
            scopes: vec![],
            device_id,
            kind: "handoff".into(),
            added: false,
            via: Via::Handoff,
            handoff: Some((h.device_id, h.kind, hash)),
            chip: false,
            proven: false,
            token: None,
            last_seen: Some(now),
            last_ip: None,
            expires: None,
        }));
    }
    if canonical.starts_with(secret::DEPLOY) {
        let mut q = c.prepare_cached(
            "SELECT k.key_id, k.label, d.device_id FROM deploy_code s JOIN key k USING (key_id)
             JOIN device d ON d.key_id=k.key_id AND d.kind='direct' WHERE s.code_hash=?1 AND k.revoked_at IS NULL",
        )?;
        let row = q
            .query_row([hash.as_bytes()], |r| {
                let label: String = r.get(1)?;
                Ok(Caller {
                    key_id: r.get(0)?,
                    device_name: label.clone(),
                    key_label: label,
                    scopes: vec![],
                    device_id: r.get(2)?,
                    kind: "deploy".into(),
                    added: false,
                    via: Via::Deploy,
                    handoff: None,
                    chip: false,
                    proven: false,
                    token: None,
                    last_seen: Some(now),
                    last_ip: None,
                    expires: None,
                })
            })
            .optional()?;
        return Ok(row.ok_or("unknown"));
    }
    Ok(Err("unknown"))
}

pub fn direct_device(c: &Connection, key: &str) -> Result<String> {
    Ok(c.query_row("SELECT device_id FROM device WHERE key_id=?1 AND kind='direct'", [key], |r| r.get(0))?)
}

/// One request by a device, for its last-seen time and `auth.used`.
#[derive(Clone)]
pub struct Seen {
    pub actor: Actor,
    /// When the session of a browser ends now.
    pub expires: Option<i64>,
    pub by_key: bool,
    pub at: i64,
    pub notable: bool,
    /// The version of the app, which changes when it updates itself.
    pub version: Option<String>,
}

impl Caller {
    /// Notes that the device was here. Written at most once a minute, so that reading costs no writes.
    /// `used` says whether somebody is at the page, which asks for news also when nobody is.
    pub fn seen(&self, app: &App, actor: &Actor, version: Option<&str>, used: bool, now: i64) {
        if matches!(self.via, Via::Handoff | Via::Deploy) {
            return;
        }
        let expires = match self.has(superadmin::SCOPE) {
            _ if self.kind != "browser" => None,
            false => Some(now + BROWSER_IDLE),
            true => used.then_some(now + superadmin::IDLE),
        };
        let longer = expires.is_some_and(|e| self.expires.is_none_or(|t| e - t > 60_000));
        let same_ip = self.last_ip == actor.ip;
        let notable = !same_ip || self.last_seen.is_none_or(|t| now - t > 3_600_000);
        if notable || longer || self.last_seen.is_none_or(|t| now - t > 60_000) {
            app.log(Later::Seen(Seen {
                actor: actor.clone(),
                expires,
                by_key: self.via == Via::Key,
                at: now,
                notable,
                version: version.filter(|_| self.via == Via::Device).map(String::from),
            }));
        }
    }
}

impl Seen {
    pub fn write(&self, tx: &mut Tx) -> Result<()> {
        let (Some(id), ip) = (&self.actor.device_id, &self.actor.ip) else { return Ok(()) };
        type Row = (Option<i64>, Option<String>);
        let (last, old_ip): Row =
            tx.c.query_row("SELECT last_seen_at, last_ip FROM device WHERE device_id=?1", [id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        tx.c.prepare_cached(
            "UPDATE device SET last_seen_at=max(ifnull(last_seen_at,0),?2), last_ip=?3, silent_at=NULL,
             expires_at=CASE WHEN ?4 IS NULL THEN expires_at ELSE max(expires_at,?4) END,
             app_version=ifnull(?5, app_version) WHERE device_id=?1",
        )?
        .execute(params![id, self.at, ip, self.expires, self.version])?;
        // Several requests at once see the same old state, so it is checked again here.
        if self.notable && (old_ip != *ip || last.is_none_or(|t| self.at - t > 3_600_000)) {
            let who = self.actor.device_name.as_deref().unwrap_or("A device");
            let msg = format!("{who} connected from {}", ip.as_deref().unwrap_or("an unknown address"));
            let credential = if self.by_key { "key" } else { "device" };
            Event::new("auth.used", msg).data(json!({"credential": credential})).insert(
                tx.c,
                self.at,
                &self.actor,
            )?;
        }
        Ok(())
    }
}

/// Who may use an operation, as written in docs/api.md §2, for example `viewer or audit.read`.
#[derive(Clone, Copy, Debug)]
pub struct Who(pub &'static str);

impl Who {
    pub fn public(self) -> bool {
        self.0.starts_with("public")
    }
    pub fn needs_device(self) -> bool {
        self.0.ends_with("with a device token")
    }
    fn parts(self) -> impl Iterator<Item = &'static str> {
        self.0.split(',').next().unwrap_or("").split(" or ").map(str::trim)
    }
    pub fn role(self) -> Option<&'static str> {
        self.parts().find(|p| ROLES.contains(p))
    }

    /// Checks scope and role. `folder` is the folder that the request names.
    pub fn check(self, c: &Connection, who: &Caller, folder: Option<&str>) -> Result<()> {
        if self.needs_device() && who.kind != "sync" && who.kind != "browser" {
            return Err(ApiError::of(Code::DeviceTokenRequired)
                .hint("Register a device with register_device and use its token."));
        }
        if let Some(f) = folder {
            let live: bool = c
                .prepare_cached(
                    "SELECT EXISTS (SELECT 1 FROM folder WHERE folder_id=?1 AND removed_at IS NULL)",
                )?
                .query_row([f], |r| r.get(0))?;
            if !live {
                return Err(ApiError::not_found("folder"));
            }
        }
        let mut role = None;
        for p in self.parts() {
            if p == "any" || p == "public" {
                return Ok(());
            }
            if p == superadmin::SCOPE {
                if superadmin::may(c, who)? {
                    return Ok(());
                }
                return Err(superadmin::refused("do this"));
            }
            if ROLES.contains(&p) {
                if let Some(f) = folder {
                    role = who.role(c, f)?;
                    if role.as_deref().is_some_and(|r| role_rank(r) >= role_rank(p)) {
                        return Ok(());
                    }
                    // An admin may do everything with every file. What it changes without a role is marked.
                    if who.admin() {
                        return Ok(());
                    }
                }
            } else if who.has(p) {
                return Ok(());
            }
        }
        // Without any role, not even the existence of the folder is given away.
        if let (Some(need), Some(_)) = (self.role(), folder) {
            return Err(match role {
                None if who.has("audit.read") => {
                    denied("role", need, format!("This key needs the role {need} on this folder."))
                }
                None => {
                    ApiError { denied: Some(("role", Some(need.into()))), ..ApiError::not_found("folder") }
                }
                Some(r) => {
                    denied("role", need, format!("This key is {r} on this folder and needs to be {need}."))
                }
            });
        }
        let need = self.parts().next().unwrap_or("admin");
        let tail = if who.kind == "sync" {
            " A sync device can only create folders; use the key itself."
        } else {
            ""
        };
        Err(denied("scope", need, format!("This key needs the {need} scope.{tail}")))
    }
}

pub fn denied(reason: &'static str, need: &str, message: String) -> ApiError {
    let hint = match reason {
        "scope" => "Ask an admin to change the key's scopes.",
        _ => "Ask an owner of the folder or an admin to change the key's role.",
    };
    ApiError {
        denied: Some((reason, Some(need.into()))),
        ..ApiError::new(Code::Forbidden, message).hint(hint)
    }
}

/// A refusal that says nothing about why, except to the log.
pub fn denied_as(reason: &'static str) -> ApiError {
    ApiError { denied: Some((reason, None)), ..ApiError::of(Code::Unauthorized) }
}

/// Failed sign-ins per address.
#[derive(Default)]
pub struct Limiter(Mutex<HashMap<IpAddr, Failures>>);

#[derive(Default)]
struct Failures {
    since: i64,
    count: u32,
    blocked_until: i64,
    /// Repeats that are not in the log yet, by reason.
    quiet: HashMap<&'static str, (i64, u32)>,
}

impl Limiter {
    /// Seconds to wait, if this address has failed too often.
    pub fn blocked(&self, ip: IpAddr, now: i64) -> Option<i64> {
        let m = lock(&self.0);
        m.get(&ip).filter(|f| f.blocked_until > now).map(|f| (f.blocked_until - now + 999) / 1000)
    }

    /// Counts a failure. Returns how many there were since the last log entry, when it is time for one.
    pub fn fail(&self, ip: IpAddr, reason: &'static str, now: i64) -> Option<u32> {
        let mut m = lock(&self.0);
        if m.len() > 10_000 {
            m.retain(|_, f| now - f.since < 120_000);
        }
        let f = m.entry(ip).or_default();
        if now - f.since >= 60_000 {
            (f.since, f.count) = (now, 0);
        }
        // A valid key that lacks a permission, or a valid token without its chip, is not someone guessing.
        if !matches!(reason, "scope" | "role" | "chip") {
            f.count += 1;
            if f.count >= 10 {
                f.blocked_until = now + 60_000;
            }
        }
        let q = f.quiet.entry(reason).or_insert((0, 0));
        q.1 += 1;
        if now - q.0 >= 60_000 {
            let n = q.1;
            *q = (now, 0);
            return Some(n);
        }
        None
    }
}

/// Writes `auth.denied`, at most once a minute per address and reason.
pub fn log_denied(app: &App, actor: &Actor, ip: IpAddr, reason: &'static str, need: Option<&str>, now: i64) {
    if let Some(count) = app.limiter.fail(ip, reason, now) {
        let what = match reason {
            "scope" | "role" => format!("{} was refused: {} needed", actor.label(), need.unwrap_or("more")),
            "chip" => format!(
                "Something at {ip} used the token of {} without its security chip, and was refused",
                actor.device_name.as_deref().unwrap_or("a computer")
            ),
            "setup_code" => format!("A wrong setup code was given from {ip}"),
            _ => format!("A sign-in from {ip} was refused: the credential is {reason}"),
        };
        let mut data = json!({"reason": reason, "count": count});
        if let Some(n) = need {
            data["needed"] = n.into();
        }
        app.log_event(actor, Event::new("auth.denied", what).result("denied").data(data));
    }
}

/// The hash of a key's current secret, if any; used by tests and the command line.
pub fn current_secret(c: &Connection, key: &str) -> Result<Option<Hash>> {
    Ok(c.query_row("SELECT secret_hash FROM key_secret WHERE key_id=?1 AND expires_at IS NULL", [key], |r| {
        hash_col(r, 0)
    })
    .optional()?
    .flatten())
}

/// Whether a device and its key may still be used.
pub fn alive(c: &Connection, device: &str, now: i64) -> Result<bool> {
    let mut q = c.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM device d JOIN key k USING (key_id) WHERE d.device_id=?1 AND d.revoked_at IS NULL
         AND k.revoked_at IS NULL AND (d.expires_at IS NULL OR d.expires_at>?2))",
    )?;
    Ok(q.query_row(params![device, now], |r| r.get(0))?)
}

/// The folders a key has a role on.
pub fn roles(c: &Connection, key: &str) -> Result<std::collections::BTreeMap<String, String>> {
    let mut q = c.prepare_cached(
        "SELECT folder_id, role FROM access JOIN folder USING (folder_id) WHERE key_id=?1 AND removed_at IS NULL",
    )?;
    Ok(q.query_map([key], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?)
}

/// The folders that a device can read now: those its key has a role on, and for an admin all the others too.
pub fn readable(c: &Connection, device: &str) -> Result<std::collections::BTreeMap<String, String>> {
    let (key, scopes): (String, Vec<String>) = c
        .prepare_cached(
            "SELECT key_id, k.scopes, d.kind, d.added_by FROM device d JOIN key k USING (key_id) WHERE device_id=?1",
        )?
        .query_row([device], |r| {
            let added = r.get::<_, Option<String>>(3)?.is_some();
            Ok((r.get(0)?, device_scopes(r.get_ref(1)?.as_str()?, r.get_ref(2)?.as_str()?, added)))
        })?;
    let mut all = roles(c, &key)?;
    if scopes.iter().any(|s| s == "admin") {
        let mut q = c.prepare_cached("SELECT folder_id FROM folder WHERE removed_at IS NULL")?;
        for f in q.query_map([], |r| r.get::<_, String>(0))? {
            all.entry(f?).or_insert_with(|| "viewer".into());
        }
    }
    Ok(all)
}
