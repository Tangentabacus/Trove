//! Codes from an authenticator app, as a second step beside the key (docs/keys.md §11).
//!
//! The super admin always needs one to sign in. Everybody else can turn them on. Then they are asked in a browser
//! that is new, and before the few operations in `ASKS`. Computers that sync are never asked.

use crate::{
    app::lock,
    auth::{self, Caller, Via},
    db::Tx,
    error::{ApiError, Code, Result},
    event::Event,
    keys::{self, at},
    ops::Call,
    superadmin,
};
use ring::hmac;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Mutex};
use trove_core::{hash::Hash, secret};

/// Whoever has an open page of somebody else could do lasting harm with these, or let themselves in for good.
const ASKS: &[&str] = &[
    "create_key",
    "update_key",
    "roll_key",
    "revoke_key",
    "create_deploy_link",
    "approve_key_request",
    "remove_code",
    "create_super_admin",
    "create_handoff",
    "revoke_device",
    "reset_chip",
    "remove_folder",
    "purge_entry",
    "update_config",
    "update_away",
    "update_alerts",
    "set_backup",
    "remove_backup",
    "restore_backup",
];
/// How long one code covers what follows.
const COVERS: i64 = 600_000;
const ONCE: i64 = 120_000;
/// How long a browser is known after it was last used to sign in.
const KNOWN: i64 = 90 * crate::config::DAY;
const PENDING: i64 = 3_600_000;
const RECOVERY_CODES: usize = 8;
/// Wrong codes before the key has to wait, and how long at first. It doubles each time, up to a day.
const TRIES: u32 = 5;
const WAIT: i64 = 900_000;

/// In memory only.
#[derive(Default)]
pub struct Desk {
    /// Secrets of authenticator apps that have not shown a code yet, by key, and until when they count.
    fresh: Mutex<HashMap<String, ([u8; 20], i64)>>,
    /// Wrong codes given with a key, by the hash of its secret, and until when it has to wait.
    wrong: Mutex<HashMap<Hash, (u32, i64)>>,
    /// Open pages that have just shown a code, and until when that counts.
    shown: Mutex<HashMap<String, i64>>,
    /// The same, for a single thing that only the super admin may do.
    once: Mutex<HashMap<String, i64>>,
}

impl Desk {
    pub fn cover(&self, device: &str, now: i64) {
        let mut all = lock(&self.shown);
        all.retain(|_, t| *t > now);
        all.insert(device.into(), now + COVERS);
    }
    /// Uses up the code for one thing. Two at the same moment cannot both have it.
    fn take(&self, device: &str, now: i64) -> bool {
        lock(&self.once).remove(device).is_some_and(|t| t > now)
    }
    /// After it failed, so that a typing mistake does not cost another code.
    pub fn give_back(&self, device: &str, now: i64) {
        let mut all = lock(&self.once);
        all.retain(|_, t| *t > now);
        all.insert(device.into(), now + ONCE);
    }
}

pub fn on(c: &Connection, key: &str) -> Result<bool> {
    let mut q = c.prepare_cached("SELECT EXISTS (SELECT 1 FROM second_factor WHERE key_id=?1)")?;
    Ok(q.query_row([key], |r| r.get(0))?)
}

/// Turns codes off for a key, and forgets the browsers that were confirmed with one.
pub fn forget(c: &Connection, key: &str) -> Result<()> {
    c.execute("DELETE FROM second_factor WHERE key_id=?1", [key])?;
    c.execute("DELETE FROM known_browser WHERE key_id=?1", [key])?;
    Ok(())
}

/// Checks whether this request needs a code first. Returns whether it used one up.
pub fn ask(call: &Call, c: &Connection, w: &Caller, only: bool) -> Result<bool> {
    if only && w.via == Via::Device && w.has(superadmin::SCOPE) {
        return match call.app.codes.take(&w.device_id, call.now) {
            true => Ok(true),
            false => Err(ApiError::of(Code::CodeRequired)),
        };
    }
    covered(call, c, w).map(|()| false)
}

fn covered(call: &Call, c: &Connection, w: &Caller) -> Result<()> {
    let op = call.op.name;
    let top = w.scopes.iter().any(|s| s == superadmin::SCOPE);
    if w.via == Via::Key {
        // The key by itself, in a script or in the wrong hands. It must not be a way around the code.
        if matches!(op, "register_device" | "begin_code") || !(top || on(c, &w.key_id)?) {
            return Ok(());
        }
        return Err(ApiError::new(
            Code::CodeRequired,
            "This key works only together with a code from its owner's phone.",
        )
        .hint("Sign in with it on the web page. For a program, make a key of its own."));
    }
    let own = call.text("device_id") == Some(&w.device_id);
    let asks = ASKS.contains(&op)
        // Signing out, or a new color for somebody, is no reason to look for the phone.
        && !(op == "revoke_device" && own)
        && !(op == "update_key" && !call.has("scopes"));
    if !asks || !on(c, &w.key_id)? {
        return Ok(());
    }
    if w.kind == "sync" {
        // Opening the log in the browser gives no more than the computer has.
        if op != "create_handoff" || call.need("kind") == "browser" {
            return Ok(());
        }
        return Err(ApiError::new(
            Code::CodeRequired,
            "Connecting another computer needs a code from your phone.",
        )
        .hint("Open Trove in the browser and choose Connect a computer."));
    }
    if lock(&call.app.codes.shown).get(&w.device_id).is_some_and(|t| *t > call.now) {
        return Ok(());
    }
    Err(ApiError::of(Code::CodeRequired))
}

/// The number that an authenticator app shows in a step of 30 seconds (RFC 6238).
pub fn code_at(secret: &[u8], step: i64) -> u32 {
    let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, secret);
    let tag = hmac::sign(&key, &step.to_be_bytes());
    let t = tag.as_ref();
    let i = (t[19] & 15) as usize;
    (u32::from_be_bytes([t[i], t[i + 1], t[i + 2], t[i + 3]]) & 0x7fff_ffff) % 1_000_000
}

/// The step that a code is from, allowing for clocks that are half a minute off.
fn step_of(secret: &[u8], given: &str, now: i64) -> Option<i64> {
    let digits: String = given.chars().filter(|c| !c.is_whitespace()).collect();
    if digits.len() != 6 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (n, step): (u32, i64) = (digits.parse().ok()?, now / 30_000);
    (step - 1..=step + 1).rev().find(|s| code_at(secret, *s) == n)
}

fn base32(bytes: &[u8]) -> String {
    const ABC: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let bit = |i: usize| bytes.get(i / 8).map_or(0, |b| b >> (7 - i % 8) & 1);
    (0..bytes.len() * 8)
        .step_by(5)
        .map(|i| ABC[(i..i + 5).fold(0, |a, j| a << 1 | bit(j)) as usize] as char)
        .collect()
}

/// Something for the authenticator app to scan. It counts once a code from it has come back.
pub fn begin_code(call: &Call, c: &Connection) -> Result<Value> {
    let w = call.who();
    if on(c, &w.key_id)? {
        return Err(ApiError::invalid(
            "Codes are set up already. Turn them off first, for a new phone for example.",
        ));
    }
    if w.kind == "sync" {
        return Err(ApiError::invalid("Codes are set up on the web page"));
    }
    // Or whoever has a stolen computer could lock its owner out with a phone of their own.
    if w.added {
        return Err(ApiError::invalid(
            "This page was opened from a computer. Sign out and in again with your key to set up codes.",
        ));
    }
    let mut s = [0; 20];
    getrandom::fill(&mut s).expect("the operating system has a random source");
    let mut fresh = lock(&call.app.codes.fresh);
    fresh.retain(|_, f| f.1 > call.now);
    fresh.insert(w.key_id.clone(), (s, call.now + PENDING));
    let text = base32(&s);
    let percent = |s: &str| s.bytes().map(|b| format!("%{b:02X}")).collect::<String>();
    let name = percent(&format!("{} ({})", call.app.config().server_name, w.key_label));
    let uri = format!("otpauth://totp/Trove:{name}?secret={text}&issuer=Trove");
    let qr = qrcodegen::QrCode::encode_text(&uri, qrcodegen::QrCodeEcc::Medium)
        .map_err(|e| ApiError::new(Code::Internal, e.to_string()))?;
    let rows: Vec<String> = (0..qr.size())
        .map(|y| (0..qr.size()).map(|x| if qr.get_module(x, y) { '1' } else { '0' }).collect())
        .collect();
    Ok(json!({"secret": text, "uri": uri, "qr": rows}))
}

fn clean(code: &str) -> String {
    let c = code.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_lowercase());
    c.map(|c| match c {
        'i' | 'l' => '1',
        'o' => '0',
        c => c,
    })
    .collect()
}

/// Checks the code that was sent along. Returns new recovery codes if it was the first one of a new phone.
fn check(call: &Call, tx: &mut Tx) -> Result<Option<Vec<String>>> {
    let (w, desk) = (call.who(), &call.app.codes);
    let key = auth::current_secret(tx.c, &w.key_id)?.ok_or_else(|| ApiError::of(Code::Unauthorized))?;
    let row: Option<(Vec<u8>, i64, String)> =
        tx.c.query_row(
            "SELECT secret, last_step, recovery FROM second_factor WHERE key_id=?1",
            [&w.key_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some(given) = call.text("code").filter(|c| !c.trim().is_empty()) else {
        return Err(match row {
            Some(_) => ApiError::of(Code::CodeRequired),
            None => ApiError::of(Code::CodeSetupRequired).hint("Sign in on the web page, which shows how."),
        });
    };
    {
        // Counted before it is checked. Somebody who has the key must not be able to try all numbers.
        let mut all = lock(&desk.wrong);
        let (n, until) = all.entry(key).or_insert((0, 0));
        if *until > call.now {
            return Err(ApiError::new(
                Code::RateLimited,
                format!(
                    "Too many wrong codes. Try again in {} minutes.",
                    (*until - call.now + 59_999) / 60_000
                ),
            ));
        }
        *n += 1;
        if n.is_multiple_of(TRIES) {
            *until = call.now + (WAIT << (*n / TRIES - 1).min(10)).min(crate::config::DAY);
        }
    }
    let wrong = || ApiError { denied: Some(("code", None)), ..ApiError::of(Code::CodeWrong) };
    let mut fresh = None;
    match row {
        None => {
            let new = lock(&desk.fresh).get(&w.key_id).filter(|f| f.1 > call.now).map(|f| f.0);
            let new = new.ok_or_else(|| ApiError::of(Code::CodeSetupRequired))?;
            let step = step_of(&new, given, call.now).ok_or_else(wrong)?;
            let codes: Vec<String> = (0..RECOVERY_CODES)
                .map(|_| format!("{}{}", secret::short_code(), &secret::short_code()[..2]))
                .collect();
            tx.c.execute(
                "INSERT INTO second_factor VALUES (?1,?2,?3,?4,?5)",
                params![w.key_id, new, step, hashes(&codes), tx.now],
            )?;
            fresh = Some(codes.iter().map(|c| format!("{}-{}", &c[..5], &c[5..])).collect());
        }
        Some((s, last, recovery)) => {
            if let Some(step) = step_of(&s, given, call.now) {
                // Each works once, so one that was seen over a shoulder is worth nothing.
                if step <= last {
                    return Err(ApiError::new(
                        Code::CodeWrong,
                        "That code was used already. Wait for the next one.",
                    ));
                }
                tx.c.execute(
                    "UPDATE second_factor SET last_step=?2 WHERE key_id=?1",
                    params![w.key_id, step],
                )?;
            } else {
                let mut left: Vec<String> = serde_json::from_str(&recovery)?;
                let h = secret::stored(&clean(given)).to_string();
                let i = left.iter().position(|r| *r == h).ok_or_else(wrong)?;
                left.remove(i);
                tx.c.execute(
                    "UPDATE second_factor SET recovery=?2 WHERE key_id=?1",
                    params![w.key_id, serde_json::to_string(&left)?],
                )?;
            }
        }
    }
    lock(&desk.wrong).remove(&key);
    lock(&desk.fresh).remove(&w.key_id);
    if fresh.is_some() {
        let msg = format!("{} set up codes from a phone", tx.who.label());
        tx.event(Event::new("key.code", msg).data(json!({"target_key_id": w.key_id, "on": true})))?;
    }
    Ok(fresh)
}

/// Before a device is added with the key itself. Returns what its page has to keep, and shows once.
pub fn at_sign_in(call: &Call, tx: &mut Tx) -> Result<Value> {
    let w = call.who();
    let top = w.has(superadmin::SCOPE);
    if w.via != Via::Key || !(top || on(tx.c, &w.key_id)?) {
        return Ok(json!({}));
    }
    if top && call.need("kind") != "browser" {
        superadmin::no_files(tx.c, &w.key_id)?;
    }
    if !top && let Some(t) = call.text("known_browser").and_then(|t| secret::parse(t).ok()) {
        let n = tx.c.execute(
            "UPDATE known_browser SET expires_at=?3 WHERE token_hash=?1 AND key_id=?2 AND expires_at>?4",
            params![secret::stored(&t).as_bytes(), w.key_id, tx.now + KNOWN, tx.now],
        )?;
        if n > 0 && call.need("kind") == "browser" {
            return Ok(json!({}));
        }
    }
    let recovery = check(call, tx)?;
    if top {
        let from = tx.who.ip.clone().unwrap_or_default();
        let msg = format!("The super admin signed in from {from}");
        tx.event(Event::new("auth.super", msg).data(json!({"how": "page"})))?;
        return Ok(json!({"recovery_codes": recovery}));
    }
    Ok(json!({"known_browser": known(tx, &w.key_id)?}))
}

/// Remembers a browser, so that it is not asked again when it signs in.
fn known(tx: &Tx, key: &str) -> Result<String> {
    let t = secret::new(secret::BROWSER);
    tx.c.execute("DELETE FROM known_browser WHERE expires_at<=?1", [tx.now])?;
    tx.c.execute(
        "INSERT INTO known_browser VALUES (?1,?2,?3)",
        params![secret::stored(&t).as_bytes(), key, tx.now + KNOWN],
    )?;
    Ok(t)
}

/// Shows a code in a page that is signed in: to turn codes on, or before something in `ASKS`.
pub fn confirm_code(call: &Call, tx: &mut Tx) -> Result<Value> {
    let w = call.who();
    if w.kind != "browser" {
        return Err(ApiError::invalid("Codes are given on the web page"));
    }
    let recovery = check(call, tx)?;
    call.app.codes.cover(&w.device_id, call.now);
    call.app.codes.give_back(&w.device_id, call.now);
    let known = match recovery {
        Some(_) if !w.has(superadmin::SCOPE) => Some(known(tx, &w.key_id)?),
        _ => None,
    };
    Ok(json!({"recovery_codes": recovery, "known_browser": known}))
}

/// Turns codes off for oneself, or for somebody who lost their phone. The super admin sets them up again when it
/// signs in the next time.
pub fn remove_code(call: &Call, tx: &mut Tx) -> Result<Value> {
    let (w, key) = (call.who(), call.need("key_id"));
    if w.key_id != key && !w.admin() {
        return Err(ApiError::not_found("key"));
    }
    let before = keys::key_json_by_id(tx.c, key)?;
    if on(tx.c, key)? {
        forget(tx.c, key)?;
        let label = before["label"].as_str().unwrap_or_default();
        let msg = format!("{} turned off codes for {label}", tx.who.label());
        tx.event(Event::new("key.code", msg).data(json!({"target_key_id": key, "on": false})))?;
        if superadmin::find(tx.c)?.as_deref() == Some(key) {
            keys::revoke_devices(tx, "WHERE key_id=?1 AND kind='browser'", [key], "code_removed")?;
        }
    }
    keys::key_json_by_id(tx.c, key)
}

fn hashes(codes: &[String]) -> String {
    json!(codes.iter().map(|c| secret::stored(&clean(c)).to_string()).collect::<Vec<_>>()).to_string()
}

/// Since when a key has codes, and how many recovery codes are left.
pub fn state(c: &Connection, key: &str) -> Result<(Value, usize)> {
    let mut q = c.prepare_cached("SELECT created_at, recovery FROM second_factor WHERE key_id=?1")?;
    let row: Option<(i64, String)> = q.query_row([key], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    Ok(match row {
        None => (Value::Null, 0),
        Some((t, r)) => (at(Some(t)), serde_json::from_str::<Vec<String>>(&r)?.len()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_of_the_rfc() {
        // RFC 6238, appendix B, with the last six of its eight digits.
        let s = b"12345678901234567890";
        for (t, code) in
            [(59, 287_082), (1_111_111_109, 81_804), (1_234_567_890, 5_924), (20_000_000_000, 353_130)]
        {
            assert_eq!(code_at(s, t / 30), code);
        }
        assert_eq!(step_of(s, "287 082", 89_000), Some(1));
        assert_eq!(step_of(s, "287082", 120_000), None);
        assert_eq!(base32(s), "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ");
    }
}
