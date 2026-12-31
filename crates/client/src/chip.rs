//! Proving which computer this is, with a key that its security chip keeps to itself (docs/keys.md §10).

use crate::{lock, net::Fail};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use trove_core::chip::{hex, message_for};

/// A place that makes one key and signs with it, but never gives it away. The errors are for the log.
pub trait Chip: Send + Sync {
    /// The public half of the key, as a point on P-256: 65 bytes.
    fn public(&self) -> Result<Vec<u8>, String>;
    /// Makes a new key in place of the one before.
    fn renew(&self) -> Result<Vec<u8>, String>;
    /// ECDSA with SHA-256: 64 bytes.
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, String>;
}

/// What to send as the credential.
#[derive(Clone, Debug)]
enum Pass {
    /// The token itself, because the server does not ask for more. Asked again after a while.
    Token(Instant),
    /// What the server gave for a proof, and when to get another.
    Session(String, Instant),
}

/// The passes of an engine, by token. All of its connections share them.
#[derive(Default)]
pub struct Proofs {
    chip: Option<Arc<dyn Chip>>,
    passes: Mutex<HashMap<String, Pass>>,
}

/// An older server gets an update some day, and an admin may turn the check on.
const LOOK_AGAIN: Duration = Duration::from_secs(600);

impl Proofs {
    pub fn new(chip: Option<Arc<dyn Chip>>) -> Arc<Proofs> {
        Arc::new(Proofs { chip, passes: Mutex::default() })
    }
    /// Whether this computer can take part at all. Its chip may still be missing or switched off.
    pub fn able(&self) -> bool {
        self.chip.is_some()
    }
    /// The credential to send for a token, if that is settled.
    pub fn get(&self, token: &str) -> Option<String> {
        match lock(&self.passes).get(token)? {
            Pass::Token(until) if *until > Instant::now() => Some(token.into()),
            Pass::Session(s, until) if *until > Instant::now() => Some(s.clone()),
            _ => None,
        }
    }
    /// The server refused this credential.
    pub fn drop_pass(&self, token: &str, sent: &str) {
        let mut all = lock(&self.passes);
        let same = match all.get(token) {
            Some(Pass::Token(_)) => sent == token,
            // Another thread may have a new one already.
            Some(Pass::Session(s, _)) => s == sent,
            None => false,
        };
        if same {
            all.remove(token);
        }
    }

    /// Settles what to send for a token. `ask` makes one request with the token itself.
    pub fn prove(
        &self,
        token: &str,
        ask: impl Fn(&str, &str, &Value) -> Result<Value, Fail>,
    ) -> Result<String, Fail> {
        let plain = || {
            lock(&self.passes).insert(token.into(), Pass::Token(Instant::now() + LOOK_AGAIN));
            Ok(token.to_string())
        };
        let Some(chip) = &self.chip else { return Ok(token.into()) };
        let asked = match ask("GET", "/api/v1/self/challenge", &Value::Null) {
            Err(f) if f.code() == "server_too_old" => return plain(),
            a => a?,
        };
        if asked["check"] != true {
            return plain();
        }
        let known = asked["known"] == true;
        let challenge = asked["challenge"].as_str().unwrap_or("");
        let message = message_for(token, challenge);
        let mut signed = chip.public().and_then(|p| Ok((p, chip.sign(&message)?)));
        // A key that cannot be used any more is replaced only while no server relies on it.
        if signed.is_err() && !known {
            signed = chip.renew().and_then(|p| Ok((p, chip.sign(&message)?)));
        }
        let (public, signature) = match signed {
            Ok(s) => s,
            Err(_) if !known => return plain(),
            Err(e) => {
                return Err(Fail::Refused {
                    status: 0,
                    code: "chip_wrong".into(),
                    message: format!(
                        "The security chip of this computer cannot prove which computer it is: {e}"
                    ),
                    wait: None,
                });
            }
        };
        let mut proof = json!({"challenge": challenge, "signature": hex(&signature)});
        if !known {
            proof["public_key"] = hex(&public).into();
        }
        let v = ask("POST", "/api/v1/self/proof", &proof)?;
        let (Some(session), Some(secs)) = (v["token"].as_str(), v["expires_in"].as_u64()) else {
            return Err(Fail::Offline("its answer cannot be read".into()));
        };
        // A little early, so that hardly any request comes too late.
        let until = Instant::now() + Duration::from_secs(secs * 9 / 10);
        lock(&self.passes).insert(token.into(), Pass::Session(session.into(), until));
        Ok(session.into())
    }
}

/// The chip of this computer, where Trove knows how to use it. It may turn out to be missing.
pub fn of_this_computer() -> Option<Arc<dyn Chip>> {
    #[cfg(windows)]
    return Some(Arc::new(tpm::Tpm::new(
        windows_sys::Win32::Security::Cryptography::MS_PLATFORM_CRYPTO_PROVIDER,
    )));
    #[cfg(not(windows))]
    None
}

#[cfg(windows)]
mod tpm {
    //! The TPM, through Windows' own key storage. Each Windows account has a key of its own, also the one of
    //! the service, and none of this asks anybody for anything.

    use super::Chip;
    use std::ptr::{null, null_mut};
    use windows_sys::{
        Win32::Security::Cryptography::*,
        core::{HRESULT, PCWSTR, w},
    };

    const NAME: PCWSTR = w!("Trove computer key");

    pub struct Tpm {
        provider: PCWSTR,
        name: PCWSTR,
    }
    // They point to constants.
    unsafe impl Send for Tpm {}
    unsafe impl Sync for Tpm {}

    /// Closes what it holds.
    struct Handle(usize);
    impl Drop for Handle {
        fn drop(&mut self) {
            if self.0 != 0 {
                unsafe { NCryptFreeObject(self.0) };
            }
        }
    }

    fn ok(what: &str, r: HRESULT) -> Result<(), String> {
        if r == 0 { Ok(()) } else { Err(format!("{what} failed with {r:#010x}")) }
    }

    impl Tpm {
        pub fn new(provider: PCWSTR) -> Tpm {
            Tpm { provider, name: NAME }
        }
        fn open(&self) -> Result<Handle, String> {
            let mut h = Handle(0);
            ok("opening the chip", unsafe { NCryptOpenStorageProvider(&mut h.0, self.provider, 0) })?;
            Ok(h)
        }
        fn key(&self) -> Result<Handle, String> {
            let (p, mut k) = (self.open()?, Handle(0));
            ok("opening the key", unsafe { NCryptOpenKey(p.0, &mut k.0, self.name, 0, NCRYPT_SILENT_FLAG) })?;
            Ok(k)
        }
        fn public_of(k: &Handle) -> Result<Vec<u8>, String> {
            let (mut b, mut n) = ([0u8; 256], 0);
            ok("reading the public key", unsafe {
                NCryptExportKey(
                    k.0,
                    0,
                    BCRYPT_ECCPUBLIC_BLOB,
                    null(),
                    b.as_mut_ptr(),
                    b.len() as u32,
                    &mut n,
                    NCRYPT_SILENT_FLAG,
                )
            })?;
            // The kind of key and the size of a number, 4 bytes each, and then both numbers.
            if n != 72
                || b[..4] != BCRYPT_ECDSA_PUBLIC_P256_MAGIC.to_le_bytes()
                || b[4..8] != 32u32.to_le_bytes()
            {
                return Err("the key is of another kind".into());
            }
            let mut out = vec![4];
            out.extend_from_slice(&b[8..72]);
            Ok(out)
        }
        #[cfg(test)]
        pub fn remove(&self) {
            let mut k = self.key().unwrap();
            // This closes it too.
            ok("removing the key", unsafe { NCryptDeleteKey(k.0, 0) }).unwrap();
            k.0 = 0;
        }
    }

    impl Chip for Tpm {
        fn public(&self) -> Result<Vec<u8>, String> {
            Tpm::public_of(&self.key()?)
        }
        fn renew(&self) -> Result<Vec<u8>, String> {
            let (p, mut k) = (self.open()?, Handle(0));
            ok("making a key", unsafe {
                let kind = BCRYPT_ECDSA_P256_ALGORITHM;
                NCryptCreatePersistedKey(p.0, &mut k.0, kind, self.name, 0, NCRYPT_OVERWRITE_KEY_FLAG)
            })?;
            ok("finishing the key", unsafe { NCryptFinalizeKey(k.0, NCRYPT_SILENT_FLAG) })?;
            Tpm::public_of(&k)
        }
        fn sign(&self, message: &[u8]) -> Result<Vec<u8>, String> {
            let k = self.key()?;
            let hash = ring::digest::digest(&ring::digest::SHA256, message);
            let hash: &[u8] = hash.as_ref();
            let (mut b, mut n) = ([0u8; 64], 0);
            ok("signing", unsafe {
                NCryptSignHash(
                    k.0,
                    null_mut(),
                    hash.as_ptr(),
                    hash.len() as u32,
                    b.as_mut_ptr(),
                    b.len() as u32,
                    &mut n,
                    NCRYPT_SILENT_FLAG,
                )
            })?;
            if n == 64 { Ok(b.to_vec()) } else { Err("the signature is of another kind".into()) }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use ring::signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey};

        /// With a key of its own, because the Trove on this computer may be using the other one.
        fn try_it(provider: PCWSTR) {
            let t = &Tpm { provider, name: w!("Trove test key") };
            let public = t.renew().unwrap();
            assert_eq!(t.public().unwrap(), public);
            let s = t.sign(b"hello").unwrap();
            let k = UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, &public);
            k.verify(b"hello", &s).unwrap();
            assert!(k.verify(b"hullo", &s).is_err());
            let new = t.renew().unwrap();
            assert_ne!(new, public);
            assert_eq!(t.public().unwrap(), new);
            t.remove();
            assert!(t.public().is_err() && t.sign(b"hello").is_err());
        }

        /// Windows' own stand-in for the chip is used in the same way, and is on every computer.
        #[test]
        fn keys_in_software() {
            try_it(MS_KEY_STORAGE_PROVIDER);
        }

        /// Only where there is one: `cargo test -- --ignored`.
        #[test]
        #[ignore = "needs a TPM"]
        fn keys_in_the_chip() {
            try_it(MS_PLATFORM_CRYPTO_PROVIDER);
        }
    }
}
