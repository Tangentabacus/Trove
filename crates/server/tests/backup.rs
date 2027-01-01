//! The backup to a second place, and bringing a server back from it.
#![cfg(unix)]

mod common;

use common::{Client, Dir, World, settings, until};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
use trove_server::{backup::Report, machine::Machine, server};

fn body(n: usize, seed: u8) -> Vec<u8> {
    let mut v = vec![0; n];
    blake3::Hasher::new().update(&[seed]).finalize_xof().fill(&mut v);
    v
}

async fn put(w: &World, path: &str, data: impl Into<bytes::Bytes>) {
    let old = w.admin.get(&w.at("/entries?recursive=true")).await;
    let old = old["items"].as_array().unwrap().iter().find(|e| e["path"] == path).cloned();
    let base =
        old.map_or(String::new(), |e| format!("&base_content={}", e["content_hash"].as_str().unwrap()));
    let path = path.replace(' ', "%20").replace(':', "%3A");
    let a = w.admin.raw("PUT", &w.at(&format!("/files?path={path}{base}")), &[], data).await;
    assert_eq!(a.status, 200, "{:?}", a.body);
}

fn report(w: &World) -> Report {
    w.app().db.read(trove_server::backup::report).unwrap()
}

/// Runs a backup and its check.
async fn back_up(w: &World) -> Report {
    // Everything has to be on the server's disk before.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let before = report(w).finished_at;
    w.admin.post("/api/v1/backup/run", json!({})).await;
    until("the backup is done", || {
        let r = report(w);
        r.finished_at > before && w.app().backup.progress.lock().unwrap().is_none()
    })
    .await;
    report(w)
}

fn tree(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in fs::read_dir(d).into_iter().flatten().flatten() {
            if e.file_name() == ".trove" {
            } else if e.path().is_dir() {
                todo.push(e.path());
            } else {
                let name = e.path().strip_prefix(dir).unwrap().to_str().unwrap().to_string();
                out.push((name, fs::read(e.path()).unwrap()));
            }
        }
    }
    out.sort();
    out
}

fn second(w: &World) -> PathBuf {
    w.dir.0.join("second/trove-backup")
}

/// A server with a backup set up and its first run done.
async fn with_backup() -> World {
    let w = with_files().await;
    set_up(&w, target(&w)).await;
    w
}

async fn set_up(w: &World, to: Value) {
    let v = w.admin.call("PUT", "/api/v1/backup", to).await;
    assert_eq!(v.status, 200, "{:?}", v.body);
    until("the first backup is done", || {
        report(w).check.is_some() && w.app().backup.progress.lock().unwrap().is_none()
    })
    .await;
}

async fn with_files() -> World {
    let mut w = World::bare().await;
    fs::create_dir(w.dir.0.join("second")).unwrap();
    w.server.take().unwrap().stop().await;
    let s = server::start(&settings(&w.dir.0), Machine::look()).unwrap();
    w.admin = Client::new(&s, "");
    w.addr = s.addr;
    w.server = Some(s);
    let v = w
        .admin
        .post("/api/v1/setup", json!({"code": "TEST CODE", "label": "Sam", "address": "nas.test"}))
        .await;
    w.admin.token = v["secret"].as_str().unwrap().into();
    w.folder = v["access"][0]["folder_id"].as_str().unwrap().into();
    w.without_super_admin();
    w.ready(&w.folder.clone()).await;
    put(&w, "/Taxes/2026.pdf", "taxes").await;
    put(&w, "/a:b?.txt", "odd name").await;
    put(&w, "/film.bin", body(9_000_000, 1)).await;
    put(&w, "/empty", "").await;
    w.admin.post(&w.at("/entries"), json!({"path": "/Nothing in it"})).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    w
}

fn kinds(status: &Value) -> Vec<&str> {
    status["problems"].as_array().unwrap().iter().map(|p| p["kind"].as_str().unwrap()).collect()
}

fn target(w: &World) -> Value {
    json!({"kind": "directory", "path": w.dir.0.join("second")})
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ordinary_copy() {
    let w = with_backup().await;
    let r = report(&w);
    assert_eq!((r.files, r.copied, r.left_out, r.error.clone()), (4, 4, 0, None), "{r:?}");
    let c = r.check.unwrap();
    assert_eq!((c.files, c.damaged), (4, 0));
    let files = second(&w).join("Files/Files");
    assert_eq!(fs::read(files.join("Taxes/2026.pdf")).unwrap(), b"taxes");
    assert_eq!(fs::read(files.join("film.bin")).unwrap(), body(9_000_000, 1));
    let odd = tree(&files).into_iter().find(|f| f.1 == b"odd name").unwrap().0;
    assert!(odd.starts_with("a-b-~") && odd.ends_with(".txt"), "{odd}");

    // Nothing new is nothing to do.
    assert_eq!(back_up(&w).await.copied, 0);

    // What is replaced or deleted is kept aside, and what moved is not copied again.
    put(&w, "/Taxes/2026.pdf", "taxes, corrected").await;
    let id = |l: &Value, p: &str| {
        l["items"].as_array().unwrap().iter().find(|e| e["path"] == p).unwrap()["entry_id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let l = w.admin.get(&w.at("/entries?recursive=true")).await;
    w.admin.patch(&w.at(&format!("/entries/{}", id(&l, "/film.bin"))), json!({"name": "movie.bin"})).await;
    w.admin.delete(&w.at(&format!("/entries/{}", id(&l, "/empty")))).await;
    let r = back_up(&w).await;
    assert_eq!((r.copied, r.files), (1, 3), "{r:?}");
    assert_eq!(fs::read(files.join("Taxes/2026.pdf")).unwrap(), b"taxes, corrected");
    assert!(
        files.join("movie.bin").exists() && !files.join("film.bin").exists() && !files.join("empty").exists()
    );
    let older: Vec<String> =
        tree(&second(&w).join("Older")).into_iter().map(|f| f.0[18..].to_string()).collect();
    assert_eq!(older, ["Files/Taxes/2026.pdf", "Files/empty"]);

    // Files that somebody deleted or damaged in the backup are found and copied again.
    fs::remove_file(files.join("movie.bin")).unwrap();
    assert_eq!(back_up(&w).await.copied, 1);
    fs::write(files.join("Taxes/2026.pdf"), "taxes, corruptd!").unwrap();
    let c = Connection::open(w.dir.0.join("data/backup/places.db")).unwrap();
    c.execute("UPDATE file SET read_at=0 WHERE path LIKE '%pdf'", []).unwrap();
    w.app()
        .db
        .write(trove_server::event::Actor::none(), |tx| {
            let mut r = trove_server::backup::report(tx.c)?;
            r.check = None;
            trove_server::db::set_meta(tx.c, "backup_report", &serde_json::to_string(&r)?)
        })
        .unwrap();
    let r = back_up(&w).await;
    assert_eq!(r.check.unwrap().damaged, 1);
    let s = w.admin.get("/api/v1/status").await;
    assert_eq!(kinds(&s), ["backup_damaged"], "{s}");
    let r = back_up(&w).await;
    assert_eq!((r.copied, r.check.unwrap().damaged), (1, 0));
    assert_eq!(fs::read(files.join("Taxes/2026.pdf")).unwrap(), b"taxes, corrected");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_disk_that_is_not_there() {
    let w = with_backup().await;
    fs::rename(second(&w), w.dir.0.join("unplugged")).unwrap();
    w.admin.post("/api/v1/backup/run", json!({})).await;
    until("it fails", || report(&w).error.is_some()).await;
    // The empty directory where the disk used to be must not be filled.
    assert!(!second(&w).exists());
    let s = w.admin.get("/api/v1/status").await;
    assert_eq!(kinds(&s), ["backup_failed"], "{s}");
    fs::rename(w.dir.0.join("unplugged"), second(&w)).unwrap();
    assert_eq!(back_up(&w).await.error, None);

    // The library's disk is gone. The backup keeps what it has.
    fs::rename(w.files(), w.dir.0.join("away")).unwrap();
    w.app().handle(&w.folder).unwrap().send(trove_server::library::Msg::Compare);
    until("the folder is missing", || w.app().handle(&w.folder).unwrap().state().missing).await;
    assert_eq!(back_up(&w).await.files, 4);
    assert_eq!(tree(&second(&w).join("Files")).len(), 4);
    assert!(tree(&second(&w).join("Older")).is_empty());

    let a = w.admin.call("PUT", "/api/v1/backup", json!({"kind": "directory", "path": "/etc"})).await;
    assert_eq!(a.status, 400);
    let vera = w.key("Vera", "owner").await;
    assert_eq!(vera.call("GET", "/api/v1/backup", Value::Null).await.status, 403);
    assert_eq!(vera.call("PUT", "/api/v1/backup", target(&w)).await.status, 403);
}

/// Another machine with nothing on it, but with the backup.
async fn new_machine(w: &World) -> World {
    let dir = Dir::new();
    fs::rename(w.dir.0.join("second"), dir.0.join("second")).unwrap();
    let s = server::start(&settings(&dir.0), Machine::look()).unwrap();
    World { addr: s.addr, admin: Client::new(&s, ""), dir, server: Some(s), folder: w.folder.clone() }
}

/// Does what the running program does when it is told to start again.
async fn start_again(w: &mut World, token: &str) {
    let app = w.app().clone();
    tokio::time::timeout(Duration::from_secs(5), app.restart.notified()).await.unwrap();
    drop(app);
    w.server.take().unwrap().stop().await;
    let s = server::start(&settings(&w.dir.0), Machine::look()).unwrap();
    w.admin = Client::new(&s, token);
    w.addr = s.addr;
    w.server = Some(s);
    w.ready(&w.folder.clone()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_machine() {
    let mut w = with_backup().await;
    let (pin, before) = (w.app().tls.as_ref().unwrap().pin(), tree(&w.files()));
    w.server.take().unwrap().stop().await;
    let mut n = new_machine(&w).await;
    fs::remove_dir_all(&w.dir.0).unwrap();
    let code = |mut v: Value| {
        v["code"] = "test code".into();
        v
    };
    let f = n.admin.post("/api/v1/setup/backup", code(json!({}))).await;
    assert_eq!(f["found"][0]["files"], 4, "{f}");
    let f = n.admin.post("/api/v1/setup/backup", code(target(&n))).await;
    assert_eq!(f["folders"], json!([{"name": "Files", "files": 4, "bytes": 9_000_013}]));
    assert_eq!(n.admin.call("POST", "/api/v1/setup/restore", target(&n)).await.status, 403);
    n.admin.post("/api/v1/setup/restore", code(target(&n))).await;
    start_again(&mut n, &w.admin.token).await;
    assert_eq!(n.app().tls.as_ref().unwrap().pin(), pin, "computers know the server by it");
    let dir = n.admin.get(&n.at("")).await["directory"].as_str().unwrap().to_string();
    assert!(Path::new(&dir).starts_with(&n.dir.0), "the old place is not there on this machine: {dir}");
    assert_eq!(tree(Path::new(&dir)), before);
    assert!(Path::new(&dir).join("Nothing in it").is_dir());
    let l = n.admin.get(&n.at("/entries?recursive=true")).await;
    assert_eq!(l["items"].as_array().unwrap().len(), 6, "{l}");
    // It goes on being backed up, and nothing has to be copied for that.
    until("it is backed up again", || report(&n).finished_at.is_some_and(|t| t > n.app().started)).await;
    assert_eq!(report(&n).copied, 0);
    let e = n.admin.get("/api/v1/events?type=file.*&result=ok").await;
    let odd = e["items"].as_array().unwrap().iter().filter(|e| e["type"] != "file.created").count();
    assert_eq!(odd, 0, "a restore changes no file: {e}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_disk_and_a_backup_that_broke_off() {
    let mut w = with_backup().await;
    let before = tree(&w.files());
    // A run that was interrupted in the middle has moved a file and has said so before.
    let l = w.admin.get(&w.at("/entries?recursive=true")).await;
    let film = l["items"].as_array().unwrap().iter().find(|e| e["path"] == "/film.bin").unwrap().clone();
    let (from, to) =
        (second(&w).join("Files/Files/film.bin"), second(&w).join("Older/2026-12-30 030000/film.bin"));
    fs::create_dir_all(to.parent().unwrap()).unwrap();
    fs::rename(from, &to).unwrap();
    let hash: trove_core::hash::Hash = film["content_hash"].as_str().unwrap().parse().unwrap();
    let c = Connection::open(second(&w).join("Server/places.db")).unwrap();
    c.execute("DELETE FROM file WHERE hash=?1", [hash.as_bytes()]).unwrap();
    c.execute("INSERT INTO moved VALUES (?1, 'Older/2026-12-30 030000/film.bin')", [hash.as_bytes()])
        .unwrap();
    // One file is damaged in the backup, so it cannot come back.
    fs::write(second(&w).join("Files/Files/Taxes/2026.pdf"), "tAxes").unwrap();
    drop(c);

    fs::remove_dir_all(w.files()).unwrap();
    until("the folder is missing", || w.app().handle(&w.folder).unwrap().state().missing).await;
    let laptop = w.computer("laptop").await;
    let cursor = laptop.get(&w.at("/changes")).await["cursor"].as_str().unwrap().to_string();
    w.admin.post("/api/v1/backup/restore", json!({})).await;
    let token = w.admin.token.clone();
    start_again(&mut w, &token).await;
    let back = tree(&w.files());
    assert_eq!(back.len(), 3, "{:?}", back.iter().map(|b| &b.0).collect::<Vec<_>>());
    assert!(back.iter().all(|b| before.contains(b)));
    // The server has never heard of the lost one, so a computer that has it sends it again.
    let l = w.admin.get(&w.at("/entries?recursive=true")).await;
    assert!(!l.to_string().contains("2026.pdf"), "{l}");
    assert!(!w.admin.get(&w.at("/entries?deleted=true")).await.to_string().contains("2026.pdf"));
    let a = w.admin.call("GET", &w.at(&format!("/changes?since={cursor}")), Value::Null).await;
    assert_eq!(a.code(), "cursor_invalid");
}

/// A file becomes a directory with that name, and a directory becomes a file.
#[tokio::test(flavor = "multi_thread")]
async fn files_and_directories_change_places() {
    let w = with_backup().await;
    put(&w, "/report", "one").await;
    put(&w, "/plans/a.txt", "two").await;
    put(&w, "/plans/deep/b.txt", "three").await;
    assert_eq!(back_up(&w).await.error, None);
    // Done on the disk, as another program would. More new files than a backup may fail to write.
    let f = w.files();
    fs::rename(f.join("report"), f.join("x")).unwrap();
    fs::create_dir(f.join("report")).unwrap();
    fs::rename(f.join("x"), f.join("report/report.txt")).unwrap();
    for n in 0..120 {
        fs::write(f.join(format!("report/{n}.txt")), format!("new {n}")).unwrap();
    }
    fs::rename(f.join("plans"), f.join("y")).unwrap();
    fs::rename(f.join("y/a.txt"), f.join("plans")).unwrap();
    let mut seen = Value::Null;
    for _ in 0..100 {
        seen = w.admin.get(&w.at("/entries?recursive=true&limit=1000")).await;
        let all = seen.to_string();
        if all.contains("/report/119.txt")
            && all.contains("/report/report.txt")
            && all.contains("/y/deep/b.txt")
            && !all.contains("/plans/")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    let r = back_up(&w).await;
    assert_eq!((r.error.clone(), r.left_out), (None, 0), "{r:?} {seen}");
    let odd = |t: Vec<(String, Vec<u8>)>| t.into_iter().filter(|f| f.1 != b"odd name").collect::<Vec<_>>();
    assert!(odd(tree(&second(&w).join("Files/Files"))) == odd(tree(&w.files())));
}

/// The snapshot of the server and the list of what is where always belong together.
#[tokio::test(flavor = "multi_thread")]
async fn a_backup_that_breaks_off_near_its_end() {
    let w = with_backup().await;
    let (db, list) = (second(&w).join("Server/trove.db"), second(&w).join("Server/places.db"));
    let before = fs::read(&db).unwrap();
    // The list cannot be written, because something is in its way.
    fs::remove_file(&list).unwrap();
    fs::create_dir_all(list.join("in the way")).unwrap();
    put(&w, "/new.txt", "new").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    w.admin.post("/api/v1/backup/run", json!({})).await;
    until("the backup has failed", || report(&w).error.is_some()).await;
    assert_eq!(fs::read(second(&w).join("Files/Files/new.txt")).unwrap(), b"new");
    assert!(fs::read(&db).unwrap() == before, "a snapshot that knows of new.txt, and no list that does");

    fs::remove_dir_all(&list).unwrap();
    assert_eq!(back_up(&w).await.error, None);
    let c = Connection::open(&list).unwrap();
    let n: i64 =
        c.query_row("SELECT count(*) FROM file WHERE path LIKE '%new.txt'", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 1);
}

/// Against real storage: TROVE_TEST_S3="endpoint bucket key-id secret-key" cargo test -p trove-server --test backup -- --ignored
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a bucket"]
async fn cloud_storage() {
    in_the_cloud(false).await;
    in_the_cloud(true).await;
}

async fn in_the_cloud(encrypted: bool) {
    use trove_server::backup::place::{Place, Target};
    let all = std::env::var("TROVE_TEST_S3").unwrap();
    let [endpoint, bucket, key, secret] = all.split(' ').collect::<Vec<_>>()[..] else {
        panic!("four words")
    };
    let mut to = json!({"kind": "s3", "endpoint": endpoint, "bucket": bucket, "prefix": trove_core::id::new("t_", 1), "access_key": key, "secret_key": secret});
    if encrypted {
        to["encrypted"] = true.into();
        to["password"] = PASSWORD.into();
    }
    let mut w = with_backup().await;
    let before = tree(&w.files());
    let mut wrong = to.clone();
    wrong["secret_key"] = "wrong".into();
    let a = w.admin.call("PUT", "/api/v1/backup", wrong).await;
    assert!(
        a.json()["error"]["message"].as_str().unwrap().contains("does not accept the key"),
        "{:?}",
        a.body
    );
    let a = w.admin.call("PUT", "/api/v1/backup", to.clone()).await;
    assert_eq!(a.status, 200, "{:?}", a.body);
    assert!(!a.json().to_string().contains(secret), "the secret is never shown");
    until("the first backup is done", || {
        report(&w).check.is_some() && w.app().backup.progress.lock().unwrap().is_none()
    })
    .await;
    let r = report(&w);
    assert_eq!(
        (r.files, r.copied, r.error.clone(), r.check.as_ref().unwrap().damaged),
        (4, 4, None, 0),
        "{r:?}"
    );

    put(&w, "/Taxes/2026.pdf", "taxes, corrected").await;
    let l = w.admin.get(&w.at("/entries?recursive=true")).await;
    let film = l["items"].as_array().unwrap().iter().find(|e| e["path"] == "/film.bin").unwrap();
    let film = film["entry_id"].as_str().unwrap();
    w.admin.patch(&w.at(&format!("/entries/{film}")), json!({"name": "m\u{fc}vie + (1).bin"})).await;
    let r = back_up(&w).await;
    assert_eq!((r.copied, r.files, r.left_out), (1, 4, 0), "{r:?}");
    let (data, out) = (w.dir.0.join("data"), w.dir.0.join("out"));
    let got = tokio::task::spawn_blocking(move || {
        trove_server::backup::read::read_backup(&data, None, Some(&out), "2026.pdf").unwrap();
        tree(&out)
    });
    assert_eq!(got.await.unwrap().len(), 2, "the file and what it was before");
    let mut t = to.clone();
    t["region"] = "".into();
    let t: Target = serde_json::from_value(t).unwrap();
    let secret = secret.to_string();
    tokio::task::spawn_blocking(move || {
        let p = Place::open(&t, &secret, encrypted).unwrap();
        assert_eq!(p.names("Older").unwrap().len(), 1);
        let mut n = 0;
        p.list("Older", &mut |l| {
            n += l.len();
            Ok(())
        })
        .unwrap();
        assert_eq!(n, 1);
        p.remove_all("Older").unwrap();
        assert!(p.names("Older").unwrap().is_empty() && p.get("nothing").unwrap().is_none());
    })
    .await
    .unwrap();

    let moved = tree(&w.files());
    assert_ne!(moved, before);
    w.server.take().unwrap().stop().await;
    let mut n = new_machine(&w).await;
    fs::remove_dir_all(&w.dir.0).unwrap();
    let mut t = to;
    t["code"] = "test code".into();
    let f = n.admin.post("/api/v1/setup/backup", t.clone()).await;
    assert_eq!(f["folders"][0]["files"], 4, "{f}");
    n.admin.post("/api/v1/setup/restore", t).await;
    start_again(&mut n, &w.admin.token).await;
    assert_eq!(tree(&n.files()), moved);
}

/// A stolen computer and a leaked key must not work again because the backup is older than that.
/// A backup from before there was a super admin brings back neither the old order nor an admin that was ended.
#[tokio::test(flavor = "multi_thread")]
async fn the_super_admin_stays() {
    let mut w = with_backup().await;
    let ann = w.admin.post("/api/v1/keys", json!({"label": "Ann", "scopes": ["admin"]})).await;
    let (ann, ann_id) = (ann["secret"].as_str().unwrap(), ann["key_id"].as_str().unwrap());
    assert_eq!(back_up(&w).await.error, None);
    w.admin.patch(&format!("/api/v1/keys/{ann_id}"), json!({"scopes": []})).await;
    let key = w.admin.post("/api/v1/super-admin", json!({})).await["secret"].as_str().unwrap().to_string();
    w.admin.post("/api/v1/super-admin", json!({"key": key})).await;
    let (top, mut phone, _) = common::first(&w, &key).await;
    let again = w.admin.call("POST", "/api/v1/backup/restore", json!({})).await;
    assert_eq!(again.code(), "forbidden");
    common::confirm(&top, &mut phone).await;
    top.post("/api/v1/backup/restore", json!({})).await;
    let token = w.admin.token.clone();
    start_again(&mut w, &token).await;

    // Its key and its phone go on as they were, and nothing is asked anew.
    assert_eq!(common::page(&w, &key, json!({})).await.code(), "code_required");
    common::later(&w, &mut phone);
    assert_eq!(common::page(&w, &key, json!({"code": phone.code()})).await.status, 200);
    assert_eq!(w.admin.get("/api/v1/self").await["role"], "admin");
    assert_eq!(w.admin.with(ann).get("/api/v1/self").await["role"], "user");
}

#[tokio::test(flavor = "multi_thread")]
async fn what_was_cut_off_stays_cut_off() {
    let mut w = with_backup().await;
    let (stolen, phone) = (w.computer("stolen").await, w.computer("phone").await);
    let (vera, max) = (w.key("Vera", "editor").await, w.key("Max", "editor").await);
    let (desk, vans) = (w.key("Desk", "editor").await, w.key("Vans", "editor").await);
    let own = async |k: &common::Client| {
        let id = k.get("/api/v1/self").await["key_id"].as_str().unwrap().to_string();
        format!("/api/v1/keys/{id}/deploy-link")
    };
    let (desk, vans) = (own(&desk).await, own(&vans).await);
    let link = async |at: &str| {
        let l = w.admin.post(at, json!({})).await["link"].as_str().unwrap().to_string();
        l.split_once("key=").unwrap().1.to_string()
    };
    let (ended, replaced) = (link(&desk).await, link(&vans).await);
    let device = async |c: &common::Client| {
        c.get("/api/v1/self").await["device"]["device_id"].as_str().unwrap().to_string()
    };
    let (tied, reset) = (w.computer("tied").await, w.computer("reset").await);
    let (tied_id, reset_id) = (device(&tied).await, device(&reset).await);
    let tie = |id: &str| {
        w.db().execute("INSERT INTO device_chip VALUES (?1, x'04', 1)", [id]).unwrap();
    };
    tie(&reset_id);
    assert_eq!(back_up(&w).await.error, None);
    // Whoever has a copy of the token must not get in because the backup knows less of the chips.
    tie(&tied_id);
    w.admin.delete(&format!("/api/v1/devices/{reset_id}/chip")).await;
    w.admin.delete(&desk).await;
    let current = link(&vans).await;

    let id = stolen.get("/api/v1/self").await["device"]["device_id"].as_str().unwrap().to_string();
    w.admin.delete(&format!("/api/v1/devices/{id}")).await;
    let key = |v: Value| v["key_id"].as_str().unwrap().to_string();
    let (v, m) = (key(vera.get("/api/v1/self").await), key(max.get("/api/v1/self").await));
    let new = w.admin.post(&format!("/api/v1/keys/{v}/roll"), json!({})).await["secret"].clone();
    w.admin.delete(&format!("/api/v1/keys/{m}")).await;

    // Somebody changed the backup, so that it names a place that Trove was never given.
    let outside = w.dir.0.join("outside");
    fs::create_dir(&outside).unwrap();
    let c = Connection::open(second(&w).join("Server/trove.db")).unwrap();
    c.execute("UPDATE folder SET directory=?1", [outside.join("Files").to_str().unwrap()]).unwrap();
    drop(c);

    w.admin.post("/api/v1/backup/restore", json!({})).await;
    let token = w.admin.token.clone();
    start_again(&mut w, &token).await;
    let status =
        async |token: &str| w.admin.with(token).call("GET", "/api/v1/self", Value::Null).await.status;
    assert_eq!((status(&stolen.token).await, status(&phone.token).await), (401, 200));
    assert_eq!((status(&tied.token).await, status(&reset.token).await), (401, 200));
    assert_eq!((status(&vera.token).await, status(new.as_str().unwrap()).await), (401, 200));
    assert_eq!((status(&max.token).await, status(&token).await), (401, 200));
    let connects = async |code: &str| {
        let d = json!({"kind": "sync", "name": "new"});
        w.admin.with(code).call("POST", "/api/v1/devices", d).await.status == 200
    };
    assert_eq!(
        (connects(&ended).await, connects(&replaced).await, connects(&current).await),
        (false, false, true)
    );
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    let dir = w.admin.get(&w.at("")).await["directory"].as_str().unwrap().to_string();
    assert!(Path::new(&dir).starts_with(fs::canonicalize(w.dir.0.join("data/files")).unwrap()), "{dir}");

    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &str| fs::metadata(w.dir.0.join("data").join(p)).unwrap().permissions().mode() & 0o777;
    for (p, m) in [
        ("trove.db", 0o600),
        ("trove.db-wal", 0o600),
        ("trove.db.before-restore", 0o600),
        ("tls/key.pem", 0o600),
        ("backup", 0o700),
    ] {
        assert_eq!(mode(p), m, "{p}");
    }
}

const PASSWORD: &str = "correct horse battery";

fn sealed(w: &World) -> PathBuf {
    w.dir.0.join("second/trove-backup-encrypted")
}
fn encrypted(w: &World, password: &str) -> Value {
    let mut t = target(w);
    t["encrypted"] = true.into();
    t["password"] = password.into();
    t
}

/// Nothing in the backup may tell what the files are called or what is in them.
fn tells_nothing(dir: &Path) {
    let mut n = 0;
    for (name, data) in tree(dir) {
        let has = |t: &str| data.windows(t.len()).any(|d| d == t.as_bytes());
        for t in
            ["taxes", "Taxes", "2026.pdf", "odd name", "film", "SQLite format", "PRIVATE KEY", "nas.test"]
        {
            assert!(!name.contains(t) && !has(t), "{t} is in {name}");
        }
        n += 1;
    }
    assert!(n > 8, "{n}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_encrypted_backup() {
    let mut w = with_files().await;
    let status = async |to: Value| w.admin.call("PUT", "/api/v1/backup", to).await;
    // Never by mistake without encryption, or with a password that is too easy.
    assert_eq!(status(encrypted(&w, "")).await.status, 400);
    assert_eq!(status(encrypted(&w, "short")).await.status, 400);
    let mut t = target(&w);
    t["password"] = PASSWORD.into();
    assert_eq!(status(t).await.status, 400);
    assert!(!second(&w).exists() && !sealed(&w).join("backup.json").exists());

    set_up(&w, encrypted(&w, PASSWORD)).await;
    let r = report(&w);
    assert_eq!((r.files, r.copied, r.left_out, r.error.clone()), (4, 4, 0, None), "{r:?}");
    assert_eq!((r.check.as_ref().unwrap().files, r.check.as_ref().unwrap().damaged), (4, 0));
    tells_nothing(&sealed(&w));
    let b = w.admin.get("/api/v1/backup").await;
    assert_eq!((&b["encrypted"], &b["open_copy"]), (&json!(true), &json!(false)));
    assert!(!w.admin.get("/api/v1/events").await.to_string().contains(PASSWORD));

    // It copies as little as an ordinary one.
    assert_eq!(back_up(&w).await.copied, 0);
    put(&w, "/Taxes/2026.pdf", "taxes, corrected").await;
    let l = w.admin.get(&w.at("/entries?recursive=true")).await;
    let film = l["items"].as_array().unwrap().iter().find(|e| e["path"] == "/film.bin").unwrap();
    let film = film["entry_id"].as_str().unwrap();
    w.admin.patch(&w.at(&format!("/entries/{film}")), json!({"name": "movie.bin"})).await;
    let r = back_up(&w).await;
    assert_eq!((r.copied, r.files, r.left_out, r.error), (1, 4, 0, None));
    tells_nothing(&sealed(&w));

    // Single files, with the key of the server and with the password.
    use trove_server::backup::read::read_backup;
    let (data, out) = (w.dir.0.join("data"), w.dir.0.join("out"));
    read_backup(&data, None, Some(&out), "TAXES").unwrap();
    let got = tree(&out);
    assert_eq!(got.len(), 2, "{got:?}");
    assert_eq!(got[0], ("Files/Files/Taxes/2026.pdf".into(), b"taxes, corrected".to_vec()));
    assert!(
        got[1].0.starts_with("Older/2")
            && got[1].0.ends_with("/Files/Taxes/2026.pdf")
            && got[1].1 == b"taxes"
    );
    assert!(read_backup(&data, None, None, "no such file").is_err());
    let all = w.dir.0.join("all");
    fs::create_dir_all(all.join("Files/Files")).unwrap();
    fs::write(all.join("Files/Files/.trove-part"), "of somebody else").unwrap();
    read_backup(&data, Some(&sealed(&w)), Some(&all), "").unwrap();
    assert_eq!(tree(&all).len(), 6);
    assert_eq!(fs::read(all.join("Files/Files/.trove-part")).unwrap(), b"of somebody else");
    assert_eq!(fs::read(all.join("Files/Files/movie.bin")).unwrap(), body(9_000_000, 1));

    // A new password opens it, and the old one does not any more. Nothing is copied again.
    let new = "another long password";
    assert_eq!(status(encrypted(&w, new)).await.status, 200);
    assert_eq!(back_up(&w).await.copied, 0);

    // A new machine. backup.json is damaged, so its copy has to do.
    let before = tree(&w.files());
    fs::write(sealed(&w).join("backup.json"), "{").unwrap();
    w.server.take().unwrap().stop().await;
    let mut n = new_machine(&w).await;
    fs::remove_dir_all(&w.dir.0).unwrap();
    let with = |password: &str| {
        let mut v = target(&n);
        v["code"] = "test code".into();
        v["password"] = password.into();
        v
    };
    let f = n.admin.post("/api/v1/setup/backup", json!({"code": "test code"})).await;
    assert_eq!((&f["found"][0]["encrypted"], &f["found"][0]["files"]), (&json!(true), &json!(4)), "{f}");
    let f = n.admin.post("/api/v1/setup/backup", with("")).await;
    assert_eq!((&f["locked"], &f["folders"]), (&json!(true), &Value::Null), "{f}");
    for wrong in ["", PASSWORD] {
        let a = n.admin.call("POST", "/api/v1/setup/restore", with(wrong)).await;
        assert_eq!(a.status, 400, "{:?}", a.body);
    }
    let f = n.admin.post("/api/v1/setup/backup", with(new)).await;
    assert_eq!(f["folders"][0]["files"], 4, "{f}");
    let to = with(new);
    n.admin.post("/api/v1/setup/restore", to).await;
    start_again(&mut n, &w.admin.token).await;
    let dir = n.admin.get(&n.at("")).await["directory"].as_str().unwrap().to_string();
    assert_eq!(tree(Path::new(&dir)), before);
    until("it is backed up again", || report(&n).finished_at.is_some_and(|t| t > n.app().started)).await;
    assert_eq!((report(&n).copied, report(&n).error), (0, None));
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::metadata(n.dir.0.join("data/backup-key")).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

/// Somebody who can write to the storage puts an ordinary backup of their own beside the encrypted one, with a
/// later date. It must not be taken for the right one.
#[tokio::test(flavor = "multi_thread")]
async fn an_ordinary_backup_beside_an_encrypted_one() {
    let mut w = with_backup().await;
    set_up(&w, encrypted(&w, PASSWORD)).await;
    let mark = second(&w).join("backup.json");
    let mut m: Value = serde_json::from_slice(&fs::read(&mark).unwrap()).unwrap();
    m["finished_at"] = "2099-01-01T00:00:00.000Z".into();
    fs::write(&mark, m.to_string()).unwrap();
    w.server.take().unwrap().stop().await;
    let n = new_machine(&w).await;
    let mut to = target(&n);
    to["code"] = "test code".into();
    let f = n.admin.post("/api/v1/setup/backup", to.clone()).await;
    let kinds: Vec<bool> =
        f["found"].as_array().unwrap().iter().map(|f| f["encrypted"].as_bool().unwrap()).collect();
    assert_eq!((kinds, &f["folders"]), (vec![false, true], &Value::Null), "{f}");
    to["password"] = PASSWORD.into();
    assert_eq!(n.admin.call("POST", "/api/v1/setup/restore", to.clone()).await.status, 400);
    to["encrypted"] = true.into();
    let f = n.admin.post("/api/v1/setup/backup", to).await;
    assert_eq!((&f["encrypted"], &f["folders"][0]["files"]), (&json!(true), &json!(4)), "{f}");
}

/// Somebody who can write to the storage can destroy the backup, but not pass anything off as part of it.
#[tokio::test(flavor = "multi_thread")]
async fn an_encrypted_backup_that_was_tampered_with() {
    let mut w = with_files().await;
    set_up(&w, encrypted(&w, PASSWORD)).await;
    let good = tree(&w.files());
    // Two files that change places, and one that is cut off.
    let mut files: Vec<(u64, PathBuf)> = tree(&sealed(&w).join("Files"))
        .into_iter()
        .map(|f| (f.1.len() as u64, sealed(&w).join("Files").join(f.0)))
        .collect();
    files.sort();
    let tmp = w.dir.0.join("tmp");
    fs::rename(&files[1].1, &tmp).unwrap();
    fs::rename(&files[2].1, &files[1].1).unwrap();
    fs::rename(&tmp, &files[2].1).unwrap();
    let film = fs::OpenOptions::new().write(true).open(&files[3].1).unwrap();
    film.set_len(files[3].0 - 1).unwrap();
    fs::remove_dir_all(w.files()).unwrap();
    until("the folder is missing", || w.app().handle(&w.folder).unwrap().state().missing).await;
    w.admin.post("/api/v1/backup/restore", json!({})).await;
    let token = w.admin.token.clone();
    start_again(&mut w, &token).await;
    let back = tree(&w.files());
    // The two that changed places are not what they should be, and neither is the one that was cut off.
    assert_eq!(back.iter().map(|b| b.0.as_str()).collect::<Vec<_>>(), ["empty"]);
    assert!(back.iter().all(|b| good.contains(b)));

    // The database cannot be swapped for a file that somebody synced.
    until("it is backed up again", || report(&w).finished_at.is_some_and(|t| t > w.app().started)).await;
    until("it is idle", || w.app().backup.progress.lock().unwrap().is_none()).await;
    let any = tree(&sealed(&w).join("Files")).remove(0).0;
    fs::copy(sealed(&w).join("Files").join(any), sealed(&w).join("Server/trove.db")).unwrap();
    let a = w.admin.call("POST", "/api/v1/backup/restore", json!({})).await;
    assert_eq!(a.status, 400, "{:?}", a.body);
}

#[tokio::test(flavor = "multi_thread")]
async fn encryption_turned_on_later() {
    let w = with_backup().await;
    let before = tree(&second(&w));
    set_up(&w, encrypted(&w, PASSWORD)).await;
    let r = report(&w);
    assert_eq!((r.files, r.copied, r.open_copy), (4, 4, true), "{r:?}");
    assert!(tree(&second(&w)) == before, "the old one stays until somebody deletes it");
    fs::remove_dir_all(second(&w)).unwrap();
    assert!(!back_up(&w).await.open_copy);

    // Other settings leave the password as it is.
    let mut t = target(&w);
    t["keep_days"] = 30.into();
    assert_eq!(w.admin.call("PUT", "/api/v1/backup", t).await.status, 200);
    assert_eq!(back_up(&w).await.copied, 0);
    assert!(!second(&w).exists());

    // Losing one of the two files with the key does not make the place look empty.
    let mark = sealed(&w).join("backup.json");
    let id = |p: &Path| {
        serde_json::from_slice::<Value>(&fs::read(p).unwrap()).unwrap()["backup_id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let before = id(&mark);
    fs::remove_file(&mark).unwrap();
    assert_eq!(w.admin.call("PUT", "/api/v1/backup", target(&w)).await.status, 200);
    assert_eq!(back_up(&w).await.copied, 0);
    assert_eq!(id(&mark), before);

    // Without the key on the server, nothing is written until somebody types the password.
    fs::remove_file(w.dir.0.join("data/backup-key")).unwrap();
    w.admin.post("/api/v1/backup/run", json!({})).await;
    until("it fails", || report(&w).error.is_some_and(|e| e.contains("password"))).await;
    assert_eq!(w.admin.call("PUT", "/api/v1/backup", encrypted(&w, "wrong password")).await.status, 400);
    assert_eq!(w.admin.call("PUT", "/api/v1/backup", encrypted(&w, PASSWORD)).await.status, 200);
    let r = back_up(&w).await;
    assert_eq!((r.copied, r.error), (0, None));
}

/// Somebody who can write to the backup makes two files change places, or damages one.
#[tokio::test(flavor = "multi_thread")]
async fn swapped_files_are_noticed() {
    use trove_server::backup::{read::read_backup, seal::Held};
    let w = with_files().await;
    set_up(&w, encrypted(&w, PASSWORD)).await;
    put(&w, "/Taxes/2026.pdf", "taxes, corrected").await;
    put(&w, "/a.txt", "one").await;
    put(&w, "/b.txt", "two").await;
    back_up(&w).await;
    put(&w, "/a.txt", "one, later").await;
    back_up(&w).await;
    let data = w.dir.0.join("data");
    let held: Held = serde_json::from_slice(&fs::read(data.join("backup-key")).unwrap()).unwrap();
    let seal = held.seal().unwrap();
    // Where a file is, by what its name becomes when it is read.
    let at = |top: &str, end: &str| {
        let top = sealed(&w).join(top);
        let all = tree(&top);
        let found = all.iter().filter(|t| seal.path(&t.0).is_some_and(|p| p.ends_with(end)));
        found.map(|t| top.join(&t.0)).collect::<Vec<_>>()
    };
    let out = |n: &str| w.dir.0.join(n);
    read_backup(&data, None, Some(&out("good")), "").unwrap();
    assert!(tree(&out("good")).iter().all(|t| !t.0.starts_with("Doubtful") && !t.0.contains(".trove-")));

    let (b, a) = (at("Files", "/b.txt").remove(0), at("Files", "/a.txt").remove(0));
    let old = sealed(&w).join("Older");
    let old: Vec<_> = fs::read_dir(old).unwrap().map(|d| d.unwrap().file_name()).collect();
    let was: Vec<_> =
        old.iter().flat_map(|d| at(&format!("Older/{}", d.to_str().unwrap()), "/a.txt")).collect();
    let [was] = &was[..] else { panic!("{was:?}") };
    // Three in a circle, one of them an earlier version.
    let tmp = w.dir.0.join("tmp");
    for (from, to) in [(&a, &tmp), (&b, &a), (was, &b), (&tmp, was)] {
        fs::rename(from, to).unwrap();
    }
    let e = read_backup(&data, None, Some(&out("bad")), ".txt").unwrap_err();
    assert!(e.message.starts_with("3 of "), "{}", e.message);
    let got = tree(&out("bad"));
    let doubtful: Vec<_> = got.iter().filter(|t| t.0.starts_with("Doubtful/")).map(|t| &t.1[..]).collect();
    assert_eq!(doubtful, [&b"two"[..], b"one", b"one, later"], "nothing is lost");
    assert!(!got.iter().any(|t| t.0.contains(".trove-")), "{got:?}");

    // Without the list nothing can be compared, and everything can still be had.
    let list = sealed(&w).join("Server/places.db");
    assert!(list.exists());
    fs::write(list, "damaged").unwrap();
    read_backup(&data, None, Some(&out("blind")), ".txt").unwrap();
    assert!(!out("blind/Doubtful").exists());
}
