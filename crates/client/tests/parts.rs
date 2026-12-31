//! Places on a computer that stand for one directory of a folder on the server, such as the Desktop of
//! several computers (docs/client.md §5).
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
use trove_client::{config::Config, engine::Engine};

struct Computer {
    engine: Option<Arc<Engine>>,
    dir: Dir,
    folder: String,
}

impl Computer {
    async fn new(w: &World, secret: &str) -> Computer {
        let dir = Dir::new();
        let engine = Engine::start(&dir.0.join("home")).unwrap();
        let c = Computer { engine, dir, folder: w.folder.clone() };
        let v = w.admin.with(secret).post("/api/v1/handoff", json!({"kind": "sync"})).await;
        let link = v["link"].as_str().unwrap();
        let link = link.replace("nas.test", "127.0.0.1").replace(":9443", &format!(":{}", w.addr.port()));
        c.ask(json!({"do": "pair", "link": link, "name": "Laptop"})).await;
        c
    }
    fn at(&self, p: &str) -> PathBuf {
        self.dir.0.join(p)
    }
    async fn try_ask(&self, v: Value) -> Result<Value, (&'static str, String)> {
        let e = self.engine.clone().unwrap();
        tokio::task::spawn_blocking(move || e.handle(&v)).await.unwrap()
    }
    async fn ask(&self, v: Value) -> Value {
        self.try_ask(v.clone()).await.unwrap_or_else(|e| panic!("{v}: {e:?}"))
    }
    /// Has a directory here stand for one on the server, and returns what the engine calls it.
    async fn map(&self, here: &str, there: &str) -> String {
        let s = self.ask(self.mapping(here, there)).await;
        s["folders"].as_array().unwrap().last().unwrap()["folder_id"].as_str().unwrap().into()
    }
    fn mapping(&self, here: &str, there: &str) -> Value {
        json!({"do": "add_folder", "folder_id": self.folder, "path": self.at(here), "into": {"path": there}})
    }
    fn status(&self) -> Value {
        self.engine.as_ref().unwrap().handle(&json!({"do": "status"})).unwrap()
    }
    async fn restart(&mut self) {
        let e = self.engine.take().unwrap();
        tokio::task::spawn_blocking(move || e.stop()).await.unwrap();
        self.engine = Engine::start(&self.dir.0.join("home")).unwrap();
    }
    async fn settled(&self) {
        let mut n = 0;
        for _ in 0..600 {
            let s = self.status();
            n = if s["folders"].as_array().unwrap().iter().all(|f| f["state"] == "ok") { n + 1 } else { 0 };
            if n > 6 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("not in step: {:#}", self.status());
    }
}

async fn has(p: &Path, data: &str, status: impl Fn() -> Value) {
    for _ in 0..600 {
        if fs::read(p).is_ok_and(|d| d == data.as_bytes()) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("{} is not {data}: {:#}", p.display(), status());
}

fn write(p: PathBuf, data: &str) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, data).unwrap();
}

/// Two computers with different names for the same Desktop and Documents, and files in all places before.
#[tokio::test(flavor = "multi_thread")]
async fn one_desktop_on_two_computers() {
    let w = World::new().await;
    write(w.files().join("Home/Desktop/there.txt"), "there");
    write(w.files().join("Home/Desktop/both.txt"), "server");
    write(w.files().join("other/private.txt"), "not for this");
    write(w.files().join("root.txt"), "nor this");
    let secret = w.key("Sam", "editor").await.token;
    let (mut a, b) = (Computer::new(&w, &secret).await, Computer::new(&w, &secret).await);
    write(a.at("Desktop/a.txt"), "a");
    write(a.at("Desktop/both.txt"), "laptop");
    write(b.at("Schreibtisch/b/c.txt"), "b");
    let desk = a.map("Desktop", "Home/Desktop").await;
    a.map("Documents", "/Home/Documents/").await;
    b.map("Schreibtisch", "Home/Desktop").await;
    b.map("Docs", "Home/Documents").await;
    assert_eq!(a.status()["folders"][0]["name"], "Files/Home/Desktop");
    for c in [a.at("Desktop"), b.at("Schreibtisch"), w.files().join("Home/Desktop")] {
        has(&c.join("there.txt"), "there", || b.status()).await;
        has(&c.join("a.txt"), "a", || a.status()).await;
        has(&c.join("b/c.txt"), "b", || b.status()).await;
        // Both versions are kept, everywhere.
        let two = || {
            let read = |n: &str| fs::read_to_string(c.join(n)).unwrap_or_default();
            let mut all = [read("both.txt"), read("both (conflict copy).txt")];
            all.sort();
            all == ["laptop", "server"]
        };
        until("both versions are there", two).await;
        assert!(!c.join("private.txt").exists() && !c.join("root.txt").exists() && !c.join("other").exists());
    }
    // A file in there has older versions like any other.
    write(a.at("Desktop/a.txt"), "a, but better");
    has(&w.files().join("Home/Desktop/a.txt"), "a, but better", || a.status()).await;
    a.settled().await;
    let path = a.at("Desktop/a.txt");
    let v = a.ask(json!({"do": "versions", "path": path})).await;
    assert_eq!((&v["folder"], &v["path"]), (&json!("Files/Home/Desktop"), &json!("a.txt")));
    let old = &v["items"][0]["version_id"];
    a.ask(json!({"do": "restore_version", "path": path, "version_id": old})).await;
    has(&path, "a", || a.status()).await;
    // Many changes in both at once, which are one folder to the server.
    for i in 0..30 {
        write(a.at(&format!("Desktop/n{i}")), "desk");
        write(a.at(&format!("Documents/deep/n{i}")), "docs");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    for i in 0..30 {
        has(&b.at(&format!("Schreibtisch/n{i}")), "desk", || b.status()).await;
        has(&b.at(&format!("Docs/deep/n{i}")), "docs", || b.status()).await;
    }
    fs::rename(b.at("Docs/deep"), b.at("Docs/flat")).unwrap();
    has(&a.at("Documents/flat/n7"), "docs", || a.status()).await;
    until("the old name is gone", || !a.at("Documents/deep").exists()).await;
    // From one to the other, over their borders.
    fs::rename(b.at("Docs/flat"), b.at("Schreibtisch/flat")).unwrap();
    has(&a.at("Desktop/flat/n7"), "docs", || a.status()).await;
    until("it is not in the old place", || !a.at("Documents/flat").exists()).await;
    a.settled().await;
    b.settled().await;

    // After a restart it goes on, and a file deleted meanwhile is deleted.
    let e = a.engine.take().unwrap();
    tokio::task::spawn_blocking(move || e.stop()).await.unwrap();
    fs::remove_file(a.at("Desktop/a.txt")).unwrap();
    a.engine = Engine::start(&a.dir.0.join("home")).unwrap();
    until("it is deleted there too", || !b.at("Schreibtisch/a.txt").exists()).await;
    assert_eq!(fs::read(w.files().join("root.txt")).unwrap(), b"nor this");
    a.settled().await;

    // Moved and renamed on the server, it is still the same one. That is what the window shows then.
    fs::rename(w.files().join("Home/Desktop"), w.files().join("Desk")).unwrap();
    until("the new name shows", || a.status()["folders"][0]["name"] == "Files/Desk").await;
    write(a.at("Desktop/later.txt"), "later");
    has(&w.files().join("Desk/later.txt"), "later", || a.status()).await;
    has(&b.at("Schreibtisch/later.txt"), "later", || b.status()).await;

    // The same place twice makes no sense. Neither does one place for two.
    let twice = a.try_ask(a.mapping("Elsewhere", "Desk")).await;
    assert!(twice.unwrap_err().1.contains("on this computer already"));
    assert_eq!(a.try_ask(a.mapping("Desktop", "New")).await.unwrap_err().0, "place");

    // Its files stay when it is not synced any more.
    a.ask(json!({"do": "remove_folder", "folder_id": desk})).await;
    a.settled().await;
    assert_eq!(fs::read(a.at("Desktop/later.txt")).unwrap(), b"later");
    assert!(w.files().join("Desk/later.txt").exists());
}

/// A place of its own for a directory of a folder that is on this computer too: it moves over there, and
/// nothing is deleted on the way.
#[tokio::test(flavor = "multi_thread")]
async fn beside_the_whole_folder() {
    let w = World::new().await;
    write(w.files().join("Desktop/x.txt"), "x");
    write(w.files().join("Work/y.txt"), "y");
    let a = Computer::new(&w, &w.admin.token).await;
    let b = Computer::new(&w, &w.admin.token).await;
    for c in [&a, &b] {
        c.ask(json!({"do": "add_folder", "folder_id": w.folder, "path": c.at("Files")})).await;
        has(&c.at("Files/Desktop/x.txt"), "x", || c.status()).await;
        c.settled().await;
    }
    write(a.at("Files/Desktop/last.txt"), "last");
    let part = a.map("Desktop", "Desktop").await;
    has(&a.at("Desktop/x.txt"), "x", || a.status()).await;
    has(&a.at("Desktop/last.txt"), "last", || a.status()).await;
    until("it is not there twice", || !a.at("Files/Desktop").exists()).await;
    a.settled().await;
    for p in [b.at("Files/Desktop/x.txt"), w.files().join("Desktop/x.txt"), b.at("Files/Desktop/last.txt")] {
        assert!(p.exists(), "{p:?}");
    }
    // The list of subfolders says where it is, and cannot bring it back while it is there.
    let subs = |c: &Computer, id: &str| {
        c.engine.as_ref().unwrap().handle(&json!({"do": "subfolders", "folder_id": id})).unwrap()["subfolders"]
            .clone()
    };
    let all = subs(&a, &w.folder);
    assert_eq!((&all[0]["sync"], &all[0]["place"]), (&json!(false), &json!(a.at("Desktop"))));
    a.ask(json!({"do": "choose_subfolders", "folder_id": w.folder, "sync": [all[0]["id"]]})).await;
    assert_eq!(subs(&a, &w.folder)[0]["sync"], false);

    // Moved into the part on another computer, a file goes from one place to the other here.
    fs::rename(b.at("Files/Work"), b.at("Files/Desktop/Work")).unwrap();
    has(&a.at("Desktop/Work/y.txt"), "y", || a.status()).await;
    until("it has left the old place", || !a.at("Files/Work").exists()).await;
    fs::rename(b.at("Files/Desktop/Work"), b.at("Files/Work")).unwrap();
    has(&a.at("Files/Work/y.txt"), "y", || a.status()).await;
    until("it has left the new place", || !a.at("Desktop/Work").exists()).await;

    // The server has one status for both, with paths as it knows them.
    std::os::unix::fs::symlink("nowhere", a.at("Desktop/link")).unwrap();
    let mut told = Value::Null;
    for _ in 0..400 {
        told = w.admin.get("/api/v1/devices").await;
        if told.to_string().contains("\"/Desktop/link\"") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(told.to_string().contains("\"/Desktop/link\""), "{told:#}");
    fs::remove_file(a.at("Desktop/link")).unwrap();

    // The subfolders of the part itself.
    fs::create_dir(b.at("Files/Desktop/big")).unwrap();
    write(b.at("Files/Desktop/big/1"), "1");
    has(&a.at("Desktop/big/1"), "1", || a.status()).await;
    let big = subs(&a, &part)[0].clone();
    assert_eq!(big["name"], "big");
    a.ask(json!({"do": "choose_subfolders", "folder_id": part, "leave_out": [big["id"]]})).await;
    until("it is off this computer", || !a.at("Desktop/big").exists()).await;
    a.settled().await;
    assert!(b.at("Files/Desktop/big/1").exists());

    let list = a.ask(json!({"do": "browse", "folder_id": w.folder})).await["directories"].clone();
    assert_eq!((&list[0]["name"], &list[0]["here"]), (&json!("Desktop"), &json!(a.at("Desktop"))));
    assert_eq!((&list[1]["name"], &list[1]["here"]), (&json!("Work"), &Value::Null));
    let list = a.ask(json!({"do": "browse", "folder_id": w.folder, "parent": list[0]["id"]})).await;
    assert_eq!(list["directories"][0]["path"], "/Desktop/big");
}

/// Somebody deletes the directory on the server. The Desktop does not become empty by that.
#[tokio::test(flavor = "multi_thread")]
async fn deleted_on_the_server() {
    let w = World::new().await;
    write(w.files().join("Home/Desktop/x.txt"), "x");
    let mut a = Computer::new(&w, &w.admin.token).await;
    let part = a.map("Desktop", "Home/Desktop").await;
    has(&a.at("Desktop/x.txt"), "x", || a.status()).await;
    a.settled().await;
    // A check-up only counts what belongs here, and finds nothing wrong with the rest.
    write(w.files().join("Home/other.txt"), "not here");
    let last = |c: &Computer| c.status()["folders"][0]["check"]["last"].clone();
    let checked = async |c: &Computer, after: i64| {
        c.ask(json!({"do": "check"})).await;
        until("it was checked", || last(c)["ended"].as_i64().is_some_and(|t| t > after)).await;
        let r = last(c);
        assert_eq!((&r["fixed"], &r["damaged"], &r["waiting"]), (&json!(0), &json!(0), &json!(0)), "{r}");
        (r["ended"].as_i64().unwrap(), r["files"].clone())
    };
    let (first, files) = checked(&a, 0).await;
    assert_eq!(files, 1);
    let home = Config::load(&a.dir.0.join("home")).unwrap();
    let id = home.folders[0].top.as_ref().unwrap().id.clone();
    w.admin.delete(&format!("/api/v1/folders/{}/entries/{id}?recursive=true", w.folder)).await;
    let gone = |c: &Computer| {
        c.status()["health"]["problems"][0]["title"] == "Files/Home/Desktop was deleted on the server"
    };
    until("the computer says so", || gone(&a)).await;
    // What happens meanwhile waits, also over a restart, and does not bring it back by itself.
    write(a.at("Desktop/new.txt"), "new");
    a.restart().await;
    until("it still says so", || gone(&a)).await;
    a.ask(json!({"do": "check"})).await;
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    assert_eq!(fs::read(a.at("Desktop/x.txt")).unwrap(), b"x");
    let check = a.status()["folders"][0]["check"].clone();
    assert_eq!((&check["running"], &check["last"]["ended"]), (&Value::Null, &json!(first)));
    assert!(!w.files().join("Home/Desktop").exists());
    let button = a.status()["health"]["problems"][0]["actions"][0]["ask"].clone();
    assert_eq!(button, json!({"do": "put_back", "folder_id": part}));
    a.ask(button).await;
    has(&w.files().join("Home/Desktop/new.txt"), "new", || a.status()).await;
    has(&w.files().join("Home/Desktop/x.txt"), "x", || a.status()).await;
    a.settled().await;
    assert_eq!(checked(&a, first).await.1, 2);
}
