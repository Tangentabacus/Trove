//! Certificates and encryption (docs/keys.md §7).

use crate::{
    config::DAY,
    db::{Db, meta, set_meta},
    error::{ApiError, Code, Result},
    event::Actor,
};
use rcgen::{CertificateParams, DnType, KeyPair, SanType};
use rustls::{
    ServerConfig, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{CryptoProvider, ring as provider},
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime, pem::PemObject},
};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
};
use trove_core::time;

const DAYS: i64 = 397;
const RENEW_BEFORE: i64 = 60;

pub struct Tls {
    dir: PathBuf,
    aes: bool,
    current: RwLock<(Arc<ServerConfig>, String)>,
    renewing: Mutex<()>,
}

fn bad(what: impl std::fmt::Display) -> ApiError {
    ApiError::new(Code::Internal, format!("The certificate in tls/ cannot be used: {what}"))
}

fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension("tmp");
    let _ = fs::remove_file(&tmp);
    let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    fs::rename(tmp, path)
}

impl Tls {
    /// Loads the certificate, and makes one first if there is none.
    pub fn open(data: &Path, db: &Db, aes: bool, names: &[String]) -> Result<Tls> {
        let dir = data.join("tls");
        fs::create_dir_all(&dir)?;
        if !dir.join("key.pem").exists() {
            let key = KeyPair::generate().map_err(bad)?;
            write_private(&dir.join("key.pem"), &key.serialize_pem())?;
            let _ = fs::remove_file(dir.join("cert.pem"));
        }
        if !dir.join("cert.pem").exists() {
            issue(&dir, db, names)?;
        }
        let current = RwLock::new(load(&dir, aes)?);
        let t = Tls { dir, aes, current, renewing: Mutex::new(()) };
        t.renew(db, names)?;
        Ok(t)
    }

    pub fn config(&self) -> Arc<ServerConfig> {
        self.current.read().unwrap_or_else(|e| e.into_inner()).0.clone()
    }
    /// The SHA-256 of the public key, as in a pairing link.
    pub fn pin(&self) -> String {
        self.current.read().unwrap_or_else(|e| e.into_inner()).1.clone()
    }

    /// Replaces the server's own certificate when it nears its end or lacks a name. The key stays the same.
    /// A certificate that the owner put there is left alone.
    pub fn renew(&self, db: &Db, names: &[String]) -> Result<bool> {
        let _one = crate::app::lock(&self.renewing);
        let Some(made) = db.read(|c| meta(c, "own_certificate"))? else { return Ok(false) };
        let made: Value = serde_json::from_str(&made)?;
        if made["print"] != fingerprint(&fs::read(self.dir.join("cert.pem"))?) {
            return Ok(false);
        }
        let left = made["at"].as_i64().unwrap_or(0) + (DAYS - RENEW_BEFORE) * DAY - time::now_ms();
        if left > 0 && made["names"] == json!(all_names(names)) {
            return Ok(false);
        }
        issue(&self.dir, db, names)?;
        *self.current.write().unwrap_or_else(|e| e.into_inner()) = load(&self.dir, self.aes)?;
        Ok(true)
    }
}

fn fingerprint(pem: &[u8]) -> String {
    blake3::hash(pem).to_hex().to_string()
}

fn all_names(names: &[String]) -> Vec<String> {
    let mut all =
        vec!["localhost".to_string(), "127.0.0.1".into(), crate::machine::hostname().to_lowercase()];
    all.extend(names.iter().map(|n| n.to_lowercase()));
    all.retain(|n| crate::config::valid_host(n));
    all.sort();
    all.dedup();
    all
}

fn issue(dir: &Path, db: &Db, names: &[String]) -> Result<()> {
    let key = KeyPair::from_pem(&fs::read_to_string(dir.join("key.pem"))?).map_err(bad)?;
    let names = all_names(names);
    let mut p = CertificateParams::default();
    p.distinguished_name.push(DnType::CommonName, "Trove");
    for n in &names {
        p.subject_alt_names.push(match n.parse::<IpAddr>() {
            Ok(ip) => SanType::IpAddress(ip),
            Err(_) => SanType::DnsName(n.as_str().try_into().map_err(bad)?),
        });
    }
    let now = time::now_ms();
    let day = |ms: i64| {
        let t = time::format(ms);
        let n = |a: usize, b: usize| t[a..b].parse::<u32>().unwrap_or(1);
        rcgen::date_time_ymd(n(0, 4) as i32, n(5, 7) as u8, n(8, 10) as u8)
    };
    (p.not_before, p.not_after) = (day(now - DAY), day(now - DAY + DAYS * DAY));
    let pem = p.self_signed(&key).map_err(bad)?.pem();
    write_private(&dir.join("cert.pem"), &pem)?;
    let made = json!({"print": fingerprint(pem.as_bytes()), "names": names, "at": now});
    db.write(Actor::none(), |tx| set_meta(tx.c, "own_certificate", &made.to_string()))?;
    Ok(())
}

/// `ring` builds and runs on every machine Trove supports, including 32-bit ones. It has no post-quantum
/// key exchange, which is why rustls advises against it where there is a choice.
#[allow(deprecated)]
fn algorithms() -> CryptoProvider {
    provider::default_provider()
}

fn load(dir: &Path, aes: bool) -> Result<(Arc<ServerConfig>, String)> {
    let certs: Vec<CertificateDer> =
        CertificateDer::pem_file_iter(dir.join("cert.pem")).and_then(Iterator::collect).map_err(bad)?;
    let key = PrivateKeyDer::from_pem_file(dir.join("key.pem")).map_err(bad)?;
    let pin = certs.first().and_then(|c| pin_of(c)).ok_or_else(|| bad("cert.pem holds no certificate"))?;
    let mut p = algorithms();
    // Without hardware for it, AES is several times slower than ChaCha20. The server's order decides.
    if !aes {
        p.cipher_suites.sort_by_key(|s| !format!("{:?}", s.suite()).contains("CHACHA20"));
    }
    let mut c = ServerConfig::builder_with_provider(Arc::new(p))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(bad)?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(bad)?;
    c.ignore_client_order = !aes;
    c.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    c.ticketer = provider::Ticketer::new().map_err(bad)?;
    Ok((Arc::new(c), pin))
}

/// SHA-256 of a certificate's public key structure, in base64url without padding.
pub fn pin_of(cert: &[u8]) -> Option<String> {
    let digest = ring::digest::digest(&ring::digest::SHA256, public_key(cert)?);
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for c in digest.as_ref().chunks(3) {
        let n = c.iter().fold(0u32, |n, b| n << 8 | u32::from(*b)) << (8 * (3 - c.len()));
        for i in 0..=c.len() {
            out.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    Some(out)
}

/// One DER value: tag, whole encoding, contents and what follows.
#[allow(clippy::type_complexity)]
fn der(b: &[u8]) -> Option<(u8, &[u8], &[u8], &[u8])> {
    let (tag, first) = (*b.first()?, *b.get(1)? as usize);
    let (len, head) = if first < 0x80 {
        (first, 2)
    } else {
        let n = first & 0x7f;
        if n == 0 || n > 4 {
            return None;
        }
        (b.get(2..2 + n)?.iter().fold(0, |l, b| l << 8 | *b as usize), 2 + n)
    };
    let end = head.checked_add(len)?;
    Some((tag, b.get(..end)?, b.get(head..end)?, b.get(end..)?))
}

/// The SubjectPublicKeyInfo of a certificate.
fn public_key(cert: &[u8]) -> Option<&[u8]> {
    let (_, _, cert, _) = der(cert)?;
    let (_, _, mut rest, _) = der(cert)?;
    if der(rest)?.0 == 0xa0 {
        rest = der(rest)?.3; // version
    }
    // serial, signature algorithm, issuer, validity, subject
    for _ in 0..5 {
        rest = der(rest)?.3;
    }
    der(rest).map(|d| d.1)
}

/// Trusts exactly the server whose public key has this pin.
#[derive(Debug)]
pub struct Pinned(pub String, Arc<CryptoProvider>);

impl Pinned {
    pub fn client(pin: String) -> Result<rustls::ClientConfig> {
        let p = Arc::new(algorithms());
        Ok(rustls::ClientConfig::builder_with_provider(p.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(bad)?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Pinned(pin, p)))
            .with_no_client_auth())
    }
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        if pin_of(cert).as_deref() == Some(&self.0) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("the server has another key than expected".into()))
        }
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.3 is required".into()))
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.1.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.1.signature_verification_algorithms.supported_schemes()
    }
}
