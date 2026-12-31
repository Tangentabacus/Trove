//! Folders that are new on the server come to a computer by themselves. Alone in its program, because it
//! moves the user's own directory.
#![cfg(unix)]

#[path = "../../server/tests/common/mod.rs"]
mod common;

use common::{Dir, World, until};
use serde_json::{Value, json};
use std::{fs, path::Path, sync::Arc, time::Duration};
use trove_client::engine::Engine;

async fn ask(e: &Arc<Engine>, v: Value) -> Value {
    let e = e.clone();
    tokio::task::spawn_blocking(move || e.handle(&v).unwrap_or_else(|f| panic!("{v}: {f:?}"))).await.unwrap()
}
fn start(home: &Path) -> Arc<Engine> {
    Engine::start(home).unwrap().unwrap()
}
async fn stop(e: Arc<Engine>) {
    tokio::task::spawn_blocking(move || e.stop()).await.unwrap();
    // Its threads let go of it within a moment.
    tokio::time::sleep(Duration::from_secs(1)).await;
}
fn names(v: &Value) -> Vec<&str> {
    v.as_array().unwrap().iter().map(|f| f["name"].as_str().unwrap()).collect()
}

#[test]
fn new_folders_come_by_themselves() {
    let user = Dir::new();
    // Nothing else runs yet that could look at it.
    unsafe { std::env::set_var("HOME", &user.0) };
    tokio::runtime::Runtime::new().unwrap().block_on(all(&user.0));
}

async fn all(user: &Path) {
    let (w, home, trove) = (World::new().await, user.join("home"), user.join("Trove"));
    let status = |e: &Arc<Engine>| e.handle(&json!({"do": "status"})).unwrap();
    let make = |name: &'static str| {
        let admin = &w.admin;
        async move {
            let f = admin.post("/api/v1/folders", json!({"name": name})).await;
            f["folder_id"].as_str().unwrap().to_string()
        }
    };
    let mut e = start(&home);
    ask(&e, json!({"do": "set", "name": "new_folders", "on": true})).await;
    let link = w.app().pairing_link(&w.admin.token);
    let link = link.replace("nas.test", "127.0.0.1").replace(":9443", &format!(":{}", w.addr.port()));
    ask(&e, json!({"do": "pair", "link": link})).await;
    // What is there already is for the user to choose.
    until("it has looked", || fs::read_to_string(home.join("config.json")).unwrap().contains(&w.folder))
        .await;
    assert_eq!(status(&e)["folders"], json!([]));

    let photos = make("Photos").await;
    fs::write(w.dir.0.join("data/files/Photos/a.jpg"), "a").unwrap();
    until("a new folder is here with its file", || trove.join("Photos/a.jpg").exists()).await;
    assert_eq!(names(&status(&e)["available"]).len(), 1);

    // What lies there already is not mixed with it.
    fs::create_dir_all(trove.join("Music")).unwrap();
    fs::write(trove.join("Music/mine.txt"), "mine").unwrap();
    make("Music").await;
    until("it is beside it", || trove.join("Music (2)/.trove/root").exists()).await;
    assert!(!trove.join("Music/.trove").exists());
    assert!(!w.dir.0.join("data/files/Music/mine.txt").exists());

    // One that was made from here is where the user wants it, and only there.
    ask(&e, json!({"do": "add_folder", "create": "Work", "path": user.join("Work")})).await;
    // What the user stops does not come back, also not after a restart. What came meanwhile does.
    ask(&e, json!({"do": "remove_folder", "folder_id": photos})).await;
    stop(e).await;
    make("Films").await;
    e = start(&home);
    until("a folder that was added meanwhile is here", || trove.join("Films/.trove/root").exists()).await;
    let s = status(&e);
    assert_eq!(names(&s["folders"]), ["Music (2)", "Work", "Films"].map(|n| n.trim_end_matches(" (2)")));
    assert!(names(&s["available"]).contains(&"Photos"), "{s:#}");
    assert!(!trove.join("Work").exists() && !trove.join("Photos/.trove").exists());

    // Nor does anything if the user does not want that, not even later.
    ask(&e, json!({"do": "set", "name": "new_folders", "on": false})).await;
    make("Letters").await;
    until("it is offered", || names(&status(&e)["available"]).contains(&"Letters")).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    ask(&e, json!({"do": "set", "name": "new_folders", "on": true})).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!trove.join("Letters").exists());

    // What another computer of the user changed meanwhile counts for the folders that came meanwhile.
    let change = async |on: bool| {
        w.admin.put("/api/v1/self/settings/new_folders", json!({"on": on})).await;
    };
    until("it is sent", || {
        !fs::read_to_string(home.join("config.json")).unwrap().contains("\"new_folders\"\n")
    })
    .await;
    stop(e).await;
    change(false).await;
    make("Maps").await;
    e = start(&home);
    until("it is offered", || names(&status(&e)["available"]).contains(&"Maps")).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!trove.join("Maps").exists());
    stop(e).await;
    change(true).await;
    make("Plans").await;
    e = start(&home);
    until("it is here", || trove.join("Plans/.trove/root").exists()).await;
    stop(e).await;
}
