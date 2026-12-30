//! New versions of Trove itself: finding them, checking them and remembering what the user wants
//! (docs/client.md §11).
//!
//! A release carries one small file about its installer, signed with a key that only the release workflow
//! has. Nothing runs that this file does not vouch for, wherever it was downloaded from.

use crate::{Result, VERSION, config, net::reason, trust::Judge, trust::Trust};
use bytes::Bytes;
use http_body_util::{BodyExt, Empty};
use hyper::{Request, body::Incoming};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

const RELEASES: &str = "https://github.com/Tangentabacus/Trove/releases";
/// The public half of the key that signs updates. Its other half is the secret UPDATE_KEY on GitHub.
const KEY: &str = "6b96fa18bfd0f4296ae02a1dddf6e8638782b3224c5dff5940d44c517d04b585";
/// What each release has to say about its installer.
const ABOUT: &str = "windows.update";
const PATIENCE: Duration = Duration::from_secs(60);

/// A newer version, as its release describes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Update {
    pub version: String,
    pub file: String,
    pub size: u64,
    pub sha256: String,
    /// The background program by itself, for the service that works for everybody on a computer. It cannot run
    /// the installer, which is for one user. Older releases do not have it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<Part>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Part {
    pub file: String,
    pub size: u64,
    pub sha256: String,
}

/// What the user wants, and what was tried. Only the window's program writes it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Install every update without asking.
    pub always: bool,
    /// Leave this version alone until then, in ms since 1970.
    pub later: Option<(String, i64)>,
    /// The version whose installer was started last.
    pub trying: Option<String>,
    /// Show the window again after the update, because it was open.
    pub reopen: bool,
}

impl Settings {
    fn path(home: &Path) -> PathBuf {
        home.join("update.json")
    }
    /// Damaged settings are as good as none: then Trove asks.
    pub fn load(home: &Path) -> Settings {
        let all = config::patiently(|| fs::read(Settings::path(home)));
        all.ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }
    pub fn save(&self, home: &Path) -> Result<()> {
        Ok(config::write_whole(&Settings::path(home), &serde_json::to_vec_pretty(self)?)?)
    }
}

fn parts(version: &str) -> Option<[u64; 3]> {
    let mut n = version.split('.').map(|p| p.parse().ok());
    let v = [n.next()??, n.next()??, n.next()??];
    n.next().is_none().then_some(v)
}

/// Whether `a` is a later version than `b`. What is not a version is never later.
pub fn newer(a: &str, b: &str) -> bool {
    matches!((parts(a), parts(b)), (Some(a), Some(b)) if a > b)
}

fn hex(s: &str) -> Option<Vec<u8>> {
    let two = |i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok();
    s.len().is_multiple_of(2).then(|| (0..s.len()).step_by(2).map(two).collect())?
}

fn sha256(f: &Path) -> std::io::Result<String> {
    let (mut f, mut c) = (fs::File::open(f)?, ring::digest::Context::new(&ring::digest::SHA256));
    let mut b = vec![0; 1 << 16];
    loop {
        match f.read(&mut b)? {
            0 => return Ok(c.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect()),
            n => c.update(&b[..n]),
        }
    }
}

/// Where updates come from.
pub struct Source {
    releases: String,
    key: Vec<u8>,
    rt: tokio::runtime::Runtime,
    http: Client<HttpsConnector<HttpConnector>, Empty<Bytes>>,
}

impl Source {
    /// Trove's own releases. `TROVE_UPDATES`, an address and a public key, names others for tests. That
    /// gives nobody anything: Trove is installed for one user, who could replace its programs anyway.
    pub fn new() -> Result<Source> {
        let other = std::env::var("TROVE_UPDATES").unwrap_or_default();
        let (releases, key) = other.split_once(' ').unwrap_or((RELEASES, KEY));
        Source::at(releases, key)
    }
    pub fn at(releases: &str, key: &str) -> Result<Source> {
        let mut tcp = HttpConnector::new();
        tcp.enforce_http(false);
        tcp.set_connect_timeout(Some(Duration::from_secs(10)));
        let tls = HttpsConnectorBuilder::new()
            .with_tls_config(Judge::new(Trust::Public).config())
            .https_or_http()
            .enable_all_versions()
            .wrap_connector(tcp);
        Ok(Source {
            releases: releases.into(),
            key: hex(key).ok_or("the key for updates is damaged")?,
            rt: tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?,
            http: Client::builder(TokioExecutor::new()).build(tls),
        })
    }

    /// Asks for one file and follows where it is kept. `None` if there is no such file.
    async fn get(&self, path: &str) -> Result<Option<Incoming>> {
        let mut url = format!("{}/{path}", self.releases);
        for _ in 0..5 {
            if self.releases.starts_with("https:") && !url.starts_with("https:") {
                return Err("the update is not offered over a safe connection".into());
            }
            let r = Request::get(&url).header("user-agent", "Trove").body(Empty::new())?;
            let r = tokio::time::timeout(PATIENCE, self.http.request(r)).await?.map_err(|e| reason(&e))?;
            match r.status().as_u16() {
                200 => return Ok(Some(r.into_body())),
                404 => return Ok(None),
                301 | 302 | 303 | 307 | 308 => {
                    let to = r.headers().get("location").and_then(|l| l.to_str().ok()).unwrap_or("");
                    // GitHub always gives whole addresses.
                    url = to.into();
                }
                n => return Err(format!("the update server answered with error {n}").into()),
            }
        }
        Err("the update is not where it should be".into())
    }

    /// Reads one file piece by piece, up to `most` bytes.
    fn read(&self, path: &str, most: u64, mut each: impl FnMut(&[u8]) -> Result<()>) -> Result<bool> {
        self.rt.block_on(async {
            let Some(mut body) = self.get(path).await? else { return Ok(false) };
            let mut n = 0;
            while let Some(f) = tokio::time::timeout(PATIENCE, body.frame()).await? {
                if let Ok(d) = f.map_err(|e| reason(&e))?.into_data() {
                    n += d.len() as u64;
                    if n > most {
                        return Err("the update is larger than it should be".into());
                    }
                    each(&d)?;
                }
            }
            Ok(true)
        })
    }

    /// The latest release, if it is newer than this program. While a release is still being built, and when
    /// it has no installer, there is none.
    pub fn look(&self) -> Result<Option<Update>> {
        let mut all = Vec::new();
        let there = self.read(&format!("latest/download/{ABOUT}"), 10_000, |b| {
            all.extend_from_slice(b);
            Ok(())
        })?;
        if !there {
            return Ok(None);
        }
        let u = self.check(&all)?;
        Ok(newer(&u.version, VERSION).then_some(u))
    }

    /// The file has two lines: the signature, and what it vouches for.
    fn check(&self, all: &[u8]) -> Result<Update> {
        let text = std::str::from_utf8(all)?;
        let (sig, about) = text.split_once('\n').ok_or("the update is not signed")?;
        let sig = hex(sig.trim_end()).ok_or("the update is not signed")?;
        let about = about.trim_end();
        ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, &self.key)
            .verify(about.as_bytes(), &sig)
            .map_err(|_| "the update is not from the makers of Trove")?;
        let u: Update = serde_json::from_str(about)?;
        let plain = |f: &str| {
            f.ends_with(".exe") && f.chars().all(|c| c.is_ascii_alphanumeric() || "-._".contains(c))
        };
        let part = u.engine.as_ref().is_none_or(|e| plain(&e.file));
        if parts(&u.version).is_none() || !plain(&u.file) || !part {
            return Err("the update has a strange name".into());
        }
        Ok(u)
    }

    /// Downloads the background program by itself, and returns where it is.
    pub fn fetch_engine(&self, u: &Update, home: &Path) -> Result<PathBuf> {
        let e = u.engine.clone().ok_or("this release has no program for the service")?;
        self.fetch(&Update { file: e.file, size: e.size, sha256: e.sha256, engine: None, ..u.clone() }, home)
    }

    /// Downloads the installer, unless it is here already, and returns where it is.
    pub fn fetch(&self, u: &Update, home: &Path) -> Result<PathBuf> {
        if let Ok(p) = ready(u, home) {
            return Ok(p);
        }
        let to = place(u, home);
        fs::create_dir_all(home.join("update"))?;
        let part = to.with_extension("part");
        let mut f = fs::File::create(&part)?;
        let there =
            self.read(&format!("download/v{}/{}", u.version, u.file), u.size, |b| Ok(f.write_all(b)?))?;
        if !there {
            return Err("the update has no installer".into());
        }
        f.sync_all()?;
        drop(f);
        if sha256(&part)? != u.sha256 {
            let _ = fs::remove_file(&part);
            return Err("the update arrived damaged".into());
        }
        config::patiently(|| fs::rename(&part, &to))?;
        // Only now, because an earlier one stays on offer until this one is here.
        for f in fs::read_dir(home.join("update"))?.flatten().filter(|f| f.path() != to) {
            let _ = fs::remove_file(f.path());
        }
        Ok(to)
    }
}

fn place(u: &Update, home: &Path) -> PathBuf {
    home.join("update").join(&u.file)
}

/// The downloaded installer, if it still is what the release vouches for. To be asked right before it runs.
pub fn ready(u: &Update, home: &Path) -> Result<PathBuf> {
    let p = place(u, home);
    if sha256(&p)? != u.sha256 {
        return Err("the update is damaged".into());
    }
    Ok(p)
}

/// Removes installers that are no longer needed.
pub fn tidy(home: &Path) {
    let _ = fs::remove_dir_all(home.join("update"));
}
