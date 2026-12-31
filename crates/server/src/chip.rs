//! Computers prove with their security chip that they are the ones that were connected (docs/keys.md §10).
//!
//! The chip makes a private key that cannot leave it. A computer that has shown its public key once has to sign
//! a random challenge every hour. Its token alone, on a copied disk for example, opens nothing.

use crate::{
    app::{App, lock},
    auth::{Caller, denied_as},
    config::ChipCheck,
    db::Tx,
    error::{ApiError, Code, Result},
    event::Event,
    keys,
    ops::Call,
};
use ring::signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Mutex};
use trove_core::{chip, hash::Hash, secret};

/// How long a proof counts. A stolen session is worth no more than this.
const SESSION: i64 = 3_600_000;
const CHALLENGE: i64 = 60_000;
/// Of one computer at the same time. More than its app ever asks for.
const CHALLENGES: usize = 50;

struct Asked {
    device: String,
    expires: i64,
}

/// In memory only. After a restart of the server, every computer proves itself again.
#[derive(Default)]
pub struct Desk {
    challenges: Mutex<HashMap<String, Asked>>,
    sessions: Mutex<HashMap<Hash, (String, i64)>>,
}

impl Desk {
    /// The device that a session belongs to.
    pub fn device(&self, session: &Hash, now: i64) -> Option<String> {
        lock(&self.sessions).get(session).filter(|s| s.1 > now).map(|s| s.0.clone())
    }
    /// Ends the sessions of a device.
    fn forget(&self, device: &str) {
        lock(&self.sessions).retain(|_, s| s.0 != device);
    }
    fn open(&self, device: &str, now: i64) -> String {
        let s = secret::new(secret::SESSION);
        let mut all = lock(&self.sessions);
        all.retain(|_, s| s.1 > now);
        all.insert(secret::stored(&s), (device.into(), now + SESSION));
        s
    }
}

/// Whether a computer may do this with what it has shown. Everything that is not a computer may.
pub fn admit(app: &App, who: &Caller, op: &str) -> Result<()> {
    let check = app.config().chip_check;
    if who.kind != "sync" || who.proven || check == ChipCheck::Off {
        return Ok(());
    }
    if matches!(op, "get_challenge" | "prove_device") {
        return Ok(());
    }
    if who.chip {
        return Err(denied_as("chip"));
    }
    // It may still take itself off the list.
    if check == ChipCheck::Required && op != "revoke_device" {
        return Err(ApiError::of(Code::ChipRequired)
            .hint("Trove on it may need an update, or the computer has no TPM 2.0, or it is switched off in its BIOS."));
    }
    Ok(())
}

pub fn get_challenge(call: &Call, _: &Connection) -> Result<Value> {
    let w = call.who();
    if call.app.config().chip_check == ChipCheck::Off {
        return Ok(json!({"check": false, "known": w.chip, "challenge": null}));
    }
    let challenge = secret::challenge();
    let mut all = lock(&call.app.chips.challenges);
    all.retain(|_, a| a.expires > call.now);
    if all.values().filter(|a| a.device == w.device_id).count() >= CHALLENGES {
        let oldest = all.iter().filter(|(_, a)| a.device == w.device_id).min_by_key(|(_, a)| a.expires);
        if let Some(k) = oldest.map(|(k, _)| k.clone()) {
            all.remove(&k);
        }
    }
    all.insert(challenge.clone(), Asked { device: w.device_id.clone(), expires: call.now + CHALLENGE });
    Ok(json!({"check": true, "known": w.chip, "challenge": challenge}))
}

pub fn prove_device(call: &Call, tx: &mut Tx) -> Result<Value> {
    let w = call.who();
    let wrong = |message: &str| ApiError::new(Code::ChipWrong, message);
    if w.kind != "sync" {
        return Err(ApiError::invalid("Only computers are tied to a chip"));
    }
    let challenge = call.need("challenge");
    // Good for one attempt, whatever comes of it.
    let asked = lock(&call.app.chips.challenges).remove(challenge);
    if asked.is_none_or(|a| a.device != w.device_id || a.expires <= call.now) {
        return Err(ApiError::invalid("This challenge has ended. Ask for a new one with get_challenge"));
    }
    // Read again, because this transaction is the only one running.
    let known = keys::chip_of(tx.c, &w.device_id)?;
    let public = match (&known, call.text("public_key")) {
        (Some(k), _) => k.clone(),
        (None, Some(k)) => chip::unhex(k).filter(|k| k.len() == 65 && k[0] == 4).ok_or_else(|| {
            ApiError::invalid("public_key must be a point on P-256: 65 bytes in hexadecimal")
        })?,
        (None, None) => {
            return Err(ApiError::invalid("public_key is missing: this computer has no chip here yet"));
        }
    };
    let signature = chip::unhex(call.need("signature"))
        .ok_or_else(|| ApiError::invalid("signature must be hexadecimal"))?;
    let token = w.token.as_ref().ok_or_else(|| ApiError::invalid("Use the token of the computer"))?;
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, &public)
        .verify(&chip::message(token, challenge), &signature)
        .map_err(|_| ApiError {
            denied: Some(("chip", None)),
            ..wrong("This is not the security chip that the computer was connected with.")
        })?;
    if known.is_none() {
        tx.c.execute("INSERT INTO device_chip VALUES (?1,?2,?3)", params![w.device_id, public, tx.now])?;
        let msg = format!("{} is tied to its security chip from now on", w.device_name);
        tx.event(Event::new("device.chip", msg).data(json!({"target_device_id": w.device_id, "on": true})))?;
    }
    Ok(json!({"token": call.app.chips.open(&w.device_id, tx.now), "expires_in": SESSION / 1000}))
}

/// Forgets the chip of a computer. The next one that comes with its token takes the place.
pub fn reset_chip(call: &Call, tx: &mut Tx) -> Result<Value> {
    let d = keys::device_for(call, tx.c, true)?;
    let id = call.need("device_id");
    if tx.c.execute("DELETE FROM device_chip WHERE device_id=?1", [id])? > 0 {
        let msg =
            format!("{} reset the security chip of {}", tx.who.label(), d["name"].as_str().unwrap_or(""));
        tx.event(Event::new("device.chip", msg).data(json!({"target_device_id": id, "on": false})))?;
        call.app.chips.forget(id);
    }
    keys::device_for(call, tx.c, true)
}
