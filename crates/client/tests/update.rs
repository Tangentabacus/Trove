//! Updates from a release server that does not always behave.

use ring::signature::{Ed25519KeyPair, KeyPair};
use std::{
    collections::HashMap,
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    path::PathBuf,
    sync::{Arc, Mutex},
};
use trove_client::update::{Settings, Source, Update, newer, ready, tidy};

type Files = Arc<Mutex<HashMap<String, Vec<u8>>>>;

struct World {
    files: Files,
    key: Ed25519KeyPair,
    source: Source,
    home: PathBuf,
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

impl World {
    fn new(name: &str) -> World {
        let files = Files::default();
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = format!("http://{}", l.local_addr().unwrap());
        let (all, here) = (files.clone(), at.clone());
        std::thread::spawn(move || {
            for mut s in l.incoming().flatten() {
                let mut lines = BufReader::new(s.try_clone().unwrap()).lines().map_while(Result::ok);
                let path = lines.next().unwrap_or_default().split(' ').nth(1).unwrap_or("").to_string();
                lines.take_while(|l| !l.is_empty()).for_each(drop);
                // As on GitHub, the file is somewhere else.
                let all = all.lock().unwrap();
                let (head, body) = match path.strip_prefix("/stored") {
                    Some(p) => ("200 OK".into(), all[p].clone()),
                    None if all.contains_key(&path) => {
                        (format!("302 Found\r\nlocation: {here}/stored{path}"), vec![])
                    }
                    None => ("404 Not Found".into(), vec![]),
                };
                let head =
                    format!("HTTP/1.1 {head}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
                let _ = s.write_all(&[head.as_bytes(), &body].concat());
            }
        });
        let key = Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap();
        let source = Source::at(&at, &hex(key.public_key().as_ref())).unwrap();
        let home = std::env::temp_dir().join(format!("trove-update-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).unwrap();
        World { files, key, source, home }
    }
    fn put(&self, path: &str, body: &[u8]) {
        self.files.lock().unwrap().insert(path.into(), body.into());
    }
    fn release(&self, version: &str, installer: &[u8]) -> Update {
        let sha256 = hex(ring::digest::digest(&ring::digest::SHA256, installer).as_ref());
        let file = format!("Trove-Setup-{version}.exe");
        let u = Update { version: version.into(), file, size: installer.len() as u64, sha256, engine: None };
        let about = serde_json::to_string(&u).unwrap();
        let sig = hex(self.key.sign(about.as_bytes()).as_ref());
        self.put("/latest/download/windows.update", format!("{sig}\n{about}\n").as_bytes());
        self.put(&format!("/download/v{version}/{}", u.file), installer);
        u
    }
}
impl Drop for World {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
    }
}

#[test]
fn a_newer_version_is_found_and_fetched() {
    let w = World::new("found");
    assert_eq!(w.source.look().unwrap(), None, "no release, or one that is still being built");
    let u = w.release("99.0.0", &[5; 300_000]);
    assert_eq!(w.source.look().unwrap(), Some(u.clone()));
    let p = w.source.fetch(&u, &w.home).unwrap();
    assert_eq!(fs::read(&p).unwrap(), [5; 300_000]);
    // It is not downloaded twice.
    w.files.lock().unwrap().clear();
    assert_eq!(w.source.fetch(&u, &w.home).unwrap(), p);
    // It stays until a newer one has arrived whole.
    let v = w.release("99.0.1", b"newer");
    w.put("/download/v99.0.1/Trove-Setup-99.0.1.exe", b"other");
    assert!(w.source.fetch(&v, &w.home).is_err());
    assert_eq!(ready(&u, &w.home).unwrap(), p);
    w.release("99.0.1", b"newer");
    w.source.fetch(&v, &w.home).unwrap();
    assert!(ready(&v, &w.home).is_ok() && !p.exists());
    tidy(&w.home);
    assert!(ready(&v, &w.home).is_err());
}

#[test]
fn an_older_or_the_same_version_is_none() {
    let w = World::new("older");
    for v in ["0.0.1", trove_client::VERSION] {
        w.release(v, b"old");
        assert_eq!(w.source.look().unwrap(), None);
    }
    assert!(newer("0.10.0", "0.9.9") && newer("1.0.0", "0.99.99"));
    assert!(!newer("0.9.9", "0.10.0") && !newer("1.0", "0.1.0") && !newer("2.0.0-beta", "1.0.0"));
}

#[test]
fn what_is_not_signed_by_us_is_refused() {
    let w = World::new("signed");
    let u = w.release("99.0.0", b"good");
    let good = w.files.lock().unwrap()["/latest/download/windows.update"].clone();
    let good = String::from_utf8(good).unwrap();
    let (sig, about) = good.split_once('\n').unwrap();
    let other = Ed25519KeyPair::from_seed_unchecked(&[8; 32]).unwrap();
    for bad in [
        good.replace("99.0.0", "99.0.1"),
        good.replace(&u.sha256, &"0".repeat(64)),
        format!("{}\n{about}", hex(other.sign(about.trim_end().as_bytes()).as_ref())),
        format!("\n{about}"),
        about.to_string(),
        format!("{sig}é\n{about}"),
        String::new(),
        "x".repeat(20_000),
    ] {
        w.put("/latest/download/windows.update", bad.as_bytes());
        assert!(w.source.look().is_err(), "{bad:.80}");
    }
}

#[test]
fn a_changed_installer_never_becomes_ready() {
    let w = World::new("changed");
    let u = w.release("99.0.0", b"good");
    for bad in [&b"evil"[..], b"goo", b"good and more", b""] {
        w.put(&format!("/download/v99.0.0/{}", u.file), bad);
        assert!(w.source.fetch(&u, &w.home).is_err());
        assert!(ready(&u, &w.home).is_err());
    }
    // Neither does one that was changed after it arrived.
    w.release("99.0.0", b"good");
    let p = w.source.fetch(&u, &w.home).unwrap();
    fs::write(p, b"evil").unwrap();
    assert!(ready(&u, &w.home).is_err());
}

#[test]
fn settings_are_kept_and_damage_means_asking() {
    let w = World::new("settings");
    assert!(!Settings::load(&w.home).always);
    let s = Settings { always: true, later: Some(("1.2.3".into(), 5)), ..Settings::default() };
    s.save(&w.home).unwrap();
    assert_eq!(Settings::load(&w.home), s);
    fs::write(w.home.join("update.json"), b"{").unwrap();
    assert_eq!(Settings::load(&w.home), Settings::default());
}

/// Virus scanners open new files for a moment, in a way that keeps everybody else from replacing them.
#[cfg(windows)]
#[test]
fn settings_are_saved_although_a_scanner_has_them_open() {
    use std::os::windows::fs::OpenOptionsExt;
    let w = World::new("held");
    Settings { trying: Some("1.2.3".into()), ..Settings::default() }.save(&w.home).unwrap();
    let only_reading = 1;
    let held =
        fs::OpenOptions::new().read(true).share_mode(only_reading).open(w.home.join("update.json")).unwrap();
    let free = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(500));
        drop(held);
    });
    Settings { always: true, ..Settings::default() }.save(&w.home).unwrap();
    free.join().unwrap();
    assert_eq!(Settings::load(&w.home), Settings { always: true, ..Settings::default() });
}

/// Whether GitHub, and wherever it keeps the files, can be reached in the way that updates need.
#[test]
#[ignore = "needs the internet"]
fn a_real_release_can_be_fetched() {
    let w = World::new("real");
    // An old release of GitHub's own program, because it stays as it is.
    let github = Source::at("https://github.com/cli/cli/releases", "").unwrap();
    let u = Update {
        version: "2.0.0".into(),
        file: "gh_2.0.0_checksums.txt".into(),
        size: 1_376,
        sha256: "bf5afb62abb8ff0158bf1bc1c96e0f91e6b6fed5ae0d961b9a6967d391561471".into(),
        engine: None,
    };
    github.fetch(&u, &w.home).unwrap();
}
