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
use trove_client::{
    engine::Engine,
    net::{self, Net},
};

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
        tokio::task::spawn_blocking(move || e.handle_owner(&v)).await.unwrap()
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

impl Computer {
    fn health(&self) -> Value {
        self.engine.as_ref().unwrap().handle(&json!({"do": "health"})).unwrap()
    }
    async fn feels(&self, state: &str) -> Value {
        for _ in 0..600 {
            let h = self.health();
            if h["state"] == state {
                return h;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("it is not {state}: {:#}", self.status());
    }
    /// Presses a button of a problem.
    async fn press(&self, action: &Value) {
        self.ask(action["ask"].clone()).await;
    }
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> =
        fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    v.retain(|n| n != ".trove");
    v.sort();
    v
}

#[tokio::test(flavor = "multi_thread")]
async fn conflicts_are_shown_and_settled() {
    let w = World::new().await;
    let token = w.admin.token.clone();
    let mut a = Computer::new(&w, &token).await;
    let long = format!("{}.txt", "long ".repeat(50));
    let all = ["both.txt", "copy.txt", "current.txt", &long];
    for n in all {
        fs::write(a.at(n), "first").unwrap();
        has(&w.files().join(n), b"first", || a.status()).await;
    }
    a.settled().await;
    let h = a.feels("ok").await;
    assert_eq!((&h["problem_count"], &h["title"]), (&json!(0), &json!("Everything is up to date")));
    a.stop().await;
    for n in all {
        fs::write(w.files().join(n), "from the server").unwrap();
    }
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    for n in all {
        fs::write(a.at(n), "from the laptop").unwrap();
    }
    a.start();
    let mut h = a.feels("attention").await;
    for _ in 0..200 {
        if h["problem_count"] == 4 && a.status()["folders"][0]["state"] == "ok" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        h = a.health();
    }
    assert_eq!(h["problem_count"], 4, "{h:#}");
    assert_eq!(h["title"], "4 things need your attention");
    assert_eq!(names(&a.at("")).len(), 8);
    let find = |n: &str| {
        let p = h["problems"].as_array().unwrap().iter().find(|p| p["paths"][0] == n);
        p.unwrap_or_else(|| panic!("{n}: {h:#}")).clone()
    };
    let read = |dir: &Path, n: &str| fs::read_to_string(dir.join(n)).unwrap();
    let copy_of = |n: &str| read(&a.at(""), &n.replace(".txt", " (conflict copy).txt"));
    let (want_copy, want_current) = (copy_of("copy.txt"), read(&a.at(""), "current.txt"));
    assert_ne!(want_copy, read(&a.at(""), "copy.txt"));

    // The server knows them too, so that its web page can show them.
    let mut told = json!(null);
    for _ in 0..300 {
        told = w.admin.get("/api/v1/devices").await;
        if told.to_string().matches("\"conflict\"").count() == 4 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(told.to_string().matches("\"conflict\"").count(), 4, "{told:#}");
    a.ask(find(&long)["versions"][0]["keep"].clone()).await;

    let both = find("both.txt");
    assert_eq!(both["actions"][0]["label"], "Keep both");
    a.press(&both["actions"][0]).await;
    a.ask(find("copy.txt")["versions"][1]["keep"].clone()).await;
    a.ask(find("current.txt")["versions"][0]["keep"].clone()).await;
    // They are gone from the list at once, and the server follows.
    assert_eq!(a.health()["problem_count"], 0);
    let end = ["both (2).txt", "both.txt", "copy.txt", "current.txt", &long];
    until("the server has the same", || names(&w.files()) == end).await;
    a.settled().await;
    assert_eq!(names(&a.at("")), end);
    for dir in [a.at(""), w.files()] {
        assert_eq!(
            (read(&dir, "copy.txt"), read(&dir, "current.txt")),
            (want_copy.clone(), want_current.clone())
        );
    }
    a.feels("ok").await;
    assert_eq!(
        a.try_ask(find("copy.txt")["versions"][1]["keep"].clone()).await.unwrap_err().1,
        "This was settled already"
    );
    // What was not wanted can be got back on the server.
    let gone = w.admin.get(&w.at("/entries?deleted=true")).await;
    assert_eq!(gone["items"].as_array().unwrap().len(), 3, "{gone:#}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_version_that_is_still_changing_is_not_thrown_away() {
    let mut w = World::new().await;
    let a = Computer::new(&w, &w.admin.token.clone()).await;
    fs::write(a.at("x (conflict copy).txt"), "copy").unwrap();
    fs::write(a.at("x.txt"), "current").unwrap();
    let h = a.feels("attention").await;
    a.settled().await;
    // The edit never reaches the server, so it must not be deleted here.
    w.server.take().unwrap().stop().await;
    until("it is offline", || a.status()["connection"]["state"] == "offline").await;
    fs::write(a.at("x (conflict copy).txt"), "a new edit").unwrap();
    let e = a.try_ask(h["problems"][0]["versions"][0]["keep"].clone()).await.unwrap_err();
    assert!(e.1.contains("still changing"), "{e:?}");
    assert_eq!(fs::read_to_string(a.at("x (conflict copy).txt")).unwrap(), "a new edit");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_that_moved_or_is_gone() {
    let w = World::new().await;
    let a = Computer::new(&w, &w.admin.token.clone()).await;
    for i in 0..20 {
        fs::write(a.at(&format!("{i}.txt")), body(1000, i)).unwrap();
    }
    for i in 0..20 {
        has(&w.files().join(format!("{i}.txt")), &body(1000, i), || a.status()).await;
    }
    a.settled().await;
    let new = a.dir.0.join("Elsewhere");
    fs::rename(a.at(""), &new).unwrap();
    a.ask(json!({"do": "sync"})).await;
    let h = a.feels("attention").await;
    let p = &h["problems"][0];
    assert_eq!(p["title"], "The folder Files is not where it was");
    assert_eq!((&p["actions"][0]["view"], &p["alert"]), (&json!("locate"), &json!(true)));
    let locate = |to: &Path| json!({"do": "locate", "folder_id": a.folder, "path": to});
    assert_eq!(a.try_ask(locate(&a.dir.0)).await.unwrap_err().0, "place");
    a.ask(locate(&new)).await;
    fs::write(new.join("moved.txt"), "it goes on").unwrap();
    has(&w.files().join("moved.txt"), b"it goes on", || a.status()).await;
    a.settled().await;
    assert_eq!(names(&w.files()).len(), 21);

    // Gone altogether: it comes back from the server, where nothing was deleted.
    fs::remove_dir_all(&new).unwrap();
    a.ask(json!({"do": "sync"})).await;
    let h = a.feels("attention").await;
    a.press(&h["problems"][0]["actions"][1]).await;
    has(&new.join("7.txt"), &body(1000, 7), || a.status()).await;
    a.settled().await;
    assert_eq!((names(&new).len(), names(&w.files()).len()), (21, 21));
    a.feels("ok").await;
}

/// A file that the backup does not have is still on a computer. The server gets it from there, and nobody
/// takes the gap for a deletion.
#[tokio::test(flavor = "multi_thread")]
async fn the_server_comes_back_from_its_backup() {
    let mut w = World::new().await;
    let second = w.dir.0.join("second");
    fs::create_dir(&second).unwrap();
    w.restart().await;
    let a = Computer::new(&w, &w.admin.token.clone()).await;
    fs::write(a.at("one.txt"), "1").unwrap();
    fs::write(a.at("lost.txt"), "lost").unwrap();
    fs::write(a.at("changed.txt"), "old").unwrap();
    has(&w.files().join("lost.txt"), b"lost", || a.status()).await;
    has(&w.files().join("changed.txt"), b"old", || a.status()).await;
    a.settled().await;
    w.admin.put("/api/v1/backup", json!({"kind": "directory", "path": second})).await;
    let app = w.app().clone();
    until("the backup is done", || {
        app.db.read(trove_server::backup::report).unwrap().check.is_some()
            && app.backup.progress.lock().unwrap().is_none()
    })
    .await;
    // After the backup: one file is damaged in it, one changes, and one is new.
    fs::write(second.join("trove-backup/Files/Files/lost.txt"), "lxst").unwrap();
    fs::write(a.at("changed.txt"), "new").unwrap();
    fs::write(a.at("late.txt"), "late").unwrap();
    has(&w.files().join("changed.txt"), b"new", || a.status()).await;
    has(&w.files().join("late.txt"), b"late", || a.status()).await;
    a.settled().await;
    fs::remove_dir_all(w.files()).unwrap();
    w.admin.post("/api/v1/backup/restore", json!({})).await;
    drop(app);
    w.restart().await;
    w.ready(&w.folder.clone()).await;
    until("it notices", || a.status()["connection"]["state"] == "offline").await;
    a.ask(json!({"do": "address", "address": format!("127.0.0.1:{}", w.addr.port())})).await;
    for (n, data) in [("one.txt", "1"), ("lost.txt", "lost"), ("changed.txt", "new"), ("late.txt", "late")] {
        has(&w.files().join(n), data.as_bytes(), || a.status()).await;
        a.has(n, data.as_bytes()).await;
    }
    // The content from the backup and that of the computer are both kept.
    has(&w.files().join("changed (conflict copy).txt"), b"old", || a.status()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_server_moves() {
    let mut w = World::new().await;
    let a = Computer::new(&w, &w.admin.token.clone()).await;
    fs::write(a.at("one.txt"), "1").unwrap();
    has(&w.files().join("one.txt"), b"1", || a.status()).await;
    a.settled().await;
    // It comes back at another port.
    let old = w.addr.port();
    while w.addr.port() == old {
        // The system chooses it, and now and then it is the same one.
        w.restart().await;
    }
    until("it notices", || a.status()["connection"]["state"] == "offline").await;
    assert!(["connecting", "attention"].contains(&a.health()["state"].as_str().unwrap()));
    // Another server is not taken for this one.
    let other = World::new().await;
    let to = |p: u16| json!({"do": "address", "address": format!("127.0.0.1:{p}")});
    assert_eq!(a.try_ask(to(other.addr.port())).await.unwrap_err().0, "stranger");
    assert_eq!(a.try_ask(to(1)).await.unwrap_err().0, "offline");
    a.ask(to(w.addr.port())).await;
    fs::write(a.at("two.txt"), "2").unwrap();
    has(&w.files().join("two.txt"), b"2", || a.status()).await;
    a.feels("ok").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn names_and_files_that_cannot_sync() {
    let w = World::new().await;
    let a = Computer::new(&w, &w.admin.token.clone()).await;
    a.settled().await;
    fs::write(a.at("a\tb.txt"), "tab").unwrap();
    std::os::unix::fs::symlink("nowhere", a.at("link")).unwrap();
    let mut h = a.feels("attention").await;
    for _ in 0..200 {
        if h["problem_count"] == 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        h = a.health();
    }
    assert_eq!(h["problem_count"], 2, "{h:#}");
    let name = &h["problems"][0]["actions"][0];
    assert_eq!(name["label"], "Rename to a-b.txt");
    a.press(name).await;
    has(&w.files().join("a-b.txt"), b"tab", || a.status()).await;
    let h = a.health();
    let ignore = &h["problems"][0]["actions"][0];
    assert_eq!((&h["problem_count"], &ignore["label"]), (&json!(1), &json!("Ignore")));
    a.press(ignore).await;
    let h = a.feels("ok").await;
    assert_eq!(h["ignored"], 1);
    a.ask(json!({"do": "ignore_nothing"})).await;
    a.feels("attention").await;
}

/// An app that is newer than its server learns why something does not work, and does not take it for a
/// folder that is gone (docs/protocol.md §12).
#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_is_too_old() {
    let w = World::new().await;
    let c = Computer::new(&w, &w.admin.token).await;
    let home = c.dir.0.join("home");
    let server = trove_client::config::Config::load(&home).unwrap().server.unwrap();
    let ask = |method: &'static str, path: &'static str| {
        let server = server.clone();
        tokio::task::spawn_blocking(move || {
            let net = Net::of(net::runtime().unwrap(), &server);
            net.call(method, path, &Value::Null).unwrap_err()
        })
    };
    assert_eq!(ask("GET", "/api/v1/something-new").await.unwrap().code(), "server_too_old");
    assert_eq!(ask("PUT", "/api/v1/self").await.unwrap().code(), "server_too_old");
    assert_eq!(ask("GET", "/api/v1/folders/fld_gone").await.unwrap().code(), "not_found");
    let f = ask("GET", "/api/v2/self").await.unwrap();
    assert!(f.code() == "unsupported_version" && f.is_connection());
}

/// Makes everything so far look older than it is, so that it counts for the guard.
fn age(w: &World) {
    w.db().execute("UPDATE change SET at=at-?1", [3 * 3_600_000]).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mass_change_is_held_until_an_answer() {
    let w = World::new().await;
    let secret = w.key("Sam's laptop", "owner").await.token;
    let a = Computer::new(&w, &secret).await;
    let letter = |i: usize| format!("Dear reader, this is letter {i}.");
    for d in ["Letters", "Letters/Old"] {
        fs::create_dir_all(a.at(d)).unwrap();
        (0..80).for_each(|i| fs::write(a.at(&format!("{d}/{i}.txt")), letter(i)).unwrap());
    }
    let there = w.files();
    let count = |dir: &Path| {
        let names = |d: &str| {
            fs::read_dir(dir.join(d)).map_or(0, |l| l.flatten().filter(|e| e.path().is_file()).count())
        };
        names("Letters") + names("Letters/Old")
    };
    until("everything arrived", || count(&there) == 160).await;
    let b = Computer::new(&w, &secret).await;
    until("the other computer has it", || count(&b.at("")) == 160).await;
    a.settled().await;
    b.settled().await;
    age(&w);

    // Ransomware: every file is encrypted in its place, and renamed.
    for d in ["Letters", "Letters/Old"] {
        for i in 0..80 {
            let p = a.at(&format!("{d}/{i}.txt"));
            fs::write(&p, body(5000, i as u8)).unwrap();
            fs::rename(&p, a.at(&format!("{d}/{i}.txt.locked"))).unwrap();
        }
    }
    let asked = |c: &Computer| {
        let h = c.engine.as_ref().unwrap().handle(&json!({"do": "health"})).unwrap();
        h["problems"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"].as_str().unwrap().starts_with("held|"))
            .cloned()
    };
    until("the user is asked", || asked(&a).is_some_and(|q| q["count"] == 160)).await;
    let q = asked(&a).unwrap();
    assert_eq!(q["title"], "160 files in Files became unreadable at once");
    // New work goes through meanwhile, in both directions.
    fs::write(a.at("Letters/today.txt"), "today").unwrap();
    b.has("Letters/today.txt", b"today").await;
    fs::write(b.at("Letters/reply.txt"), "reply").unwrap();
    a.has("Letters/reply.txt", b"reply").await;
    assert!(asked(&b).is_none());
    // The other computer still has the good contents, except for what was sent before there was enough to notice.
    let good = |c: &Path, end: &str| {
        (0..80).all(|i| {
            fs::read(c.join(format!("Letters/{i}.txt{end}"))).is_ok_and(|d| d == letter(i).as_bytes())
        })
    };
    let intact = |i: &usize| {
        ["", ".locked"].iter().any(|end| {
            fs::read(b.at(&format!("Letters/{i}.txt{end}"))).is_ok_and(|d| d == letter(*i).as_bytes())
        })
    };
    let lost = (0..80).filter(|i| !intact(i)).count();
    assert!(lost < 50, "{lost} files got through");

    a.ask(q["actions"][0]["ask"].clone()).await;
    for dir in [a.at(""), b.at(""), there.clone()] {
        until("the files are back", || good(&dir, "") && count(&dir) == 162).await;
    }
    assert!(asked(&a).is_none());
    a.settled().await;

    // A deletion that is meant.
    age(&w);
    fs::remove_dir_all(a.at("Letters")).unwrap();
    until("the user is asked", || asked(&a).is_some_and(|q| q["count"] == 162)).await;
    let q = asked(&a).unwrap();
    assert_eq!(q["actions"][1]["label"], "Delete them everywhere");
    assert_eq!(count(&b.at("")), 162);
    a.ask(q["actions"][1]["ask"].clone()).await;
    until("it is gone everywhere", || !b.at("Letters").exists() && !there.join("Letters").exists()).await;
    a.settled().await;
    b.settled().await;
    assert!(asked(&a).is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn settings_stay() {
    let w = World::new().await;
    let secret = w.key("Sam's laptop", "editor").await.token;
    let mut c = Computer::new(&w, &secret).await;
    c.settled().await;
    let all = |a, b, c| json!({"storage_sense": a, "notifications": b, "keep_awake": c, "new_folders": cfg!(windows), "auto_update": null});
    assert_eq!(c.status()["settings"], all(true, true, true));
    for name in ["storage_sense", "notifications"] {
        c.ask(json!({"do": "set", "name": name, "on": false})).await;
    }
    assert_eq!(c.status()["settings"], all(false, false, true));
    assert_eq!(c.ask(json!({"do": "health"})).await["notify"], false);
    assert_eq!(c.try_ask(json!({"do": "set", "name": "colour", "on": true})).await.unwrap_err().0, "invalid");
    assert_eq!(c.try_ask(json!({"do": "set", "name": "keep_awake"})).await.unwrap_err().0, "invalid");
    // The folder was opened again for that, and goes on.
    fs::write(c.at("after.txt"), "after").unwrap();
    has(&w.files().join("after.txt"), b"after", || c.status()).await;
    c.stop().await;
    c.start();
    assert_eq!(c.status()["settings"], all(false, false, true));
    // Another server does not change what the user wants here.
    c.ask(json!({"do": "disconnect"})).await;
    assert_eq!(c.status()["settings"], all(false, false, true));
}

#[tokio::test(flavor = "multi_thread")]
async fn settings_follow_the_user() {
    let w = World::new().await;
    let secret = w.key("Sam", "editor").await.token;
    let set = |name: &str, on: bool| json!({"do": "set", "name": name, "on": on});
    let is = |c: &Computer, name: &str| c.status()["settings"][name].clone();
    // One that somebody changed before there was a server counts for all.
    let mut a = Computer::bare(&w);
    a.ask(set("keep_awake", false)).await;
    let link = |v: Value| {
        let l = v["link"].as_str().unwrap().replace("nas.test", "127.0.0.1");
        json!({"do": "pair", "link": l.replace(":9443", &format!(":{}", w.addr.port()))})
    };
    let sam = w.admin.with(&secret);
    a.ask(link(sam.post("/api/v1/handoff", json!({"kind": "sync"})).await)).await;
    let there = async |name: &str| sam.get("/api/v1/self").await["settings"]["values"][name].clone();
    for _ in 0..100 {
        if there("keep_awake").await == false {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(there("keep_awake").await, false);
    let b = Computer::new(&w, &secret).await;
    until("the second computer has it", || is(&b, "keep_awake") == false).await;
    // In both directions, and a folder goes on when it was opened again for that.
    b.ask(set("storage_sense", false)).await;
    b.ask(set("auto_update", true)).await;
    until("the first one has them", || is(&a, "storage_sense") == false && is(&a, "auto_update") == true)
        .await;
    a.ask(set("storage_sense", true)).await;
    until("and back", || is(&b, "storage_sense") == true).await;
    b.settled().await;

    // Somebody else's computer has nothing to do with it.
    let other = Computer::new(&w, &w.key("Vera", "editor").await.token).await;
    assert_eq!(is(&other, "keep_awake"), true);

    // A computer that was off gets what changed meanwhile, unless it has settings of its own.
    a.stop().await;
    b.ask(set("notifications", false)).await;
    until("the second one says so", || is(&b, "notifications") == false).await;
    a.start();
    until("it caught up", || is(&a, "notifications") == false).await;
    assert_eq!(a.status()["same_settings"], true);
    a.ask(set("same_settings", false)).await;
    a.ask(set("notifications", true)).await;
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    assert_eq!((is(&a, "notifications"), is(&b, "notifications")), (true.into(), false.into()));
    a.ask(set("same_settings", true)).await;
    until("it joins the others again", || is(&a, "notifications") == false).await;

    let bad = sam.call("PUT", "/api/v1/self/settings/No%20Name", json!({"on": true})).await;
    assert_eq!(bad.status, 400);
}

/// All of them wait for one upload, and none may be forgotten when it is done.
#[tokio::test(flavor = "multi_thread")]
async fn copies_in_several_directories_all_arrive() {
    let w = World::new().await;
    let secret = w.key("Sam's laptop", "editor").await.token;
    let a = Computer::new(&w, &secret).await;
    a.settled().await;
    for d in ["One", "Two", "Three"] {
        fs::create_dir_all(a.at(d)).unwrap();
        (0..20).for_each(|i| fs::write(a.at(&format!("{d}/{i}")), format!("same {i}")).unwrap());
    }
    let all = || ["One", "Two", "Three"].iter().all(|d| w.files().join(d).join("19").exists());
    until("every copy is there", all).await;
}

impl Computer {
    /// Ticks or unticks subfolders by their name, at the top of the folder.
    async fn choose(&self, leave_out: &[&str], sync: &[&str]) {
        let all = self.ask(json!({"do": "subfolders", "folder_id": self.folder})).await;
        let ids = |names: &[&str]| -> Vec<Value> {
            let one =
                |n: &&str| all["subfolders"].as_array().unwrap().iter().find(|s| s["name"] == *n).unwrap();
            names.iter().map(|n| one(n)["id"].clone()).collect()
        };
        let what = json!({"do": "choose_subfolders", "folder_id": self.folder, "leave_out": ids(leave_out), "sync": ids(sync)});
        self.ask(what).await;
    }
}

/// What is left out leaves this computer, and nothing else (docs/protocol.md §7.6).
#[tokio::test(flavor = "multi_thread")]
async fn subfolders_can_be_left_out() {
    let w = World::new().await;
    fs::create_dir_all(w.files().join("Videos/2024/raw")).unwrap();
    fs::create_dir_all(w.files().join("Work")).unwrap();
    fs::write(w.files().join("Videos/2024/raw/a.mp4"), body(3_000_000, 1)).unwrap();
    fs::write(w.files().join("Videos/b.mp4"), body(1000, 2)).unwrap();
    fs::write(w.files().join("Work/plan.txt"), "plan").unwrap();
    let mut a = Computer::new(&w, &w.admin.token).await;
    let b = Computer::new(&w, &w.admin.token).await;
    for c in [&a, &b] {
        c.has("Videos/2024/raw/a.mp4", &body(3_000_000, 1)).await;
        c.has("Work/plan.txt", b"plan").await;
        c.settled().await;
    }
    let all = a.ask(json!({"do": "subfolders", "folder_id": a.folder})).await;
    let top = |n: usize| {
        let s = &all["subfolders"][n];
        (s["name"].clone(), s["sync"].clone(), s["more"].clone(), s["files"].clone(), s["bytes"].clone())
    };
    assert_eq!(top(0), (json!("Videos"), json!(true), json!(true), json!(2), json!(3_001_000)));
    assert_eq!(top(1), (json!("Work"), json!(true), json!(false), json!(1), json!(4)));
    let inner =
        a.ask(json!({"do": "subfolders", "folder_id": a.folder, "parent": all["subfolders"][0]["id"]}));
    assert_eq!(inner.await["subfolders"][0]["name"], "2024");

    // A file that was added at the last moment still gets to the server first.
    fs::write(a.at("Videos/new.mp4"), body(2_000_000, 3)).unwrap();
    a.choose(&["Videos"], &[]).await;
    has(&w.files().join("Videos/new.mp4"), &body(2_000_000, 3), || a.status()).await;
    until("it is off this computer", || !a.at("Videos").exists()).await;
    a.settled().await;
    b.has("Videos/new.mp4", &body(2_000_000, 3)).await;
    assert_eq!(a.status()["folders"][0]["left_out"], 1);

    // Nothing in it comes here, also after a restart. The rest goes on.
    a.stop().await;
    a.start();
    fs::write(b.at("Videos/later.mp4"), "later").unwrap();
    fs::write(b.at("Work/plan.txt"), "plan 2").unwrap();
    has(&w.files().join("Videos/later.mp4"), b"later", || b.status()).await;
    a.has("Work/plan.txt", b"plan 2").await;
    a.settled().await;
    assert!(!a.at("Videos").exists());
    for f in ["Videos/2024/raw/a.mp4", "Videos/b.mp4", "Videos/new.mp4", "Videos/later.mp4"] {
        assert!(w.files().join(f).exists() && b.at(f).exists(), "{f} is gone");
    }

    // The power fails when the files of a folder are off the disk and nothing has noted that yet. This looks as
    // if the user had deleted them, and must not delete them anywhere else.
    a.stop().await;
    let home = a.dir.0.join("home");
    let mut config = trove_client::config::Config::load(&home).unwrap();
    let work = all["subfolders"][1]["id"].as_str().unwrap().to_string();
    config.folders[0].skip.insert(work.clone());
    config.save(&home).unwrap();
    fs::remove_dir_all(a.at("Work")).unwrap();
    a.start();
    a.settled().await;
    b.settled().await;
    assert_eq!(fs::read(w.files().join("Work/plan.txt")).unwrap(), b"plan 2");
    assert_eq!(fs::read(b.at("Work/plan.txt")).unwrap(), b"plan 2");
    a.choose(&[], &["Work"]).await;
    a.has("Work/plan.txt", b"plan 2").await;
    a.settled().await;

    // A new folder of the same name is the user's own until they decide.
    fs::create_dir(a.at("Videos")).unwrap();
    fs::write(a.at("Videos/own.txt"), "own").unwrap();
    let h = a.feels("attention").await;
    let p = &h["problems"][0];
    assert_eq!(p["title"], "The folder Videos stays on this computer only");
    assert!(!w.files().join("Videos/own.txt").exists());
    a.press(&p["actions"][0]).await;
    has(&w.files().join("Videos (2)/own.txt"), b"own", || a.status()).await;
    a.feels("ok").await;

    a.choose(&[], &["Videos"]).await;
    a.has("Videos/2024/raw/a.mp4", &body(3_000_000, 1)).await;
    a.has("Videos/later.mp4", b"later").await;
    a.settled().await;
    assert_eq!(a.status()["folders"][0]["left_out"], 0);
}

/// What can never be sent does not keep a folder waiting that is left out.
#[tokio::test(flavor = "multi_thread")]
async fn leftovers_in_a_subfolder() {
    let w = World::new().await;
    fs::create_dir_all(w.files().join("Videos/2024")).unwrap();
    fs::write(w.files().join("Videos/2024/a.mp4"), body(1000, 1)).unwrap();
    let a = Computer::new(&w, &w.admin.token).await;
    let reader = Computer::new(&w, &w.key("Reader", "viewer").await.token).await;
    for c in [&a, &reader] {
        c.has("Videos/2024/a.mp4", &body(1000, 1)).await;
        c.settled().await;
    }
    std::os::unix::fs::symlink("nowhere", a.at("Videos/2024/link")).unwrap();
    fs::write(reader.at("Videos/2024/mine.txt"), "mine").unwrap();
    for c in [&a, &reader] {
        c.choose(&["Videos"], &[]).await;
        until("the file is off this computer", || !c.at("Videos/2024/a.mp4").exists()).await;
        let issues = || c.status()["folders"][0]["issues"].clone();
        // Until the folder is off the disk, it may still tell about the link in it.
        until("it says so", || issues()[0]["issue"] == "name_skipped").await;
        c.settled().await;
        assert_eq!(issues().as_array().unwrap().len(), 1);
        assert_eq!((&issues()[0]["issue"], &issues()[0]["path"]), (&json!("name_skipped"), &json!("Videos")));
    }
    assert!(a.at("Videos/2024/link").is_symlink());
    assert_eq!(fs::read(reader.at("Videos/2024/mine.txt")).unwrap(), b"mine");
    assert_eq!(names(&w.files().join("Videos/2024")), ["a.mp4"]);
    // Together again.
    a.choose(&[], &["Videos"]).await;
    a.has("Videos/2024/a.mp4", &body(1000, 1)).await;
}

/// The same in a folder that is deleted on the server.
#[tokio::test(flavor = "multi_thread")]
async fn leftovers_in_a_deleted_folder() {
    let w = World::new().await;
    fs::create_dir_all(w.files().join("Old/2024")).unwrap();
    fs::write(w.files().join("Old/2024/a.txt"), "a").unwrap();
    fs::create_dir_all(w.files().join("Gone")).unwrap();
    fs::write(w.files().join("Gone/b.txt"), "b").unwrap();
    let a = Computer::new(&w, &w.admin.token).await;
    let reader = Computer::new(&w, &w.key("Reader", "viewer").await.token).await;
    for c in [&a, &reader] {
        c.has("Old/2024/a.txt", b"a").await;
        c.has("Gone/b.txt", b"b").await;
        c.settled().await;
    }
    std::os::unix::fs::symlink("nowhere", a.at("Old/2024/link")).unwrap();
    fs::write(reader.at("Gone/mine.txt"), "mine").unwrap();
    for c in [&a, &reader] {
        until("it was seen", || c.status()["folders"][0]["issues"].as_array().is_some_and(|i| i.len() == 1))
            .await;
        c.settled().await;
    }
    fs::remove_dir_all(w.files().join("Old")).unwrap();
    fs::remove_dir_all(w.files().join("Gone")).unwrap();
    for c in [&a, &reader] {
        until("the files are gone", || !c.at("Old/2024/a.txt").exists() && !c.at("Gone/b.txt").exists())
            .await;
        c.settled().await;
    }
    assert!(a.at("Old/2024/link").is_symlink());
    assert!(!a.at("Gone").exists());
    assert_eq!(fs::read(reader.at("Gone/mine.txt")).unwrap(), b"mine");
    // The folder with the link comes back, without the file. The viewer's own stays with the viewer.
    until("it is back", || w.files().join("Old/2024").is_dir() && reader.at("Old/2024").is_dir()).await;
    assert_eq!(names(&w.files().join("Old/2024")), [""; 0]);
    assert!(!w.files().join("Gone").exists());
}

const BLOCK: usize = 4 << 20;

impl Computer {
    /// All bytes of files that went over the line so far.
    fn carried(&self) -> usize {
        let pool = &self.engine.as_ref().unwrap().shared.pool;
        pool.carried.load(std::sync::atomic::Ordering::Relaxed) as usize
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_to_a_large_file_downloads_only_what_changed() {
    let w = World::new().await;
    let a = Computer::new(&w, &w.admin.token.clone()).await;
    let b = Computer::new(&w, &w.admin.token.clone()).await;
    let mut disk = body(15 * BLOCK + 1000, 1);
    fs::write(a.at("disk.img"), &disk).unwrap();
    b.has("disk.img", &disk).await;
    b.settled().await;

    // In the middle, and at the end, where it grows.
    let before = b.carried();
    disk[7 * BLOCK + 5] ^= 1;
    disk.extend(body(1000, 2));
    fs::write(a.at("disk.img"), &disk).unwrap();
    b.has("disk.img", &disk).await;
    b.settled().await;
    assert_eq!(b.carried() - before, BLOCK + 2000);

    // It becomes shorter, under another name, and is all there already.
    let before = b.carried();
    disk.truncate(3 * BLOCK);
    fs::write(a.at("disk.img"), &disk).unwrap();
    fs::rename(a.at("disk.img"), a.at("small.img")).unwrap();
    b.has("small.img", &disk).await;
    b.settled().await;
    assert_eq!(b.carried() - before, 0);
    assert!(!b.at("disk.img").exists());
    assert_eq!(names(&b.at(".trove/staging")), [""; 0]);
}

/// What is taken from the old file is right whatever happened to that file, and so is the rest.
#[tokio::test(flavor = "multi_thread")]
async fn an_old_file_that_is_not_as_expected() {
    use std::sync::{atomic::Ordering::Relaxed, mpsc};
    use trove_client::{
        config::Config,
        disk::Disk,
        folder::Msg,
        transfer::{Old, Pool, Wire},
    };
    use trove_core::hash::{Content, Hash};
    use trove_engine::realfs::RealFs;

    let w = World::new().await;
    let c = Computer::new(&w, &w.admin.token).await;
    let server = Config::load(&c.dir.0.join("home")).unwrap().server.unwrap();
    let old = body(6 * BLOCK + 77, 1);
    let mut new = old.clone();
    new[4 * BLOCK] ^= 1;
    w.admin.upload(&w.folder, &new).await;
    let folder = w.folder.clone();
    let test = move || {
        let net = Arc::new(Net::of(net::runtime().unwrap(), &server));
        let content = Content::of(&new);
        // Downloads into a new directory, and returns how much came over the line.
        let get = |prepare: &dyn Fn(&Path), old: Option<Old>| {
            let dir = Dir::new();
            fs::create_dir_all(dir.0.join(".trove/staging")).unwrap();
            prepare(&dir.0);
            let (tell, hear) = mpsc::channel();
            let pool = Pool::start().unwrap();
            let disk = Arc::new(Disk::new(Arc::new(RealFs::open(&dir.0).unwrap()), true));
            let wire = Wire::new(&folder, disk, net.clone(), pool.clone(), tell);
            wire.ask(content.clone(), "file", old);
            let got = |m: Msg| matches!(m, Msg::Got(h) if h == content.hash);
            assert!(got(hear.recv_timeout(std::time::Duration::from_secs(30)).unwrap()));
            pool.stop();
            let part = dir.0.join(trove_client::transfer::part(&content.hash));
            assert!(fs::read(part).unwrap() == new);
            pool.carried.load(Relaxed) as usize
        };
        let is = |data: &[u8]| Some(Old { path: "file".into(), content: Content::of(data) });
        let write = |data: &[u8]| {
            let data = data.to_vec();
            move |d: &Path| fs::write(d.join("file"), &data).unwrap()
        };
        assert_eq!(get(&|_| (), None), new.len());
        assert_eq!(get(&write(&old), is(&old)), BLOCK);
        // Gone, cut off, and edited after it was synced.
        assert_eq!(get(&|_| (), is(&old)), new.len());
        assert_eq!(get(&write(&old[..2 * BLOCK + 9]), is(&old)), new.len() - 2 * BLOCK);
        let mut edited = old.clone();
        edited[BLOCK] ^= 1;
        edited[5 * BLOCK] ^= 1;
        assert_eq!(get(&write(&edited), is(&old)), 3 * BLOCK);
        // A link leads out of the folder, so it is not followed.
        let link = |d: &Path| std::os::unix::fs::symlink("/dev/zero", d.join("file")).unwrap();
        assert_eq!(get(&link, is(&old)), new.len());
        // The blocks are there, but somewhere else.
        let turned = [&old[3 * BLOCK..6 * BLOCK], &old[..3 * BLOCK]].concat();
        assert_eq!(get(&write(&turned), is(&turned)), BLOCK + 77);
        // An earlier attempt got into the block that changed, and what it wrote last is damaged.
        let tmp = |h: Hash, data: Vec<u8>| {
            move |d: &Path| fs::write(d.join(format!(".trove/staging/{h}.tmp")), &data).unwrap()
        };
        let damaged = [&new[..5 * BLOCK], &[0; 5000]].concat();
        assert_eq!(get(&tmp(content.hash, damaged), None), BLOCK + 77);
        let both = |d: &Path| {
            tmp(content.hash, new[..4 * BLOCK + 10].to_vec())(d);
            write(&old)(d);
        };
        assert_eq!(get(&both, is(&old)), BLOCK);
    };
    tokio::task::spawn_blocking(test).await.unwrap();
}

/// The engine that works for everybody on a computer (docs/client.md §3), apart from what only Windows does.
#[tokio::test(flavor = "multi_thread")]
async fn for_everybody() {
    use trove_client::{control::Remote, engine::Engine as E};
    use trove_engine::realfs::identity;
    let w = World::new().await;
    fs::write(w.files().join("a.txt"), "there").unwrap();
    let key = w.key("Reception", "editor").await;
    let dir = Arc::new(Dir::new());
    let (home, public) = (dir.0.join("home"), dir.0.join("public"));
    fs::create_dir(&public).unwrap();
    let start = || Some(E::start_for_everyone(&home, &public).unwrap().unwrap());
    let mut c = Computer { engine: start(), dir: dir.clone(), folder: w.folder.clone() };
    let v = w.admin.with(&key.token).post("/api/v1/handoff", json!({"kind": "sync"})).await;
    let link = v["link"].as_str().unwrap();
    let link = link.replace("nas.test", "127.0.0.1").replace(":9443", &format!(":{}", w.addr.port()));
    c.ask(json!({"do": "pair", "link": link, "name": "Reception"})).await;

    // Only the very directory that an administrator has prepared will do.
    fs::create_dir(c.at("")).unwrap();
    let add =
        |place: Value| json!({"do": "add_folder", "folder_id": w.folder, "path": c.at(""), "place": place});
    for place in [Value::Null, json!([1, 2])] {
        assert_eq!(c.try_ask(add(place)).await.unwrap_err().0, "place");
    }
    c.ask(add(json!(identity(&c.at("")).unwrap()))).await;
    c.has("a.txt", b"there").await;
    fs::write(c.at("b.txt"), "here").unwrap();
    has(&w.files().join("b.txt"), b"here", || c.status()).await;

    // How long files stay that nobody uses.
    let keep = |days: Value| json!({"do": "free_after", "folder_id": w.folder, "free_after": days});
    assert_eq!(c.status()["folders"][0]["free_after"], Value::Null);
    for wrong in [json!(-1), json!(3651), json!("7"), json!(1.5)] {
        assert_eq!(c.try_ask(keep(wrong)).await.unwrap_err().0, "invalid");
    }
    c.ask(keep(json!(0))).await;
    assert_eq!(c.status()["folders"][0]["free_after"], 0);
    c.ask(keep(Value::Null)).await;
    assert_eq!(c.status()["folders"][0]["free_after"], Value::Null);
    c.ask(keep(json!(7))).await;
    let devices = w.admin.get("/api/v1/devices").await;
    let all = devices["items"].as_array().unwrap();
    assert!(all.iter().any(|d| d["name"] == "Reception" && d["shared"] == true), "{devices:#}");

    // Everybody may look and settle problems with files, and nothing else.
    let ask = |v: Value| {
        let p = public.clone();
        tokio::task::spawn_blocking(move || Remote::open(&p).unwrap().ask(&v).unwrap())
    };
    let s = ask(json!({"do": "status"})).await.unwrap();
    assert_eq!(
        (&s["ok"]["folders"][0]["name"], &s["ok"]["server"]["label"]),
        (&c.status()["folders"][0]["name"], &Value::Null)
    );
    assert!(ask(json!({"do": "sync"})).await.unwrap()["ok"].is_object());
    for what in [
        "invite",
        "pause",
        "remove_folder",
        "disconnect",
        "quit",
        "add_folder",
        "places",
        "pair",
        "locate",
        "free_after",
    ] {
        let a = ask(json!({"do": what, "folder_id": w.folder})).await.unwrap();
        assert_eq!(a["error"]["code"], "forbidden", "{what}: {a}");
    }

    let a = ask(json!({"do": "answer", "folder_id": w.folder, "hold_id": "hld_other", "allow": true})).await;
    assert_eq!(a.unwrap()["error"]["code"], "not_found");

    // Another directory in its place is not used, even if it looks the same.
    c.settled().await;
    c.stop().await;
    let away = dir.0.join("away");
    fs::rename(c.at(""), &away).unwrap();
    fs::create_dir_all(c.at(".trove/staging")).unwrap();
    fs::copy(away.join(".trove/root"), c.at(".trove/root")).unwrap();
    c.engine = start();
    until("the trap is noticed", || c.status()["folders"][0]["cause"] == "missing").await;
    assert!(!c.at("a.txt").exists());
    assert_eq!(fs::read(w.files().join("a.txt")).unwrap(), b"there");
    fs::remove_dir_all(c.at("")).unwrap();
    fs::rename(&away, c.at("")).unwrap();
    c.ask(json!({"do": "sync"})).await;
    c.settled().await;
    assert_eq!(c.status()["folders"][0]["free_after"], 7);

    // Whoever may only look cannot settle anything either.
    let me = key.get("/api/v1/self").await;
    let at = format!("/api/v1/folders/{}/access/{}", w.folder, me["key_id"].as_str().unwrap());
    w.admin.put(&at, json!({"role": "viewer"})).await;
    let rename = json!({"do": "rename", "folder_id": w.folder, "path": "a.txt", "name": "c.txt"});
    for n in 0.. {
        if ask(rename.clone()).await.unwrap()["error"]["code"] == "forbidden" {
            break;
        }
        assert!(n < 100, "the new role does not arrive");
        // It was renamed before the role arrived.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    // Except for getting a damaged file from the server, which only this computer notices.
    let mend = |theirs| json!({"do": "mend", "folder_id": w.folder, "path": "a.txt", "theirs": theirs});
    assert_eq!(ask(mend(false)).await.unwrap()["error"]["code"], "forbidden");
    let got = ask(mend(true)).await.unwrap();
    assert_ne!(got["error"]["code"], "forbidden", "{got}");
    c.stop().await;
}

/// A computer that IT has set up with one link (docs/client.md §13), apart from what only Windows does.
#[tokio::test(flavor = "multi_thread")]
async fn managed() {
    use trove_client::engine::Engine as E;
    use trove_engine::realfs::identity;
    let w = World::new().await;
    fs::write(w.files().join("a.txt"), "there").unwrap();
    let key = w.key("Evidence room", "editor").await;
    let id = key.get("/api/v1/self").await["key_id"].as_str().unwrap().to_string();
    let dir = Arc::new(Dir::new());
    let (public, root) = (dir.0.join("public"), dir.0.join("Trove"));
    fs::create_dir(&public).unwrap();
    fs::create_dir(&root).unwrap();
    let place = json!(identity(&root).unwrap());
    let start = |home: &str| Some(E::start_for_everyone(&dir.0.join(home), &public).unwrap().unwrap());
    let mut c = Computer { engine: start("home"), dir: dir.clone(), folder: w.folder.clone() };
    let link = async || {
        let v = w.admin.post(&format!("/api/v1/keys/{id}/deploy-link"), json!({})).await;
        v["link"].as_str().unwrap().replace("nas.test", "127.0.0.1")
    };
    let right = |l: &str| l.replace(":9443", &format!(":{}", w.addr.port()));
    let after = |l: &str, days: Value| json!({"do": "manage", "link": l, "root": root, "place": place, "free_after": days});
    let order = |l: &str| after(l, json!(30));
    let days = |c: &Computer| -> Vec<Value> {
        c.status()["folders"].as_array().unwrap().iter().map(|f| f["free_after"].clone()).collect()
    };
    let live = async || {
        let all = w.admin.get("/api/v1/devices").await["items"].as_array().unwrap().clone();
        all.iter().filter(|d| d["kind"] == "sync" && d["revoked_at"].is_null()).count()
    };

    // Whoever is not at the server yet waits. Nothing listens at this port.
    let l = link().await;
    let s = c.ask(order(&right(&l).replace(&format!(":{}", w.addr.port()), ":1"))).await;
    assert_eq!((&s["managed"], &s["server"]), (&json!(true), &Value::Null));
    // A link that the server does not know is an error, and changes nothing.
    let old = right(&l);
    let l = right(&link().await);
    assert_eq!(c.try_ask(order(&old)).await.unwrap_err().0, "unauthorized");
    c.ask(order(&l)).await;
    let files = c.dir.0.join("Trove").join("Files");
    let arrives = async |c: &Computer, p: PathBuf, data: &[u8]| has(&p, data, || c.status()).await;
    let name = c.status()["available"][0]["name"].as_str().map(String::from);
    arrives(&c, root.join(name.unwrap_or("Files".into())).join("a.txt"), b"there").await;
    fs::write(files.join("b.txt"), "here").unwrap();
    arrives(&c, w.files().join("b.txt"), b"here").await;
    let config = fs::read_to_string(dir.0.join("home/config.json")).unwrap();
    assert!(!config.contains("tre_"), "the code stays on the computer: {config}");

    // Installing it again changes nothing. A new link connects it again, and the server lists it once.
    c.ask(order(&l)).await;
    assert_eq!(live().await, 1);
    let l = right(&link().await);
    c.ask(order(&l)).await;
    assert_eq!(live().await, 1);
    c.settled().await;

    // A folder that the key gets later comes by itself, and cannot be stopped here.
    let more = w.admin.post("/api/v1/folders", json!({"name": "Policies"})).await;
    let more = more["folder_id"].as_str().unwrap().to_string();
    w.admin.put(&format!("/api/v1/folders/{more}/access/{id}"), json!({"role": "viewer"})).await;
    until("the new folder is here", || root.join("Policies/.trove/root").exists()).await;
    let stop = json!({"do": "remove_folder", "folder_id": more});
    assert_eq!(c.try_ask(stop).await.unwrap_err().0, "managed");
    // Nor can anything else be changed here, not by an administrator either, and nobody hides a problem.
    let f = c.status()["folders"][0]["folder_id"].clone();
    for what in [
        json!({"do": "pause"}),
        json!({"do": "free_after", "folder_id": f, "free_after": 0}),
        json!({"do": "address", "address": "elsewhere:1"}),
        json!({"do": "pair", "link": l}),
        json!({"do": "key", "key": "trv_x"}),
        json!({"do": "set", "name": "storage_sense", "on": false}),
        json!({"do": "add_folder", "folder_id": more, "path": root.join("Mine")}),
        json!({"do": "locate", "folder_id": f, "path": root}),
        json!({"do": "ignore", "folder_id": f}),
        json!({"do": "answer", "folder_id": f, "hold_id": "x", "allow": true}),
        json!({"do": "something new"}),
    ] {
        assert_eq!(c.try_ask(what.clone()).await.unwrap_err().0, "managed", "{what}");
        let e = c.engine.as_ref().unwrap();
        let code = e.handle_anyone(&what).unwrap_err().0;
        assert!(code == "managed" || code == "forbidden", "{what}: {code}");
    }
    c.ask(json!({"do": "sync"})).await;
    // Files leave after as many days as the link says, and a new link changes it for every folder.
    assert_eq!(days(&c), [30, 30]);
    c.ask(after(&l, json!(7))).await;
    assert_eq!(days(&c), [7, 7]);
    c.ask(after(&l, Value::Null)).await;
    assert_eq!(days(&c), [Value::Null, Value::Null]);
    // What was changed by hand before this was locked does not stay.
    c.settled().await;
    c.stop().await;
    let config = dir.0.join("home/config.json");
    let mut v: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    (v["paused_until"], v["settings"]["storage_sense"]) = (json!(i64::MAX), json!(false));
    v["folders"][0]["everyone"]["free_after"] = json!(365);
    fs::write(&config, v.to_string()).unwrap();
    c.engine = start("home");
    assert_eq!(days(&c), [Value::Null, Value::Null]);
    let s = c.status();
    assert_eq!((&s["paused"], &s["settings"]["storage_sense"]), (&json!(false), &json!(true)));

    // Removed and installed again, it goes on with the same directories. It can only tell the server while connected.
    c.settled().await;
    c.ask(json!({"do": "disconnect"})).await;
    assert!(!files.join(".trove/root").exists() && c.status()["managed"] == false);
    assert_eq!(live().await, 0);
    c.stop().await;
    fs::write(files.join("meanwhile.txt"), "still counts").unwrap();
    c.engine = start("again");
    c.ask(order(&l)).await;
    arrives(&c, w.files().join("meanwhile.txt"), b"still counts").await;
    assert_eq!(names(&root), ["Files", "Policies"]);
    c.stop().await;
}

/// The server's disk damages files while no computer is there, and while one is (docs/storage.md §6).
#[tokio::test(flavor = "multi_thread")]
async fn a_good_copy_repairs_the_server() {
    use std::os::unix::fs::{FileExt, MetadataExt};
    let w = World::new().await;
    let mut a = Computer::new(&w, &w.admin.token.clone()).await;
    let all = [("small.txt", body(5000, 1)), ("film.mov", body(9_000_000, 2)), ("edited.txt", body(6000, 3))];
    for (n, data) in &all {
        fs::write(a.at(n), data).unwrap();
        has(&w.files().join(n), data, || a.status()).await;
    }
    a.settled().await;
    // The disk changes a byte. The file system does not notice, so its recorded times are set to match.
    let damage = |n: &str| {
        let file = w.files().join(n);
        fs::OpenOptions::new().write(true).open(&file).unwrap().write_all_at(b"X", 100).unwrap();
        let m = fs::metadata(&file).unwrap();
        let times = [m.mtime() * 1_000_000_000 + m.mtime_nsec(), m.ctime() * 1_000_000_000 + m.ctime_nsec()];
        let sql = "UPDATE library SET mtime_ns=?1, change_ns=?2, verified_at=1 WHERE name=?3";
        assert_eq!(w.db().execute(sql, (times[0], times[1], n)).unwrap(), 1);
    };
    let damaged = || {
        let q = "SELECT count(*) FROM library WHERE damaged=1";
        w.db().query_row(q, [], |r| r.get::<_, i64>(0)).unwrap()
    };
    let verify = || {
        let app = w.app().clone();
        std::thread::spawn(move || trove_server::library::verify(&app));
    };

    // Nobody hears about it at first.
    a.stop().await;
    damage("film.mov");
    damage("edited.txt");
    verify();
    until("the damage is noticed", || damaged() == 2).await;
    // What was edited here since is no good copy of what the server had.
    fs::write(a.at("edited.txt"), "a newer version").unwrap();
    a.start();
    has(&w.files().join("film.mov"), &all[1].1, || a.status()).await;
    has(&w.files().join("edited.txt"), b"a newer version", || a.status()).await;
    until("nothing is damaged", || damaged() == 0).await;
    a.settled().await;

    // The computer is there and hears about it. It is the same file that was repaired before.
    damage("film.mov");
    damage("small.txt");
    // Verification looks for the files that were read the longest ago every few minutes.
    verify();
    has(&w.files().join("film.mov"), &all[1].1, || a.status()).await;
    has(&w.files().join("small.txt"), &all[0].1, || a.status()).await;
    until("nothing is damaged", || damaged() == 0).await;
    a.settled().await;
    a.feels("ok").await;
    assert_eq!(names(&a.at("")), ["edited.txt", "film.mov", "small.txt"]);
}

/// Changes what is in a file without a trace: the engine remembers the file as it is afterwards. On a real
/// disk, damage leaves size and times as they were, which no program can do.
fn damage(c: &Computer, path: &str, data: &[u8]) {
    use trove_engine::fs::Fs;
    fs::write(c.at(path), data).unwrap();
    let m = trove_engine::realfs::RealFs::open(&c.at("")).unwrap().stat(path).unwrap().unwrap();
    let n = state(c)
        .execute(
            "UPDATE base SET mtime_ns=?2, change_ns=?3 WHERE name=?1",
            rusqlite::params![path, m.stat.mtime_ns, m.stat.change_ns],
        )
        .unwrap();
    assert_eq!(n, 1);
}
fn state(c: &Computer) -> rusqlite::Connection {
    let db = c.dir.0.join("home/folders").join(format!("{}.db", c.folder));
    let db = rusqlite::Connection::open(db).unwrap();
    db.busy_timeout(std::time::Duration::from_secs(10)).unwrap();
    db
}
async fn checked(c: &Computer, after: i64) -> Value {
    let last = || c.status()["folders"][0]["check"]["last"].clone();
    until("it was checked", || last()["ended"].as_i64().is_some_and(|t| t > after)).await;
    last()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_check_finds_damage() {
    let w = World::new().await;
    let mut a = Computer::new(&w, &w.admin.token.clone()).await;
    let names = ["good.bin", "theirs.bin", "mine.bin", "empty"];
    for (i, n) in names.iter().enumerate() {
        fs::write(a.at(n), if *n == "empty" { vec![] } else { body(200_000, i as u8) }).unwrap();
        has(&w.files().join(n), &fs::read(a.at(n)).unwrap(), || a.status()).await;
    }
    a.settled().await;
    a.ask(json!({"do": "check"})).await;
    let r = checked(&a, 0).await;
    assert_eq!((&r["files"], &r["bytes"], &r["damaged"]), (&json!(4), &json!(600_000), &json!(0)));
    assert_eq!((&r["fixed"], &r["waiting"], &r["by_hand"]), (&json!(0), &json!(0), &json!(true)));

    fs::write(a.at("newer.bin"), body(200_000, 5)).unwrap();
    has(&w.files().join("newer.bin"), &body(200_000, 5), || a.status()).await;
    a.settled().await;
    // The disk alters three files. A look at sizes and times finds nothing.
    a.stop().await;
    damage(&a, "theirs.bin", &body(200_000, 11));
    damage(&a, "mine.bin", &body(200_000, 12));
    damage(&a, "newer.bin", &body(200_000, 13));
    a.start();
    a.settled().await;
    a.ask(json!({"do": "sync"})).await;
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    a.settled().await;
    assert_eq!(a.status()["health"]["state"], "ok");
    a.ask(json!({"do": "check"})).await;
    let r = checked(&a, r["ended"].as_i64().unwrap()).await;
    assert_eq!((&r["files"], &r["damaged"]), (&json!(2), &json!(3)));
    let p = a.status()["health"]["problems"].clone();
    assert_eq!(p[0]["title"], "3 files may be damaged on this computer");
    // Nobody else gets the damage, and it is still known after a restart.
    a.stop().await;
    a.start();
    a.settled().await;
    until("it is still shown", || a.status()["health"]["problems"][0]["count"] == 3).await;
    assert_eq!(fs::read(w.files().join("theirs.bin")).unwrap(), body(200_000, 1));

    // Something about a file changes, and nothing in it. That sends no damage either.
    fs::set_permissions(a.at("mine.bin"), std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    // Somebody else changes one of them, which settles it.
    fs::write(w.files().join("newer.bin"), "newer").unwrap();
    a.has("newer.bin", b"newer").await;
    until("only two are left", || a.status()["health"]["problems"][0]["count"] == 2).await;
    assert_eq!(fs::read(w.files().join("mine.bin")).unwrap(), body(200_000, 2));

    let mend = |p: &str, theirs| json!({"do": "mend", "folder_id": w.folder, "path": p, "theirs": theirs});
    a.ask(mend("theirs.bin", true)).await;
    a.has("theirs.bin", &body(200_000, 1)).await;
    a.settled().await;
    // The odd one is kept for a while.
    let kept: Vec<_> = fs::read_dir(a.at(".trove/kept")).unwrap().map(|e| e.unwrap().path()).collect();
    let mut kept: Vec<_> = kept.iter().map(|p| fs::read(p).unwrap()).collect();
    // The server may have seen the newer one while it was still empty, which is kept too then.
    kept.retain(|k| !k.is_empty());
    kept.sort_by_key(|k| *k != body(200_000, 11));
    assert!(kept == [body(200_000, 11), body(200_000, 13)]);
    // It cannot be sent now, and that is still known after a restart. Root may write to it all the same.
    let mode =
        |m| fs::set_permissions(a.at("mine.bin"), std::os::unix::fs::PermissionsExt::from_mode(m)).unwrap();
    mode(0o400);
    let refused = a.try_ask(mend("mine.bin", false)).await.is_err();
    mode(0o600);
    if refused {
        a.stop().await;
        a.start();
        a.settled().await;
        until("it is still shown", || a.status()["health"]["problems"][0]["count"] == 1).await;
        a.ask(mend("mine.bin", false)).await;
    }
    has(&w.files().join("mine.bin"), &body(200_000, 12), || a.status()).await;
    a.settled().await;
    until("all is well", || a.status()["health"]["state"] == "ok").await;
    assert!(a.try_ask(mend("mine.bin", true)).await.is_err());
    assert_eq!(fs::read_dir(w.files()).unwrap().flatten().filter(|e| e.path().is_file()).count(), 5);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_check_puts_mistaken_beliefs_right() {
    let w = World::new().await;
    let mut a = Computer::new(&w, &w.admin.token.clone()).await;
    for n in ["one.txt", "two.txt", "three.txt"] {
        fs::write(w.files().join(n), n).unwrap();
        a.has(n, n.as_bytes()).await;
    }
    a.settled().await;
    // By some mistake, this computer never heard of one file, takes another one for settled, and has the wrong
    // name for the third.
    a.stop().await;
    let db = state(&a);
    db.execute_batch(
        "DELETE FROM remote WHERE name='one.txt'; DELETE FROM base WHERE name IN ('one.txt', 'two.txt');
         UPDATE remote SET name='wrong.txt' WHERE name='three.txt';",
    )
    .unwrap();
    drop(db);
    fs::remove_file(a.at("one.txt")).unwrap();
    fs::remove_file(a.at("two.txt")).unwrap();
    a.start();
    a.settled().await;
    assert!(!a.at("one.txt").exists() && !a.at("two.txt").exists());
    a.ask(json!({"do": "check"})).await;
    let r = checked(&a, 0).await;
    assert_eq!(r["fixed"], 3, "{r}");
    a.has("one.txt", b"one.txt").await;
    a.has("two.txt", b"two.txt").await;
    a.settled().await;
    let after = r["ended"].as_i64().unwrap();
    a.ask(json!({"do": "check"})).await;
    let r = checked(&a, after).await;
    assert_eq!((&r["fixed"], &r["files"]), (&json!(0), &json!(3)), "{r}");
    assert!(a.at("three.txt").exists() && !a.at("wrong.txt").exists());
    assert!(w.files().join("one.txt").exists() && w.files().join("two.txt").exists());

    // Nothing can be freed where every file has to be here, and nothing can be checked without a server.
    assert_eq!(a.ask(json!({"do": "space"})).await["unused"][2]["files"], 0);
    assert_eq!(a.ask(json!({"do": "free_up", "unused_days": 0})).await["files"], 0);
    assert!(a.try_ask(json!({"do": "free_up"})).await.is_err());
    a.ask(json!({"do": "pause"})).await;
    assert_eq!(a.try_ask(json!({"do": "check"})).await.unwrap_err().0, "paused");
}

#[tokio::test(flavor = "multi_thread")]
async fn older_versions() {
    let w = World::new().await;
    let secret = w.key("Sam's laptop", "editor").await.token;
    let a = Computer::new(&w, &secret).await;
    fs::create_dir_all(a.at("Work")).unwrap();
    let (first, second) = (body(5_000_000, 1), body(10, 2));
    fs::write(a.at("Work/plan.docx"), &first).unwrap();
    let there = w.files().join("Work/plan.docx");
    has(&there, &first, || a.status()).await;
    a.settled().await;
    fs::write(a.at("Work/plan.docx"), &second).unwrap();
    has(&there, &second, || a.status()).await;
    a.settled().await;

    let path = a.at("Work/plan.docx");
    let v = a.ask(json!({"do": "versions", "path": path})).await;
    assert_eq!(
        (&v["path"], &v["may_restore"], &v["unsent"]),
        (&json!("Work/plan.docx"), &json!(true), &json!(false))
    );
    assert_eq!((&v["current"]["number"], v["items"].as_array().unwrap().len()), (&json!(2), 1));
    let old = v["items"][0]["version_id"].clone();

    // A copy to look at, twice, and nothing else changes.
    for _ in 0..2 {
        let c = a.ask(json!({"do": "copy_version", "path": path, "version_id": old})).await;
        let c = Path::new(c["path"].as_str().unwrap());
        assert_eq!(c.file_name().unwrap(), "plan (version 1).docx");
        assert_eq!(fs::read(c).unwrap(), first);
    }
    assert_eq!(fs::read(&path).unwrap(), second);

    a.ask(json!({"do": "restore_version", "path": path, "version_id": old})).await;
    a.has("Work/plan.docx", &first).await;
    a.settled().await;
    let v = a.ask(json!({"do": "versions", "path": path})).await;
    assert_eq!((&v["current"]["number"], &v["current"]["restored_from"]), (&json!(3), &json!(1)));

    // What the server has not got yet would be lost.
    a.ask(json!({"do": "pause"})).await;
    fs::write(&path, "unsent").unwrap();
    let no = a.try_ask(json!({"do": "restore_version", "path": path, "version_id": old})).await;
    assert_eq!(no.unwrap_err().0, "unsent");
    fs::write(a.at("new.txt"), "new").unwrap();
    for (p, code) in [
        (a.at("new.txt"), "not_sent"),
        (a.at("Work"), "invalid"),
        (a.dir.0.join("home/config.json"), "not_here"),
    ] {
        assert_eq!(a.try_ask(json!({"do": "versions", "path": p})).await.unwrap_err().0, code);
    }

    // Who may only look cannot bring anything back.
    let secret = w.key("Guest", "viewer").await.token;
    let b = Computer::new(&w, &secret).await;
    b.has("Work/plan.docx", &first).await;
    b.settled().await;
    let v = b.ask(json!({"do": "versions", "path": b.at("Work/plan.docx")})).await;
    assert_eq!(v["may_restore"], false);
    let no =
        b.try_ask(json!({"do": "restore_version", "path": b.at("Work/plan.docx"), "version_id": old})).await;
    assert_eq!(no.unwrap_err().0, "forbidden");
}
