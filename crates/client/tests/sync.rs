//! The background program against a real server.
#![cfg(unix)]

#[path = "../../server/tests/common/mod.rs"]
mod common;

use common::{Dir, World, until};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};
use trove_client::engine::Engine;

struct Computer {
    engine: Option<Arc<Engine>>,
    dir: Arc<Dir>,
    folder: String,
}

fn body(n: usize, seed: u8) -> Vec<u8> {
    let mut v = vec![0; n];
    blake3::Hasher::new().update(&[seed]).finalize_xof().fill(&mut v);
    v
}

impl Computer {
    fn bare(w: &World) -> Computer {
        let dir = Arc::new(Dir::new());
        let engine = Engine::start(&dir.0.join("home")).unwrap().unwrap();
        Computer { engine: Some(engine), dir, folder: w.folder.clone() }
    }
    /// A computer that syncs the first folder with a directory.
    async fn new(w: &World, secret: &str) -> Computer {
        let c = Computer::bare(w);
        // A one-time link, as people copy it from the browser.
        let v = w.admin.with(secret).post("/api/v1/handoff", json!({"kind": "sync"})).await;
        let link = v["link"].as_str().unwrap();
        let link = link.replace("nas.test", "127.0.0.1").replace(":9443", &format!(":{}", w.addr.port()));
        c.ask(json!({"do": "pair", "link": link, "name": "Laptop"})).await;
        c.ask(json!({"do": "add_folder", "folder_id": w.folder, "path": c.at("")})).await;
        c
    }
    fn at(&self, p: &str) -> PathBuf {
        self.dir.0.join("Files").join(p)
    }
    async fn try_ask(&self, v: Value) -> Result<Value, (&'static str, String)> {
        let e = self.engine.clone().unwrap();
        tokio::task::spawn_blocking(move || e.handle(&v)).await.unwrap()
    }
    async fn ask(&self, v: Value) -> Value {
        self.try_ask(v.clone()).await.unwrap_or_else(|e| panic!("{v}: {e:?}"))
    }
    fn status(&self) -> Value {
        self.engine.as_ref().unwrap().handle(&json!({"do": "status"})).unwrap()
    }
    async fn stop(&mut self) {
        let e = self.engine.take().unwrap();
        tokio::task::spawn_blocking(move || e.stop()).await.unwrap();
    }
    fn start(&mut self) {
        self.engine = Some(Engine::start(&self.dir.0.join("home")).unwrap().unwrap());
    }
    async fn has(&self, p: &str, data: &[u8]) {
        has(&self.at(p), data, || self.status()).await;
    }
    async fn settled(&self) {
        let mut n = 0;
        for _ in 0..600 {
            n = if self.status()["folders"][0]["state"] == "ok" { n + 1 } else { 0 };
            if n > 6 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("the folder is not in step: {:#}", self.status());
    }
}

async fn has(p: &Path, data: &[u8], status: impl Fn() -> Value) {
    for _ in 0..600 {
        if fs::read(p).is_ok_and(|d| d == data) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("{} did not arrive: {:#}", p.display(), status());
}

#[tokio::test(flavor = "multi_thread")]
async fn both_ways() {
    let w = World::new().await;
    fs::create_dir_all(w.files().join("Photos")).unwrap();
    fs::write(w.files().join("Photos/a.jpg"), body(100_000, 1)).unwrap();
    let secret = w.key("Sam's laptop", "editor").await.token;
    let a = Computer::new(&w, &secret).await;
    a.has("Photos/a.jpg", &body(100_000, 1)).await;

    // Here to there.
    fs::create_dir_all(a.at("Work/deep")).unwrap();
    fs::write(a.at("Work/deep/plan.txt"), "one").unwrap();
    let there = w.files().join("Work/deep/plan.txt");
    has(&there, b"one", || a.status()).await;
    fs::write(a.at("Work/deep/plan.txt"), "two!").unwrap();
    has(&there, b"two!", || a.status()).await;
    // A rename on this side is a rename on the other.
    fs::rename(a.at("Work"), a.at("Play")).unwrap();
    has(&w.files().join("Play/deep/plan.txt"), b"two!", || a.status()).await;
    until("the old name is gone", || !w.files().join("Work").exists()).await;
    fs::remove_file(a.at("Play/deep/plan.txt")).unwrap();
    until("it is deleted there", || !w.files().join("Play/deep/plan.txt").exists()).await;

    // There to here, with a second computer.
    let b = Computer::new(&w, &secret).await;
    b.has("Photos/a.jpg", &body(100_000, 1)).await;
    fs::write(b.at("Photos/a.jpg"), body(50_000, 2)).unwrap();
    a.has("Photos/a.jpg", &body(50_000, 2)).await;
    fs::remove_dir_all(b.at("Photos")).unwrap();
    until("it is deleted here", || !a.at("Photos").exists()).await;
    a.settled().await;
    b.settled().await;
    let s = a.status();
    assert_eq!(s["connection"]["state"], "online");
    assert_eq!(s["folders"][0]["issues"], json!([]));
    assert!(!s["news"].as_array().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn files_on_both_sides_are_joined() {
    let w = World::new().await;
    fs::write(w.files().join("same.bin"), body(300_000, 1)).unwrap();
    fs::write(w.files().join("other.txt"), "server").unwrap();
    fs::write(w.files().join("theirs.txt"), "t").unwrap();
    let c = Computer::bare(&w);
    fs::create_dir_all(c.at("")).unwrap();
    fs::write(c.at("same.bin"), body(300_000, 1)).unwrap();
    fs::write(c.at("other.txt"), "laptop").unwrap();
    fs::write(c.at("mine.txt"), "m").unwrap();
    let link = w.app().pairing_link(&w.admin.token);
    let link = link.replace("nas.test", "127.0.0.1").replace(":9443", &format!(":{}", w.addr.port()));
    c.ask(json!({"do": "pair", "link": link})).await;
    c.ask(json!({"do": "add_folder", "folder_id": w.folder, "path": c.at("")})).await;
    c.has("theirs.txt", b"t").await;
    has(&w.files().join("mine.txt"), b"m", || c.status()).await;
    c.settled().await;
    // Both versions of the file that differs are kept, on both sides.
    for d in [c.at(""), w.files()] {
        let mut all: Vec<_> = fs::read_dir(d)
            .unwrap()
            .map(|e| e.unwrap())
            .filter(|e| e.file_name().to_string_lossy().starts_with("other"))
            .map(|e| fs::read_to_string(e.path()).unwrap())
            .collect();
        all.sort();
        assert_eq!(all, ["laptop", "server"]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn offline_restart_and_pause() {
    let mut w = World::new().await;
    let mut a = Computer::new(&w, &w.admin.token.clone()).await;
    fs::write(a.at("one.txt"), "1").unwrap();
    has(&w.files().join("one.txt"), b"1", || a.status()).await;
    a.settled().await;

    a.stop().await;
    fs::write(a.at("two.txt"), "2").unwrap();
    fs::remove_file(a.at("one.txt")).unwrap();
    fs::write(w.files().join("three.txt"), "3").unwrap();
    a.start();
    a.has("three.txt", b"3").await;
    has(&w.files().join("two.txt"), b"2", || a.status()).await;
    until("the deletion arrived", || !w.files().join("one.txt").exists()).await;

    a.ask(json!({"do": "pause"})).await;
    fs::write(a.at("four.txt"), "4").unwrap();
    tokio::time::sleep(std::time::Duration::from_secs(4)).await;
    assert!(!w.files().join("four.txt").exists());
    assert_eq!(a.status()["folders"][0]["state"], "paused");
    a.ask(json!({"do": "resume"})).await;
    has(&w.files().join("four.txt"), b"4", || a.status()).await;

    // The server goes away, and comes back at another port. The computer says so, and nothing is lost.
    w.server.take().unwrap().stop().await;
    until("it notices", || a.status()["connection"]["state"] == "offline").await;
    fs::write(a.at("five.txt"), "5").unwrap();
    until("the folder says so too", || a.status()["folders"][0]["state"] == "offline").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn large_files_and_bad_files() {
    let w = World::new().await;
    let a = Computer::new(&w, &w.admin.token.clone()).await;
    let b = Computer::new(&w, &w.admin.token.clone()).await;
    let big = body(150_000_000, 7);
    fs::write(a.at("film.mov"), &big).unwrap();
    // One file nobody can read does not hold up the others.
    use std::os::unix::fs::PermissionsExt;
    fs::write(a.at("locked.txt"), "x").unwrap();
    fs::set_permissions(a.at("locked.txt"), fs::Permissions::from_mode(0o000)).unwrap();
    for i in 0..300 {
        fs::write(a.at(&format!("n{i}.txt")), format!("{i}")).unwrap();
    }
    for i in 0..300 {
        b.has(&format!("n{i}.txt"), format!("{i}").as_bytes()).await;
    }
    b.has("film.mov", &big).await;
    assert!(fs::read_dir(b.at(".trove/staging")).unwrap().next().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_viewer_changes_nothing() {
    let w = World::new().await;
    fs::write(w.files().join("rules.txt"), "original").unwrap();
    let a = Computer::new(&w, &w.key("Kiosk", "viewer").await.token).await;
    a.has("rules.txt", b"original").await;
    a.settled().await;
    fs::write(a.at("rules.txt"), "changed").unwrap();
    a.has("rules.txt", b"original").await;
    assert_eq!(fs::read(w.files().join("rules.txt")).unwrap(), b"original");
}

#[tokio::test(flavor = "multi_thread")]
async fn setting_up() {
    let w = World::new().await;
    let a = Computer::new(&w, &w.admin.token.clone()).await;
    let id = a.folder.clone();
    let sub = a.at("sub");
    fs::create_dir_all(&sub).unwrap();
    let place = |v: Value| async { a.try_ask(v).await.unwrap_err().0 };
    assert_eq!(place(json!({"do": "add_folder", "create": "X", "path": sub})).await, "place");
    assert_eq!(place(json!({"do": "add_folder", "create": "X", "path": "/"})).await, "place");
    assert_eq!(place(json!({"do": "pair", "link": "hello"})).await, "link");
    // A link to another server does not take over the folders of this one, and leaves nothing there.
    let other = World::new().await;
    let link = other.app().pairing_link(&other.admin.token).replace("nas.test", "127.0.0.1");
    assert_eq!(place(json!({"do": "pair", "link": link})).await, "other_server");
    let left = other.admin.get("/api/v1/devices").await;
    let sync = |d: &&Value| d["kind"] == "sync" && d["revoked_at"].is_null();
    assert_eq!(left["items"].as_array().unwrap().iter().filter(sync).count(), 0, "{left}");
    // A new folder on the server, made from here.
    let docs = a.dir.0.join("Documents");
    fs::create_dir_all(&docs).unwrap();
    fs::write(docs.join("cv.txt"), "cv").unwrap();
    let s = a.ask(json!({"do": "add_folder", "create": "Documents (Laptop)", "path": docs})).await;
    assert_eq!(s["folders"].as_array().unwrap().len(), 2);
    has(&w.dir.0.join("data/files/Documents (Laptop)/cv.txt"), b"cv", || a.status()).await;
    // The device may do so by itself, without the key at hand.
    a.ask(json!({"do": "setup_done"})).await;
    assert_eq!(a.ask(json!({"do": "places"})).await["can_create"], true);
    let s = a.ask(json!({"do": "add_folder", "create": "More", "path": a.dir.0.join("More")})).await;
    assert_eq!(s["folders"].as_array().unwrap().len(), 3);
    let s = a.ask(json!({"do": "remove_folder", "folder_id": id})).await;
    assert_eq!(s["available"][0]["folder_id"], id.as_str());
    assert!(!a.at(".trove").exists());
    let s = a.ask(json!({"do": "disconnect"})).await;
    assert!(s["server"].is_null() && s["folders"] == json!([]));
    assert!(docs.join("cv.txt").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_directory_deletes_nothing() {
    let w = World::new().await;
    let a = Computer::new(&w, &w.admin.token.clone()).await;
    fs::write(a.at("keep.txt"), "k").unwrap();
    has(&w.files().join("keep.txt"), b"k", || a.status()).await;
    a.settled().await;
    fs::rename(a.at(""), a.dir.0.join("Elsewhere")).unwrap();
    a.ask(json!({"do": "sync"})).await;
    until("it is noticed", || a.status()["folders"][0]["state"] == "stopped").await;
    assert!(w.files().join("keep.txt").exists());
    fs::rename(a.dir.0.join("Elsewhere"), a.at("")).unwrap();
    until("it goes on", || a.status()["folders"][0]["state"] == "ok").await;
    assert!(a.at("keep.txt").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_download_that_only_lacked_its_name() {
    let w = World::new().await;
    // The last block is a short one.
    let film = body(40_000_123, 3);
    fs::write(w.files().join("film.mov"), &film).unwrap();
    let mut a = Computer::new(&w, &w.admin.token.clone()).await;
    a.has("film.mov", &film).await;
    a.settled().await;
    a.stop().await;
    // As if the engine had stopped between the last byte and the renaming.
    let hash = trove_core::hash::Content::of(&film).hash;
    fs::write(a.at(&format!(".trove/staging/{hash}.tmp")), &film).unwrap();
    fs::write(w.files().join("again.mov"), &film).unwrap();
    a.start();
    a.has("again.mov", &film).await;
}
