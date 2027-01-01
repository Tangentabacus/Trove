//! The server from the outside: setup, keys, files, sync, events and MCP over TLS.

mod common;

use common::{World, send, settings, ulid, until};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::{fs, time::Duration};
use trove_core::{
    frame,
    hash::{BLOCK_SIZE, Content},
    id,
    time::{format, now_ms},
};
use trove_server::{error::CODES, event::TYPES, guide, ops::OPERATIONS, server};

/// The rows of every table in a document whose header starts with `first`.
fn tables(doc: &str, first: &str) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    let mut inside = false;
    for l in doc.lines() {
        if !l.starts_with('|') {
            inside = false;
        } else if l.starts_with(&format!("| {first} |")) {
            inside = true;
        } else if inside && !l.starts_with("|---") {
            out.push(l.trim_matches('|').split('|').map(|c| c.replace('`', "").trim().to_string()).collect());
        }
    }
    out
}

#[test]
fn the_documents_match_the_code() {
    let api = include_str!("../../../docs/api.md");
    let have: Vec<Vec<String>> = OPERATIONS
        .iter()
        .map(|o| {
            let tool = if o.tool { "yes" } else { "no" };
            [o.name, &format!("{} {}", o.method, o.path), o.who.0, o.danger.as_str(), tool, o.event]
                .map(String::from)
                .into()
        })
        .collect();
    let want = tables(api, "Operation");
    for w in &want {
        let h = have.iter().find(|h| h[0] == w[0]);
        assert_eq!(h, Some(w), "docs/api.md differs from the registry");
    }
    assert_eq!(have.len(), want.len(), "docs/api.md lacks an operation");

    let want: Vec<(String, u16)> =
        tables(api, "Code").into_iter().map(|r| (r[0].clone(), r[1].parse().unwrap())).collect();
    let have: Vec<(String, u16)> = CODES.iter().map(|c| (c.0.into(), c.1)).collect();
    assert_eq!(have, want, "error codes");

    let want: Vec<String> =
        tables(include_str!("../../../docs/events.md"), "Type").into_iter().map(|r| r[0].clone()).collect();
    let have: Vec<String> = TYPES.iter().map(|t| t.0.into()).collect();
    assert_eq!(have, want, "event types");

    let settings: Vec<String> = tables(api, "Setting").into_iter().map(|r| r[0].clone()).collect();
    let known = trove_server::config::Config::default().json();
    assert_eq!(known.as_object().unwrap().len(), settings.len());
    for s in &settings {
        assert!(known.get(s).is_some(), "setting {s}");
    }
}

#[test]
fn the_guide_is_right_and_small() {
    let g = guide::guide();
    assert!(g.len() <= guide::MAX_GUIDE, "{} bytes", g.len());
    let order: Vec<usize> =
        ["# Trove", "## Ground rules", "## Operations", "## Recipes", "## Event types", "## Error codes"]
            .iter()
            .map(|h| g.find(h).unwrap())
            .collect();
    assert!(order.is_sorted());
    // Every name with an underscore in the fixed text has to exist.
    let known = trove_server::config::Config::default().json();
    let recipes = &g[order[3]..order[4]];
    for w in recipes.split(|c: char| !(c.is_ascii_lowercase() || c == '_')).filter(|w| w.contains('_')) {
        let param = OPERATIONS.iter().any(|o| o.name == w || o.params.iter().any(|p| p.name == w));
        assert!(param || known.get(w).is_some(), "{w} in the guide does not exist");
    }
    let o = guide::openapi();
    assert_eq!(o["paths"]["/api/v1/keys/{key_id}/roll"]["post"]["x-trove-danger"], "high");
}

#[tokio::test(flavor = "multi_thread")]
async fn first_run() {
    let mut w = World::bare().await;
    let a = &w.admin;
    assert_eq!(a.get("/api/v1/health").await["status"], "setup_required");
    assert_eq!(a.call("GET", "/api/v1/folders", Value::Null).await.code(), "setup_required");
    for _ in 0..3 {
        assert_eq!(
            a.call("POST", "/api/v1/setup/check", json!({"code": "wrong"})).await.code(),
            "setup_code_wrong"
        );
    }
    let found = a.post("/api/v1/setup/check", json!({"code": "testcode"})).await;
    assert_eq!(found["suggested"]["folder"]["name"], "Files");
    assert!(
        found["places"].as_array().unwrap().iter().any(|p| p["own"] == true && p["usable"] == true),
        "{found}"
    );

    // Everything left out gets the suggested value.
    let made = a
        .post("/api/v1/setup", json!({"code": "testcode", "label": "Sam", "address": "nas.test:9000"}))
        .await;
    let link = made["pairing_link"].as_str().unwrap();
    assert!(link.starts_with("trove://nas.test:9000/#pin="), "{link}");
    assert!(link.ends_with(&format!("&key={}", made["secret"].as_str().unwrap())));
    assert_eq!(
        a.call("POST", "/api/v1/setup", json!({"code": "testcode", "label": "Eve"})).await.code(),
        "setup_done"
    );
    assert!(w.files().join(".trove/root").exists());

    w.admin.token = made["secret"].as_str().unwrap().into();
    let me = w.admin.get("/api/v1/self").await;
    assert_eq!(
        (me["label"].as_str(), me["scopes"][0].as_str(), me["access"][0]["role"].as_str()),
        (Some("Sam"), Some("admin"), Some("owner"))
    );
    w.restart().await;
    assert_eq!(w.admin.get("/api/v1/health").await["status"], "ok");
    let e = w.admin.get("/api/v1/events?type=server.started").await;
    assert_eq!(e["items"][0]["data"]["clean_shutdown"], true);
}

#[tokio::test(flavor = "multi_thread")]
async fn keys_and_devices() {
    let w = World::new().await;
    let viewer = w.key("Vera", "viewer").await;
    let editor = w.key("Ed", "editor").await;
    let stranger =
        w.admin.with(w.admin.post("/api/v1/keys", json!({"label": "Out"})).await["secret"].as_str().unwrap());

    // Roles.
    assert_eq!(viewer.call("POST", &w.at("/entries"), json!({"path": "/x"})).await.code(), "forbidden");
    editor.post(&w.at("/entries"), json!({"path": "/x"})).await;
    assert_eq!(editor.call("PATCH", &w.at(""), json!({"name": "Mine"})).await.code(), "forbidden");
    assert_eq!(viewer.get(&w.at("/entries")).await["items"][0]["name"], "x");
    // Nothing gives away that the folder exists.
    let (a, b) = (
        stranger.call("GET", &w.at("/entries"), Value::Null).await,
        stranger.call("GET", "/api/v1/folders/fld_nothing/entries", Value::Null).await,
    );
    assert_eq!((a.status, &a.json()["error"]["message"]), (b.status, &b.json()["error"]["message"]));
    assert_eq!(stranger.get("/api/v1/folders").await["items"], json!([]));
    assert_eq!(stranger.call("GET", "/api/v1/keys", Value::Null).await.code(), "forbidden");

    // An admin without a role sees every file and may change it, which is marked.
    let boss = w.admin.post("/api/v1/keys", json!({"label": "Boss", "scopes": ["admin"]})).await;
    let boss_id = boss["key_id"].as_str().unwrap();
    let boss = w.admin.with(boss["secret"].as_str().unwrap());
    assert_eq!(boss.get(&w.at("")).await["role"], Value::Null);
    w.admin.raw("PUT", &w.at("/files?path=/note.txt"), &[], "private").await;
    let seen = boss.get(&w.at("/entries")).await;
    let note = seen["items"].as_array().unwrap().iter().find(|e| e["name"] == "note.txt").unwrap();
    let note = w.at(&format!("/entries/{}", note["entry_id"].as_str().unwrap()));
    assert_eq!(&boss.raw("GET", &format!("{note}/content"), &[], "").await.body[..], b"private");
    let new = json!({"name": "mine.txt"});
    assert_eq!(boss.patch(&note, new.clone()).await["name"], "mine.txt");
    let e = &viewer.get("/api/v1/events?type=file.renamed").await["items"][0];
    assert_eq!(e["data"]["as_admin"], true);
    assert!(e["message"].as_str().unwrap().starts_with("Boss, as an admin, renamed "), "{e}");
    boss.patch(&note, json!({"name": "note.txt"})).await;
    // With a role of its own, it is one of the people who use the folder.
    let e = &w.admin.get("/api/v1/events?type=file.created").await["items"][0];
    assert_eq!(e["data"]["as_admin"], Value::Null, "{e}");
    let tools = boss.get("/api/v1/tools").await["tools"].to_string();
    assert!(tools.contains("\"download_file\"") && tools.contains("\"delete_entry\""));
    // Its browser sees them too, and its computers do not.
    let token = async |kind: &str| {
        let d = boss.post("/api/v1/devices", json!({"kind": kind, "name": kind})).await;
        w.admin.with(d["token"].as_str().unwrap())
    };
    let (page, computer) = (token("browser").await, token("sync").await);
    let link = page.post(&format!("{note}/link"), json!({})).await["path"].as_str().unwrap().to_string();
    assert_eq!(&w.admin.with("").raw("GET", &link, &[], "").await.body[..], b"private");
    assert_eq!(computer.call("GET", &w.at("/entries"), Value::Null).await.code(), "not_found");
    assert_eq!(computer.call("DELETE", &note, Value::Null).await.code(), "not_found");
    assert_eq!(computer.get("/api/v1/folders").await["items"], json!([]));
    // Whoever may only watch the server sees no files, and neither does an admin who is one no longer.
    w.admin.patch(&format!("/api/v1/keys/{boss_id}"), json!({"scopes": ["audit.read"]})).await;
    assert_eq!(page.call("GET", &w.at("/entries"), Value::Null).await.code(), "forbidden");
    assert_eq!(w.admin.with("").call("GET", &link, Value::Null).await.code(), "not_found");
    w.admin.patch(&format!("/api/v1/keys/{boss_id}"), json!({"scopes": ["admin"]})).await;

    // Rolling, with and without grace.
    let vera = viewer.get("/api/v1/self").await["key_id"].as_str().unwrap().to_string();
    let laptop = viewer.post("/api/v1/devices", json!({"kind": "sync", "name": "vera-laptop"})).await;
    let laptop_c = w.admin.with(laptop["token"].as_str().unwrap());
    let rolled = w.admin.post(&format!("/api/v1/keys/{vera}/roll"), json!({"grace_seconds": 60})).await;
    viewer.get("/api/v1/self").await;
    let second = w.admin.with(rolled["secret"].as_str().unwrap());
    let third = w.admin.post(&format!("/api/v1/keys/{vera}/roll"), json!({"revoke_devices": true})).await;
    for old in [&viewer, &second, &laptop_c] {
        assert_eq!(old.call("GET", "/api/v1/self", Value::Null).await.code(), "unauthorized");
    }
    let vera_c = w.admin.with(third["secret"].as_str().unwrap());

    // A handoff works once, for the right kind, and what came through it ends with its maker.
    let first = vera_c.post("/api/v1/devices", json!({"kind": "sync", "name": "one"})).await;
    let one = w.admin.with(first["token"].as_str().unwrap());
    assert_eq!(
        one.call("POST", "/api/v1/devices", json!({"kind": "sync", "name": "no"})).await.code(),
        "forbidden"
    );
    let code =
        one.post("/api/v1/handoff", json!({"kind": "sync"})).await["code"].as_str().unwrap().to_string();
    let by_code = w.admin.with(&code);
    assert_eq!(by_code.call("GET", "/api/v1/self", Value::Null).await.code(), "unauthorized");
    let two = w.admin.with(
        by_code.post("/api/v1/devices", json!({"kind": "sync", "name": "two"})).await["token"]
            .as_str()
            .unwrap(),
    );
    assert_eq!(
        by_code.call("POST", "/api/v1/devices", json!({"kind": "sync", "name": "three"})).await.code(),
        "unauthorized"
    );
    let two_id = two.get("/api/v1/self").await["device"]["device_id"].as_str().unwrap().to_string();
    assert_eq!(
        one.call("DELETE", &format!("/api/v1/devices/{two_id}"), Value::Null).await.code(),
        "forbidden"
    );
    let one_id = first["device_id"].as_str().unwrap();
    let unused = one.post("/api/v1/handoff", json!({"kind": "sync"})).await["code"].clone();
    let by_key = vera_c.post("/api/v1/handoff", json!({"kind": "sync"})).await["code"].clone();
    let gone = w.admin.delete(&format!("/api/v1/devices/{one_id}")).await;
    assert_eq!(gone["revoked"].as_array().unwrap().len(), 2);
    assert_eq!(two.call("GET", "/api/v1/self", Value::Null).await.code(), "unauthorized");

    // Codes that nobody used yet end with the device or the secret that made them.
    let late = async |code: &Value| {
        let c = w.admin.with(code.as_str().unwrap());
        c.call("POST", "/api/v1/devices", json!({"kind": "sync", "name": "late"})).await.code()
    };
    assert_eq!(late(&unused).await, "unauthorized");
    let link = vera_c.post(&format!("{note}/link"), json!({})).await["path"].as_str().unwrap().to_string();
    assert_eq!(vera_c.with("").raw("GET", &link, &[], "").await.status, 200);
    w.admin.post(&format!("/api/v1/keys/{vera}/roll"), json!({})).await;
    assert_eq!(late(&by_key).await, "unauthorized");
    assert_eq!(vera_c.with("").call("GET", &link, Value::Null).await.code(), "not_found");

    // Somebody has to be able to run the place.
    w.admin.delete(&format!("/api/v1/keys/{boss_id}")).await;
    let me = w.admin.get("/api/v1/self").await["key_id"].as_str().unwrap().to_string();
    assert_eq!(w.admin.call("DELETE", &format!("/api/v1/keys/{me}"), Value::Null).await.code(), "last_admin");
    assert_eq!(
        w.admin.call("PATCH", &format!("/api/v1/keys/{me}"), json!({"scopes": []})).await.code(),
        "last_admin"
    );

    // Every one of these is in the log, and no secret is.
    let log = w.admin.raw("GET", "/api/v1/events/export", &[], "").await;
    let log = String::from_utf8(log.body.to_vec()).unwrap();
    for t in [
        "key.created",
        "key.rolled",
        "device.registered",
        "device.revoked",
        "key.revoked",
        "auth.denied",
        "auth.used",
    ] {
        assert!(log.contains(&format!("\"type\":\"{t}\"")), "{t} is not in the log");
    }
    for p in ["trv_", "trd_", "trh_", "tre_", "trl_"] {
        assert!(!log.contains(p), "a secret is in the log");
    }
}

/// The link for the install command of many computers (docs/keys.md §4).
#[tokio::test(flavor = "multi_thread")]
async fn many_computers() {
    let w = World::new().await;
    let vera_c = w.key("Evidence room", "editor").await;
    let vera = vera_c.get("/api/v1/self").await["key_id"].as_str().unwrap().to_string();
    // One link connects many computers, and does nothing else.
    let made = w.admin.post(&format!("/api/v1/keys/{vera}/deploy-link"), json!({})).await;
    let code = made["link"].as_str().unwrap().split("key=").nth(1).unwrap().to_string();
    let deploy = w.admin.with(&code);
    for what in ["/api/v1/self", "/api/v1/folders", "/api/v1/devices"] {
        assert_eq!(deploy.call("GET", what, Value::Null).await.code(), "unauthorized");
    }
    let page = json!({"kind": "browser", "name": "a page"});
    assert_eq!(deploy.call("POST", "/api/v1/devices", page).await.code(), "invalid_request");
    let mut fleet = vec![];
    for name in ["pc-1", "pc-2"] {
        let d = deploy.post("/api/v1/devices", json!({"kind": "sync", "name": name, "shared": true})).await;
        fleet.push(w.admin.with(d["token"].as_str().unwrap()));
        assert_eq!(fleet.last().unwrap().get("/api/v1/self").await["key_id"], vera);
    }
    assert!(w.admin.get(&format!("/api/v1/keys/{vera}")).await["deploy_link_since"].is_string());
    let path = format!("/api/v1/keys/{vera}/deploy-link");
    assert_eq!(vera_c.call("POST", &path, json!({})).await.code(), "forbidden");
    let more = async |code: &str| {
        let c = w.admin.with(code);
        c.call("POST", "/api/v1/devices", json!({"kind": "sync", "name": "pc-3"})).await.code()
    };
    let next = w.admin.post(&path, json!({})).await["link"].as_str().unwrap().to_string();
    assert_eq!(more(&code).await, "unauthorized", "the link before still works");
    w.admin.delete(&path).await;
    assert_eq!(more(next.split("key=").nth(1).unwrap()).await, "unauthorized", "it still works");
    // What it connected stays.
    fleet[0].get("/api/v1/self").await;

    // Whoever cuts off all computers of a key means those that come back with the link too.
    let last = w.admin.post(&path, json!({})).await["link"].as_str().unwrap().to_string();
    w.admin.post(&format!("/api/v1/keys/{vera}/roll"), json!({"revoke_devices": true})).await;
    assert_eq!(more(last.split("key=").nth(1).unwrap()).await, "unauthorized", "it survives the cut");
    let log = w.admin.raw("GET", "/api/v1/events/export", &[], "").await;
    let log = String::from_utf8(log.body.to_vec()).unwrap();
    assert!(log.contains("\"type\":\"key.deploy_link\"") && !log.contains("tre_"));
}

/// What apps of other versions rely on (docs/protocol.md §12).
#[tokio::test(flavor = "multi_thread")]
async fn other_versions() {
    let w = World::new().await;
    let new = w.admin.call("GET", "/api/v2/self", Value::Null).await;
    assert_eq!((new.status, new.code().as_str()), (426, "unsupported_version"));
    let unknown = w.admin.call("GET", "/api/v1/something-new", Value::Null).await;
    assert_eq!((unknown.status, unknown.code().as_str()), (404, "not_found"));
    // Apps in use know it by these words.
    assert_eq!(unknown.json()["error"]["message"], "There is nothing at this address.");

    // The server notices when an app has updated itself, and no browser passes for one.
    let about = json!({"kind": "sync", "name": "laptop", "app_version": "0.3.0"});
    let laptop = w.admin.post("/api/v1/devices", about).await;
    let me = w.admin.with(laptop["token"].as_str().unwrap());
    w.db().execute("UPDATE device SET last_seen_at=0 WHERE kind='sync'", []).unwrap();
    me.raw("GET", "/api/v1/self", &[("user-agent", "Trove/0.4.0")], "").await;
    let version = || {
        let q = "SELECT app_version FROM device WHERE kind='sync'";
        w.db().query_row(q, [], |r| r.get::<_, String>(0)).unwrap()
    };
    until("the new version is noted", || version() == "0.4.0").await;
    w.db().execute("UPDATE device SET last_seen_at=0 WHERE kind='sync'", []).unwrap();
    me.raw("GET", "/api/v1/self", &[("user-agent", "Mozilla/5.0")], "").await;
    let seen = "SELECT last_seen_at>0 FROM device WHERE kind='sync'";
    until("it was seen", || w.db().query_row(seen, [], |r| r.get(0)).unwrap()).await;
    assert_eq!(version(), "0.4.0");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_key_comes_back() {
    let mut w = World::new().await;
    let vera = w.key("Vera", "viewer").await;
    let id = vera.get("/api/v1/self").await["key_id"].as_str().unwrap().to_string();
    let laptop = vera.post("/api/v1/devices", json!({"kind": "sync", "name": "vera-laptop"})).await;
    let laptop = laptop["token"].as_str().unwrap().to_string();
    let nobody = w.admin.with("");
    let r = nobody.post("/api/v1/key-requests", json!({"name": "Vera"})).await;
    let (request, token) = (r["request_id"].as_str().unwrap(), json!({"token": r["token"]}));
    let approve = format!("/api/v1/key-requests/{request}/approve");
    let claim = "/api/v1/key-requests/claim";
    assert_eq!(nobody.post(claim, token.clone()).await, json!({"state": "waiting"}));

    // Only an admin sees it, and never the code. A wrong code gets nowhere.
    assert_eq!(vera.call("GET", "/api/v1/key-requests", Value::Null).await.code(), "forbidden");
    let list = w.admin.get("/api/v1/key-requests").await;
    assert_eq!(list["items"][0]["name"], "Vera");
    assert!(list["items"][0].get("code").is_none() && list["items"][0].get("token").is_none());
    let code = r["code"].as_str().unwrap();
    let wrong = if code == "000000" { "000001" } else { "000000" };
    let ask = json!({"key_id": id, "code": wrong});
    assert_eq!(w.admin.call("POST", &approve, ask).await.code(), "invalid_request");
    let spaced = json!({"key_id": id, "code": format!("{} {}", &code[..3], &code[3..])});
    assert_eq!(vera.call("POST", &approve, spaced.clone()).await.code(), "forbidden");

    // It waits through a restart. Until the new key is collected, the old one works.
    w.restart().await;
    let (nobody, vera) = (w.admin.with(""), w.admin.with(&vera.token));
    w.admin.post(&approve, spaced.clone()).await;
    assert_eq!(w.admin.call("POST", &approve, spaced).await.code(), "not_found");
    vera.get("/api/v1/self").await;
    let v = nobody.post(claim, token.clone()).await;
    assert_eq!((&v["state"], &v["key_id"]), (&json!("approved"), &json!(id)));
    let new = w.admin.with(v["secret"].as_str().unwrap());
    assert_eq!(new.get("/api/v1/self").await["label"], "Vera");
    assert_eq!(vera.call("GET", "/api/v1/self", Value::Null).await.code(), "unauthorized");
    w.admin.with(&laptop).get("/api/v1/self").await;

    // A refused one is over, and nobody can pile them up.
    let r = nobody.post("/api/v1/key-requests", json!({"name": "Mallory"})).await;
    w.admin.delete(&format!("/api/v1/key-requests/{}", r["request_id"].as_str().unwrap())).await;
    let over = nobody.call("POST", claim, json!({"token": r["token"]})).await;
    assert_eq!(over.code(), "unauthorized");
    let mut last = String::new();
    for _ in 0..6 {
        last = nobody.call("POST", "/api/v1/key-requests", json!({"name": "Mallory"})).await.code();
    }
    assert_eq!(last, "rate_limited");
}

#[tokio::test(flavor = "multi_thread")]
async fn guessing_is_slowed_down() {
    let w = World::new().await;
    let bad = w.admin.with("trv_000g40r40m30e209185gr38e1w8124gk8rr8");
    let mut last = String::new();
    for _ in 0..11 {
        last = bad.call("GET", "/api/v1/self", Value::Null).await.code();
    }
    assert_eq!(last, "rate_limited");
    // Whoever has a good key gets in all the same, and what takes short codes stays closed.
    w.admin.get("/api/v1/self").await;
    let ask = |v: Value| bad.call("POST", "/api/v1/key-requests", v);
    assert_eq!(ask(json!({"name": "Sam"})).await.code(), "rate_limited");
}

/// What somebody can send who has not signed in.
#[tokio::test(flavor = "multi_thread")]
async fn strangers_send_little() {
    let w = World::new().await;
    let nobody = w.admin.with("");
    let long = "a".repeat(70_000);
    let a = nobody.call("POST", "/api/v1/key-requests", json!({"name": long})).await;
    assert_eq!(a.code(), "too_large");
    // The same is no trouble from somebody with a key.
    let a = w.admin.call("POST", "/api/v1/folders", json!({"name": long})).await;
    assert_eq!(a.code(), "invalid_request");
}

/// What a page may do that the app on a computer opened: no more than the computer.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_from_a_computer() {
    let w = World::new().await;
    let sam = w.key("Sam", "editor").await;
    let computer = async |name: &str| {
        let v = sam.post("/api/v1/devices", json!({"kind": "sync", "name": name})).await;
        (sam.with(v["token"].as_str().unwrap()), v["device_id"].as_str().unwrap().to_string())
    };
    let (one, _) = computer("one").await;
    let (two, two_id) = computer("two").await;
    let link = one.post("/api/v1/handoff", json!({"kind": "browser"})).await["link"].clone();
    let code = link.as_str().unwrap().split_once("code=").unwrap().1.to_string();
    let v = sam.with(&code).post("/api/v1/devices", json!({"kind": "browser", "name": "page"})).await;
    let page = sam.with(v["token"].as_str().unwrap());
    page.get(&w.at("/entries")).await;
    let cut = |id: &str| format!("/api/v1/devices/{id}");
    assert_eq!(page.call("DELETE", &cut(&two_id), Value::Null).await.code(), "forbidden");
    assert_eq!(page.call("POST", "/api/v1/self/code", json!({})).await.code(), "invalid_request");
    two.get("/api/v1/self").await;
    page.delete(&cut(v["device_id"].as_str().unwrap())).await;
    // With the key itself, all of this works.
    sam.delete(&cut(&two_id)).await;
    sam.post("/api/v1/self/code", json!({})).await;
}

/// What was removed for good does not come back while the disk is still busy removing it.
#[tokio::test(flavor = "multi_thread")]
async fn for_good_means_at_once() {
    let w = World::new().await;
    let a = &w.admin;
    let put = a.raw("PUT", &w.at("/files?path=/x.txt"), &[], "secret").await.json();
    let id = put["entry"]["entry_id"].as_str().unwrap().to_string();
    until("it is on the disk", || w.files().join("x.txt").exists()).await;
    let c = w.db();
    c.busy_timeout(std::time::Duration::from_secs(10)).unwrap();
    let count = |c: &rusqlite::Connection, t: &str| -> i64 {
        c.query_row(&format!("SELECT count(*) FROM {t} WHERE entry_id=?1"), [&id], |r| r.get(0)).unwrap()
    };
    until("the database knows", || count(&c, "library") == 1).await;
    c.execute("CREATE TEMP TABLE was AS SELECT * FROM main.library WHERE entry_id=?1", [&id]).unwrap();
    let at = w.at(&format!("/entries/{id}"));
    a.delete(&at).await;
    a.post(&format!("{at}/restore"), json!({})).await;
    until("it is back", || w.files().join("x.txt").exists() && count(&c, "library") == 1).await;
    a.delete(&at).await;
    until("it went", || !w.files().join("x.txt").exists() && count(&c, "library") == 0).await;
    a.delete(&format!("{at}/trash")).await;
    // As it is on a slow disk.
    c.execute("INSERT INTO main.library SELECT * FROM was", []).unwrap();
    assert_eq!(a.call("POST", &format!("{at}/restore"), json!({})).await.code(), "gone");
}

#[tokio::test(flavor = "multi_thread")]
async fn repeats_are_harmless() {
    let w = World::new().await;
    let k = ulid();
    let body = serde_json::to_vec(&json!({"label": "Once"})).unwrap();
    let a = w.admin.raw("POST", "/api/v1/keys", &[("idempotency-key", &k)], body.clone()).await.json();
    let b = w.admin.raw("POST", "/api/v1/keys", &[("idempotency-key", &k)], body).await.json();
    assert_eq!(a["key_id"], b["key_id"]);
    assert!(a["secret"].is_string() && b.get("secret").is_none() && b.get("pairing_link").is_none());
    let other = w.admin.raw("POST", "/api/v1/keys", &[("idempotency-key", &k)], r#"{"label":"Other"}"#).await;
    assert_eq!(other.code(), "request_reused");
    let old = id::new("", now_ms() - 8 * 86_400_000);
    assert_eq!(
        w.admin.raw("POST", "/api/v1/keys", &[("idempotency-key", &old)], "{}").await.code(),
        "request_expired"
    );

    // A refusal is repeated too, even when it would succeed by now.
    w.admin.raw("PUT", &w.at("/files?path=/d/a.txt"), &[], "a").await;
    let d = w.admin.get(&w.at("/entries")).await["items"][0]["entry_id"].as_str().unwrap().to_string();
    let k = ulid();
    let path = w.at(&format!("/entries/{d}"));
    assert_eq!(w.admin.raw("DELETE", &path, &[("idempotency-key", &k)], "").await.code(), "not_empty");
    w.admin.delete(&format!("{path}?recursive=true")).await;
    assert_eq!(w.admin.raw("DELETE", &path, &[("idempotency-key", &k)], "").await.code(), "not_empty");
}

#[tokio::test(flavor = "multi_thread")]
async fn versions_have_numbers() {
    let w = World::new().await;
    let a = &w.admin;
    let save = async |base: &str, body: &'static str| {
        let q = if base.is_empty() { String::new() } else { format!("&base_content={base}") };
        let r = a.raw("PUT", &w.at(&format!("/files?path=/plan.txt{q}")), &[], body).await.json();
        assert_eq!(r["status"], "applied", "{r}");
        (
            r["entry"]["entry_id"].as_str().unwrap().to_string(),
            r["entry"]["content_hash"].as_str().unwrap().to_string(),
        )
    };
    let (id, h1) = save("", "one").await;
    let (_, h2) = save(&h1, "two").await;
    let entry = w.at(&format!("/entries/{id}"));
    // Neither a new name nor a stay in the trash makes a version.
    a.patch(&entry, json!({"name": "plans.txt"})).await;
    a.delete(&entry).await;
    let v = a.get(&format!("{entry}/versions")).await;
    assert_eq!((v["current"].is_null(), v["items"][0]["number"].as_i64()), (true, Some(2)));
    a.post(&format!("{entry}/restore"), json!({})).await;
    a.patch(&entry, json!({"name": "plan.txt"})).await;
    let v = a.get(&format!("{entry}/versions")).await;
    assert_eq!(numbers(&v), (2, vec![1]), "{v}");
    assert_eq!((v["current"]["key_label"].as_str(), v["current"]["size"].as_i64()), (Some("Sam"), Some(3)));
    assert!(v["items"][0]["saved_at"].as_str() <= v["current"]["saved_at"].as_str());
    save(&h2, "three").await;

    // Going back keeps what was there, and says where the content is from.
    let v = a.get(&format!("{entry}/versions")).await;
    assert_eq!(numbers(&v), (3, vec![2, 1]));
    let first = v["items"][1]["version_id"].as_str().unwrap();
    a.post(&format!("{entry}/restore"), json!({"version_id": first})).await;
    let v = a.get(&format!("{entry}/versions")).await;
    assert_eq!(numbers(&v), (4, vec![3, 2, 1]));
    assert_eq!(
        (v["current"]["restored_from"].as_i64(), &v["items"][0]["restored_from"]),
        (Some(1), &Value::Null)
    );
    let third = v["items"][0]["version_id"].as_str().unwrap().to_string();
    until("the file is as it was", || fs::read(w.files().join("plan.txt")).is_ok_and(|d| d == b"one")).await;
    assert_eq!(a.raw("GET", &format!("{entry}/content?version_id={third}"), &[], "").await.body, "three");
}

/// The number of the current version, and those of the old ones.
fn numbers(v: &Value) -> (i64, Vec<i64>) {
    let old = v["items"].as_array().unwrap().iter().map(|i| i["number"].as_i64().unwrap()).collect();
    (v["current"]["number"].as_i64().unwrap(), old)
}

/// An admin finds everybody's files and may change them. What people had themselves stays for its full time.
#[tokio::test(flavor = "multi_thread")]
async fn an_admin_works_with_all_files() {
    let mut w = World::new().await;
    let sam = w.admin.clone();
    let boss = sam.post("/api/v1/keys", json!({"label": "Boss", "scopes": ["admin"]})).await;
    let boss = sam.with(boss["secret"].as_str().unwrap());
    let nia = sam.post("/api/v1/keys", json!({"label": "Nia", "scopes": ["folders.create"]})).await;
    let (nia_id, nia) = (nia["key_id"].as_str().unwrap(), sam.with(nia["secret"].as_str().unwrap()));
    let own = nia.post("/api/v1/folders", json!({"name": "Nia’s"})).await;
    let own = own["folder_id"].as_str().unwrap();
    w.ready(own).await;
    let put = async |c: &common::Client, folder: &str, q: &str, body: &str| {
        c.raw("PUT", &format!("/api/v1/folders/{folder}/files?path={q}"), &[], body.to_string()).await.json()
    };
    put(&sam, &w.folder, "/Trip/Plan.md", "Sam’s plan").await;
    put(&nia, own, "/plan.txt", "Nia’s plan, which is longer").await;
    put(&nia, own, "/a_b.jpg", "no picture").await;

    // By name, owner, kind, size, time and who changed it, page by page.
    let find = async |q: &str| {
        let v = boss.get(&format!("/api/v1/files?{q}")).await;
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap().into())
            .collect::<Vec<String>>()
    };
    assert_eq!(find("q=PLAN").await, ["plan.txt", "Plan.md"]);
    assert_eq!(find("q=plan&sort=size").await, ["plan.txt", "Plan.md"]);
    assert_eq!(find(&format!("owner={nia_id}&sort=name")).await, ["a_b.jpg", "plan.txt"]);
    assert_eq!(find(&format!("changed_by={nia_id}&kind=picture")).await, ["a_b.jpg"]);
    assert_eq!(find(&format!("folder_id={}&kind=document", w.folder)).await, ["Plan.md"]);
    let sam_id = sam.get("/api/v1/self").await["key_id"].as_str().unwrap().to_string();
    assert_eq!(find(&format!("q=plan&owner={nia_id}&owner={sam_id}")).await, ["plan.txt", "Plan.md"]);
    assert_eq!(find("owner=nobody").await, [""; 0]);
    assert_eq!(find("min_size=20").await, ["plan.txt"]);
    assert_eq!(find("since=2100-01-01T00:00:00Z").await, [""; 0]);
    let v = boss.get("/api/v1/files?q=plan&limit=1").await;
    assert_eq!(v["items"][0]["changed_by"]["key_label"], "Nia");
    assert_eq!((v["items"][0]["folder_name"].as_str(), v["next"].as_str()), (Some("Nia’s"), Some("1")));
    let v = boss.get("/api/v1/files?q=plan&limit=1&page=1").await;
    assert_eq!((v["items"][0]["path"].as_str(), v["next"].as_str()), (Some("/Trip/Plan.md"), None));
    assert_eq!(boss.call("GET", "/api/v1/files?page=x", Value::Null).await.code(), "invalid_request");
    assert_eq!(nia.call("GET", "/api/v1/files?q=plan", Value::Null).await.code(), "forbidden");

    // More about a directory and what is in it.
    let v = boss.get(&w.at("/entries?changes=true")).await;
    assert_eq!(v["items"][0]["changed_by"]["key_label"], "Sam");
    let trip = w.at(&format!("/entries/{}?totals=true", v["items"][0]["entry_id"].as_str().unwrap()));
    assert_eq!(boss.get(&trip).await["totals"], json!({"files": 1, "size": 12}));

    // Sam saves, then the admin does twice in the same hour. Days later Sam's own last version is still there.
    let mut r = put(&sam, &w.folder, "/plan.txt", "mine").await;
    for (who, text) in [(&sam, "mine too"), (&boss, "the admin's"), (&boss, "the admin's again")] {
        let q = format!("/plan.txt&base_content={}", r["entry"]["content_hash"].as_str().unwrap());
        r = put(who, &w.folder, &q, text).await;
        assert_eq!(r["status"], "applied", "{r}");
    }
    let id = r["entry"]["entry_id"].as_str().unwrap();
    let kept = w.files().join(".trove/versions");
    until("all of them are kept", || fs::read_dir(&kept).is_ok_and(|d| d.count() == 3)).await;
    let c = w.db();
    let day = trove_server::config::DAY;
    c.execute("UPDATE change SET at=at/?1*?1-3*?1+seq WHERE entry_id=?2", rusqlite::params![day, id])
        .unwrap();
    c.execute(
        "UPDATE version SET superseded_at=superseded_at-3*?1 WHERE entry_id=?2",
        rusqlite::params![day, id],
    )
    .unwrap();
    drop(c);
    // It does not matter that the admin is one no longer.
    let boss_id = boss.get("/api/v1/self").await["key_id"].as_str().unwrap().to_string();
    sam.patch(&format!("/api/v1/keys/{boss_id}"), json!({"scopes": []})).await;
    w.restart().await;
    until("the first one is gone", || fs::read_dir(&kept).unwrap().count() == 2).await;
    let v = w.admin.get(&w.at(&format!("/entries/{id}/versions"))).await;
    assert_eq!(numbers(&v), (4, vec![3, 2]), "{v}");
    assert_eq!(v["items"][1]["key_label"], "Sam");
}

/// A file that is saved often keeps fewer versions the older they get.
#[tokio::test(flavor = "multi_thread")]
async fn old_versions_thin_out() {
    let mut w = World::new().await;
    let mut base = String::new();
    let mut id = String::new();
    for i in 0..6 {
        let q = if base.is_empty() { String::new() } else { format!("&base_content={base}") };
        let r = w
            .admin
            .raw("PUT", &w.at(&format!("/files?path=/log.txt{q}")), &[], format!("save {i}"))
            .await
            .json();
        base = r["entry"]["content_hash"].as_str().unwrap().into();
        id = r["entry"]["entry_id"].as_str().unwrap().into();
    }
    let kept = w.files().join(".trove/versions");
    until("all of them are kept", || fs::read_dir(&kept).unwrap().count() == 5).await;
    // Three days pass: three saves in one hour, and two in the next.
    let day = trove_server::config::DAY;
    let hour = day / 24;
    let c = w.db();
    let seqs: Vec<i64> = c
        .prepare("SELECT seq FROM version ORDER BY seq")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let now: i64 = c.query_row("SELECT max(superseded_at) FROM version", [], |r| r.get(0)).unwrap();
    let start = (now - 3 * day) / hour * hour;
    for (seq, after) in seqs.iter().zip([1, 2, 3, 61, 62]) {
        let at = start + after * 60_000;
        c.execute("UPDATE change SET at=?1 WHERE seq=?2", [at, *seq]).unwrap();
        c.execute("UPDATE version SET superseded_at=?1 WHERE seq=?2", [at + 60_000, *seq]).unwrap();
    }
    drop(c);
    w.restart().await;
    until("the ones in between are gone", || fs::read_dir(&kept).unwrap().count() == 2).await;
    let v = w.admin.get(&w.at(&format!("/entries/{id}/versions"))).await;
    assert_eq!(numbers(&v), (6, vec![5, 3]));
    let e = w.admin.get("/api/v1/events?type=file.purged").await;
    assert_eq!(
        (e["items"][0]["data"]["cause"].as_str(), e["items"][0]["data"]["versions"].as_i64()),
        (Some("thinned"), Some(3))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn files_through_the_api() {
    let w = World::new().await;
    let a = &w.admin;
    let up = |path: &str, base: &str, body: &'static str| {
        let q = if base.is_empty() { String::new() } else { format!("&base_content={base}") };
        (w.at(&format!("/files?path={path}{q}")), body)
    };
    let (p, b) = up("/Notes/a%20b.txt", "", "one");
    let v = a.raw("PUT", &p, &[], b).await.json();
    assert_eq!(v["status"], "applied");
    let (id, h1) = (
        v["entry"]["entry_id"].as_str().unwrap().to_string(),
        v["entry"]["content_hash"].as_str().unwrap().to_string(),
    );
    let on_disk = w.files().join("Notes/a b.txt");
    until("the file is on disk", || fs::read(&on_disk).is_ok_and(|d| d == b"one")).await;

    // Replacing with the right base keeps a version, and without it a copy.
    let (p, b) = up("/Notes/a%20b.txt", &h1, "two");
    assert_eq!(a.raw("PUT", &p, &[], b).await.json()["status"], "applied");
    let (p, b) = up("/Notes/a%20b.txt", &h1, "three");
    let v = a.raw("PUT", &p, &[], b).await.json();
    assert_eq!(
        (v["status"].as_str(), v["copy"]["name"].as_str()),
        (Some("conflict_won"), Some("a b (conflict copy).txt"))
    );
    let versions = a.get(&w.at(&format!("/entries/{id}/versions"))).await;
    assert_eq!(versions["items"][0]["content_hash"], h1.as_str());
    // The second one lives on beside this file, so its number is skipped.
    assert_eq!(numbers(&versions), (3, vec![1]));
    until("both are on disk", || {
        fs::read(&on_disk).is_ok_and(|d| d == b"three")
            && fs::read(w.files().join("Notes/a b (conflict copy).txt")).is_ok_and(|d| d == b"two")
    })
    .await;

    // Reading, with ranges and conditions.
    let content = w.at(&format!("/entries/{id}/content"));
    let r = a.raw("GET", &content, &[("range", "bytes=1-2")], "").await;
    assert_eq!((r.status, &r.body[..], r.header("content-range")), (206, &b"hr"[..], "bytes 1-2/5"));
    let r = a.raw("GET", &content, &[], "").await;
    assert_eq!((&r.body[..], r.header("content-length")), (&b"three"[..], "5"));
    assert!(r.header("content-disposition").starts_with("attachment; filename=\"a b.txt\""));
    assert_eq!(a.raw("GET", &content, &[("if-none-match", r.header("etag"))], "").await.status, 304);
    assert_eq!(a.raw("GET", &content, &[("range", "bytes=9-")], "").await.status, 416);
    let r = a.raw("HEAD", &content, &[], "").await;
    assert_eq!((r.status, r.body.len(), r.header("content-length")), (200, 0, "5"));
    let v1 = versions["items"][0]["version_id"].as_str().unwrap();
    until("the old version is kept", || w.files().join(".trove/versions").join(v1).exists()).await;
    assert_eq!(&a.raw("GET", &format!("{content}?version_id={v1}"), &[], "").await.body[..], b"one");

    // Renaming, clashing, listing and searching.
    let entry = w.at(&format!("/entries/{id}"));
    assert_eq!(
        a.call("PATCH", &entry, json!({"name": "A B (conflict copy).TXT"})).await.code(),
        "name_taken"
    );
    assert_eq!(a.call("PATCH", &entry, json!({"name": "a/b"})).await.code(), "invalid_request");
    let moved = a.patch(&entry, json!({"name": "c.txt", "parent_id": null})).await;
    assert_eq!(moved["path"], "/c.txt");
    until("it moved on disk", || w.files().join("c.txt").exists() && !on_disk.exists()).await;
    for i in 0..5 {
        a.raw("PUT", &w.at(&format!("/files?path=/many/n{i}.txt")), &[], format!("{i}")).await;
    }
    let mut names = Vec::new();
    let mut page = String::new();
    loop {
        let v = a.get(&w.at(&format!("/entries?path=/many&limit=2{page}"))).await;
        names.extend(v["items"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap().to_string()));
        match v["next"].as_str() {
            Some(n) => page = format!("&page={}", trove_server::http::percent_encode(n)),
            None => break,
        }
    }
    assert_eq!(names, ["n0.txt", "n1.txt", "n2.txt", "n3.txt", "n4.txt"]);
    let found = a.get(&w.at("/entries?recursive=true&q=N3")).await;
    assert_eq!(
        (found["items"].as_array().unwrap().len(), &found["items"][0]["path"]),
        (1, &json!("/many/n3.txt"))
    );

    // The trash.
    let many = a.get(&w.at("/entries")).await["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == "many")
        .unwrap()["entry_id"]
        .as_str()
        .unwrap()
        .to_string();
    let many = w.at(&format!("/entries/{many}"));
    assert_eq!(a.call("DELETE", &many, Value::Null).await.code(), "not_empty");
    assert_eq!(a.delete(&format!("{many}?recursive=true")).await["deleted"], 6);
    until("it is gone from disk", || !w.files().join("many").exists()).await;
    let trash = a.get(&w.at("/entries?deleted=true")).await;
    assert_eq!((trash["items"].as_array().unwrap().len(), &trash["items"][0]["name"]), (1, &json!("many")));
    assert_eq!(a.post(&format!("{many}/restore"), json!({})).await["restored"], 6);
    until("it is back", || fs::read(w.files().join("many/n4.txt")).is_ok_and(|d| d == b"4")).await;
    a.delete(&format!("{many}?recursive=true")).await;
    let purged = a.delete(&format!("{many}/trash")).await;
    assert!(purged["versions"].as_i64().unwrap() >= 5, "{purged}");
    // The directory itself can still come back, but nothing of what was in it.
    let back = a.post(&format!("{many}/restore"), json!({})).await;
    assert_eq!((back["restored"].as_i64(), back["not_recoverable"].as_i64()), (Some(1), Some(5)));

    // An old version made current.
    let v = a.post(&w.at(&format!("/entries/{id}/restore")), json!({"version_id": v1})).await;
    assert_eq!(v["content_hash"], h1.as_str());
    until("the old content is back", || fs::read(w.files().join("c.txt")).is_ok_and(|d| d == b"one")).await;

    let e = a.get("/api/v1/events?type=file.*&q=c.txt").await;
    assert_eq!(e["items"][0]["type"], "file.restored");
}

/// A new file is moved into place before the database says so. Reading it in between has to work.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_on_the_move_can_be_read() {
    let w = World::new().await;
    let c = w.computer("laptop").await;
    let (content, _) = c.upload(&w.folder, b"moving").await;
    let part = w.files().join(format!(".trove/staging/{}.part", content.hash));
    let away = part.with_extension("away");
    fs::rename(&part, &away).unwrap();
    let back = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(600));
        fs::rename(&away, &part).unwrap();
    });
    let r = c.raw("GET", &w.at(&format!("/contents/{}", content.hash)), &[], "").await;
    back.join().unwrap();
    assert_eq!((r.status, &r.body[..]), (200, &b"moving"[..]));

    // A file that was just replaced is known to be an old version a moment before it is known to be in place.
    let r = w.admin.raw("PUT", &w.at("/files?path=/a.txt"), &[], "old").await.json();
    let (id, old) = (r["entry"]["entry_id"].as_str().unwrap(), r["entry"]["content_hash"].as_str().unwrap());
    w.admin.raw("PUT", &w.at(&format!("/files?path=/a.txt&base_content={old}")), &[], "new").await;
    let placed = "SELECT count(*) FROM version WHERE placed=1";
    until("the old one is kept", || w.db().query_row(placed, [], |r| r.get::<_, i64>(0)).unwrap() == 1).await;
    let v = w.admin.get(&w.at(&format!("/entries/{id}/versions"))).await["items"][0]["version_id"].clone();
    w.db().execute("UPDATE version SET placed=0", []).unwrap();
    let c = w.db();
    let back = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(600));
        c.execute("UPDATE version SET placed=1", []).unwrap();
    });
    let at = w.at(&format!("/entries/{id}/content?version_id={}", v.as_str().unwrap()));
    let r = w.admin.raw("GET", &at, &[], "").await;
    back.join().unwrap();
    assert_eq!((r.status, &r.body[..]), (200, &b"old"[..]));
}

#[tokio::test(flavor = "multi_thread")]
async fn links_for_browsers() {
    let w = World::new().await;
    let a = &w.admin;
    let anyone = a.with("");
    a.raw("PUT", &w.at("/files?path=/d/evil.html"), &[], "<script>alert(1)</script>").await;
    a.raw("PUT", &w.at("/files?path=/d/sub/%C3%BC.bin"), &[], vec![7u8; 5000]).await;
    a.post(&w.at("/entries"), json!({"path": "/d/empty"})).await;
    let d = a.get(&w.at("/entries")).await["items"][0]["entry_id"].as_str().unwrap().to_string();
    let html =
        a.get(&w.at("/entries?path=/d&q=evil")).await["items"][0]["entry_id"].as_str().unwrap().to_string();

    let l = a.post(&w.at(&format!("/entries/{html}/link")), json!({"inline": true})).await;
    let r = anyone.raw("GET", l["path"].as_str().unwrap(), &[], "").await;
    assert_eq!(r.header("content-type"), "text/plain; charset=utf-8");
    assert!(r.header("content-security-policy").contains("sandbox"));
    let l = a.post(&w.at(&format!("/entries/{html}/link")), json!({})).await;
    let saved = anyone.raw("GET", l["path"].as_str().unwrap(), &[], "").await;
    assert!(saved.header("content-disposition").starts_with("attachment"));
    assert_eq!(
        anyone.call("GET", "/c/trl_000g40r40m30e209185gr38e1w8124gk8rr8/x", Value::Null).await.code(),
        "not_found"
    );

    // A directory comes as a zip that ordinary tools accept.
    let l = a.post(&w.at(&format!("/entries/{d}/link")), json!({})).await;
    assert!(l["url"].as_str().unwrap().starts_with("https://nas.test"));
    let z = anyone.raw("GET", l["path"].as_str().unwrap(), &[], "").await;
    let file = w.dir.0.join("d.zip");
    fs::write(&file, &z.body).unwrap();
    let out = std::process::Command::new("python3")
        .args(["-c", "import sys,zipfile\nz=zipfile.ZipFile(sys.argv[1]); assert z.testzip() is None\nprint('\\n'.join(sorted(f'{i.filename} {i.file_size}' for i in z.infolist())))"])
        .arg(&file)
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "d/empty/ 0\nd/evil.html 25\nd/sub/ü.bin 5000",
        "{out:?}"
    );

    // Several things come as one zip, also when they have the same name.
    a.raw("PUT", &w.at("/files?path=/evil.html"), &[], "other").await;
    let top = a.get(&w.at("/entries?q=evil")).await["items"][0]["entry_id"].as_str().unwrap().to_string();
    let l = a.post(&w.at(&format!("/entries/{top}/link")), json!({"also": [html, d]})).await;
    let z = anyone.raw("GET", l["path"].as_str().unwrap(), &[], "").await;
    fs::write(&file, &z.body).unwrap();
    let out = std::process::Command::new("python3")
        .args(["-c", "import sys,zipfile\nz=zipfile.ZipFile(sys.argv[1]); assert z.testzip() is None\nprint('\\n'.join(sorted(f'{i.filename} {i.file_size}' for i in z.infolist())))"])
        .arg(&file)
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "d/empty/ 0\nd/evil.html 25\nd/sub/ü.bin 5000\nevil (2).html 25\nevil.html 5",
        "{out:?}"
    );
    let r = a.call("POST", &w.at(&format!("/entries/{top}/link")), json!({"also": ["ent_nothing"]})).await;
    assert_eq!(r.code(), "not_found");

    // A link ends with the device that made it.
    let c = w.computer("laptop").await;
    let l = c.post(&w.at(&format!("/entries/{html}/link")), json!({})).await;
    assert_eq!(anyone.raw("GET", l["path"].as_str().unwrap(), &[], "").await.status, 200);
    let me = c.get("/api/v1/self").await["device"]["device_id"].as_str().unwrap().to_string();
    c.delete(&format!("/api/v1/devices/{me}")).await;
    assert_eq!(anyone.raw("GET", l["path"].as_str().unwrap(), &[], "").await.status, 404);
}

#[tokio::test(flavor = "multi_thread")]
async fn syncing_a_computer() {
    let mut w = World::new().await;
    let c = w.computer("laptop").await;
    // Three blocks, the last one short.
    let mut data = vec![1u8; 2 * BLOCK_SIZE + 10];
    data[BLOCK_SIZE] = 9;
    let (big, needed) = c.upload(&w.folder, &data).await;
    assert_eq!(needed, json!([[0, 2]]));
    let (small, _) = c.upload(&w.folder, b"hello\n").await;
    let (empty, needed) = c.upload(&w.folder, b"").await;
    assert_eq!(needed, json!([]));

    // Bad blocks are refused, and so are blocks for nothing.
    let other = Content::of(b"other!");
    let mut bad = Vec::new();
    frame::write(&mut bad, &other.hash, 0, Some(b"other!"));
    assert_eq!(c.raw("POST", &w.at("/blocks"), &[], bad).await.code(), "not_found");
    let missing = Content::of(b"abcdef");
    c.post(
        &w.at("/uploads"),
        json!({"contents": [{"content_hash": missing.hash, "size": 6, "blocks": missing.blocks}]}),
    )
    .await;
    let mut bad = Vec::new();
    frame::write(&mut bad, &missing.hash, 0, Some(b"abcdeX"));
    assert_eq!(c.raw("POST", &w.at("/blocks"), &[], bad).await.code(), "block_mismatch");

    let t = format(now_ms() - 5_000_000);
    let file = |id: &str, parent: Value, name: &str, x: &Content| {
        json!({"op": "create", "entry_id": id, "type": "file", "parent_id": parent, "name": name, "size": x.size, "mtime": t,
            "content_hash": x.hash, "blocks": x.blocks})
    };
    let ids: Vec<String> = (0..5).map(|_| id::new("ent_", now_ms())).collect();
    let batch = json!({"batch": 7, "ops": [
        {"op": "create", "entry_id": ids[0], "type": "dir", "parent_id": null, "name": "Films"},
        file(&ids[1], json!(ids[0]), "big.mkv", &big), file(&ids[2], json!(null), "hello.txt", &small),
        file(&ids[3], json!(null), "empty", &empty), file(&ids[4], json!(null), "missing", &missing),
    ]});
    let body = serde_json::to_vec(&batch).unwrap();
    // A key cannot submit; only a registered device can.
    assert_eq!(w.admin.raw("POST", &w.at("/ops"), &[], body.clone()).await.code(), "device_token_required");
    let first = c.raw("POST", &w.at("/ops"), &[], body.clone()).await;
    let r = first.json();
    let statuses: Vec<_> =
        r["results"].as_array().unwrap().iter().map(|r| r["status"].as_str().unwrap()).collect();
    assert_eq!(statuses, ["applied", "applied", "applied", "applied", "rejected"]);
    // The same again changes nothing.
    assert_eq!(c.raw("POST", &w.at("/ops"), &[], body).await.body, first.body);
    until("it is all on disk", || {
        fs::read(w.files().join("Films/big.mkv")).is_ok_and(|d| d == data) && w.files().join("empty").exists()
    })
    .await;
    let modified = fs::metadata(w.files().join("hello.txt")).unwrap().modified().unwrap();
    let ms = modified.duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
    assert_eq!(format(ms), t);

    // Another computer gets it, by blocks and by frames.
    let d = w.computer("desktop").await;
    let page = d.get(&w.at("/changes?limit=2")).await;
    assert_eq!((page["changes"].as_array().unwrap().len(), page["has_more"].as_bool()), (2, Some(true)));
    let page = d.get(&w.at("/changes")).await;
    assert_eq!((page["changes"].as_array().unwrap().len(), &page["cursor"]), (4, &r["cursor"]));
    let whole = d.raw("GET", &w.at(&format!("/contents/{}", big.hash)), &[], "").await;
    assert!(whole.body == data);
    let part = d
        .raw(
            "GET",
            &w.at(&format!("/contents/{}", big.hash)),
            &[("range", &format!("bytes={}-{}", BLOCK_SIZE - 1, BLOCK_SIZE))],
            "",
        )
        .await;
    assert_eq!(&part.body[..], &[1, 9]);
    let got = d
        .call("POST", &w.at("/contents/fetch"), json!({"contents": [small.hash, other.hash, empty.hash]}))
        .await;
    let frames = frame::parse(&got.body).unwrap();
    assert_eq!(
        frames.iter().map(|f| f.data).collect::<Vec<_>>(),
        [Some(&b"hello\n"[..]), None, Some(&b""[..])]
    );

    // A moment in which another file of the same size is in its place does not make it unavailable.
    let path = w.files().join("hello.txt");
    fs::write(&path, b"jello\n").unwrap();
    let back = std::thread::spawn({
        let path = path.clone();
        move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            fs::write(path, b"hello\n").unwrap();
        }
    });
    let got = d.call("POST", &w.at("/contents/fetch"), json!({"contents": [small.hash]})).await;
    assert_eq!(frame::parse(&got.body).unwrap()[0].data, Some(&b"hello\n"[..]));
    back.join().unwrap();

    // One changed block is all that is sent, and the rest is taken from the old file.
    data[5] = 77;
    let (new, needed) = c.upload(&w.folder, &data).await;
    assert_eq!(needed, json!([[0, 0]]));
    let edit = json!({"batch": 8, "ops": [{"op": "modify", "entry_id": ids[1], "base_content": big.hash, "size": new.size,
        "mtime": format(now_ms()), "content_hash": new.hash, "blocks": new.blocks}]});
    assert_eq!(c.post(&w.at("/ops"), edit.clone()).await["results"][0]["status"], "applied");
    until("the new one is on disk", || fs::read(w.files().join("Films/big.mkv")).is_ok_and(|d| d == data))
        .await;
    assert_eq!(c.call("POST", &w.at("/ops"), json!({"batch": 8, "ops": []})).await.code(), "batch_reused");
    assert_eq!(c.call("POST", &w.at("/ops"), json!({"batch": 3, "ops": []})).await.code(), "batch_stale");

    // A device's own report, and what the owner sees of it.
    let report = json!({"cursor": page["cursor"], "state": "ok", "pending": {"count": 1, "bytes": 5},
        "issues": [{"issue": "name_not_possible", "path": "/a:b", "detail": "Windows cannot store it"}]});
    d.put(&w.at("/status"), report.clone()).await;
    d.put(&w.at("/status"), report).await;
    let f = w.admin.get(&w.at("")).await;
    let dev = f["devices"].as_array().unwrap().iter().find(|x| x["name"] == "desktop").unwrap().clone();
    assert_eq!((dev["behind"].as_i64(), dev["issues"][0]["path"].as_str()), (Some(1), Some("/a:b")));
    assert_eq!(w.admin.get("/api/v1/events?type=device.issue").await["items"].as_array().unwrap().len(), 1);
    assert_eq!(d.call("GET", &w.at("/changes?since=5-00000000"), Value::Null).await.code(), "cursor_invalid");
    assert_eq!(w.admin.get("/api/v1/events?type=sync.reconciled").await["items"][0]["result"], "ok");

    // An interrupted upload goes on after a restart.
    let film = vec![3u8; BLOCK_SIZE + 5];
    let x = Content::of(&film);
    let begin = json!({"contents": [{"content_hash": x.hash, "size": x.size, "blocks": x.blocks}]});
    c.post(&w.at("/uploads"), begin.clone()).await;
    let mut half = Vec::new();
    frame::write(&mut half, &x.hash, 1, Some(&film[BLOCK_SIZE..]));
    assert_eq!(c.raw("POST", &w.at("/blocks"), &[], half).await.status, 200);
    let token = c.token.clone();
    w.restart().await;
    w.ready(&w.folder.clone()).await;
    let c = w.admin.with(&token);
    assert_eq!(c.post(&w.at("/uploads"), begin).await["uploads"][0]["needed"], json!([[0, 0]]));
}

#[tokio::test(flavor = "multi_thread")]
async fn changes_made_on_the_server() {
    let w = World::new().await;
    let a = &w.admin;
    fs::create_dir_all(w.files().join("Music/Album")).unwrap();
    fs::write(w.files().join("Music/Album/1.mp3"), "one").unwrap();
    let list = w.at("/entries?recursive=true");
    async fn wait(a: &common::Client, path: &str, ok: impl Fn(&[Value]) -> bool) {
        for _ in 0..300 {
            let v = a.get(path).await;
            if ok(v["items"].as_array().unwrap()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{}", a.get(path).await);
    }
    let has = |p: &'static str| move |l: &[Value]| l.iter().any(|e| e["path"] == p);
    wait(a, &list, has("/Music/Album/1.mp3")).await;
    let id = a.get(&w.at("/entries?recursive=true&q=1.mp3")).await["items"][0]["entry_id"].clone();
    // A rename is seen as one, and keeps the identity of the file.
    fs::rename(w.files().join("Music/Album"), w.files().join("Music/Best")).unwrap();
    wait(a, &list, has("/Music/Best/1.mp3")).await;
    assert_eq!(a.get(&w.at("/entries?recursive=true&q=1.mp3")).await["items"][0]["entry_id"], id);
    fs::remove_file(w.files().join("Music/Best/1.mp3")).unwrap();
    wait(a, &list, |l| !l.iter().any(|e| e["name"] == "1.mp3")).await;
    let e = a.get("/api/v1/events?type=file.deleted").await;
    assert_eq!(
        (e["items"][0]["device_name"].as_str(), e["items"][0]["data"]["recoverable_until"].as_str()),
        (Some("Server disk"), None)
    );

    // An existing directory is adopted where it is.
    let dir = w.dir.0.join("data/files/Old share");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("report.txt"), "kept").unwrap();
    assert!(
        a.get("/api/v1/library").await["items"].as_array().unwrap().iter().any(|d| d["name"] == "Old share")
    );
    for bad in
        ["/etc", "/", "relative", w.files().to_str().unwrap(), w.files().join("Music").to_str().unwrap()]
    {
        let r = a.call("POST", "/api/v1/folders", json!({"name": "X", "directory": bad})).await;
        assert!(r.status == 400 || r.status == 409, "{bad}: {:?}", r.body);
    }
    let f = a.post("/api/v1/folders", json!({"name": "Share", "directory": dir})).await;
    let id = f["folder_id"].as_str().unwrap().to_string();
    wait(a, &format!("/api/v1/folders/{id}/entries"), has("/report.txt")).await;

    // The disk goes away and comes back, and nothing counts as deleted.
    let away = w.dir.0.join("away");
    fs::rename(&dir, &away).unwrap();
    fs::create_dir(&dir).unwrap();
    w.app().handle(&id).unwrap().send(trove_server::library::Msg::Compare);
    let app = w.app().clone();
    let (h, i) = (app.handle(&id).unwrap(), id.clone());
    until("the folder is missed", || h.state().missing).await;
    assert_eq!(a.get("/api/v1/status").await["missing_folders"][0]["name"], "Share");
    assert_eq!(a.get(&format!("/api/v1/folders/{i}/entries")).await["items"].as_array().unwrap().len(), 1);
    assert_eq!(
        a.raw("PUT", &format!("/api/v1/folders/{i}/files?path=/x"), &[], "x").await.code(),
        "folder_missing"
    );
    fs::remove_dir(&dir).unwrap();
    fs::rename(&away, &dir).unwrap();
    until("the folder is back", || !h.state().missing && app.disk(&i).is_ok()).await;

    // Removing the folder leaves the files alone.
    a.delete(&format!("/api/v1/folders/{i}")).await;
    assert_eq!(fs::read(dir.join("report.txt")).unwrap(), b"kept");
    assert_eq!(a.call("GET", &format!("/api/v1/folders/{i}/entries"), Value::Null).await.code(), "not_found");
}

#[tokio::test(flavor = "multi_thread")]
async fn damage_is_noticed_and_healed() {
    use std::os::unix::fs::FileExt;
    let w = World::new().await;
    let c = w.computer("laptop").await;
    w.admin.raw("PUT", &w.at("/files?path=/photo.jpg"), &[], "precious").await;
    let file = w.files().join("photo.jpg");
    until("it is on disk", || file.exists()).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    // The disk changes a bit. The file system does not notice, so its recorded times are set to match.
    fs::OpenOptions::new().write(true).open(&file).unwrap().write_all_at(b"X", 0).unwrap();
    use std::os::unix::fs::MetadataExt;
    let m = fs::metadata(&file).unwrap();
    w.db()
        .execute(
            "UPDATE library SET mtime_ns=?1, change_ns=?2, verified_at=1 WHERE name='photo.jpg'",
            [m.mtime() * 1_000_000_000 + m.mtime_nsec(), m.ctime() * 1_000_000_000 + m.ctime_nsec()],
        )
        .unwrap();
    // Verification has its own rhythm, so this does one file's worth of it.
    let hash = Content::of(b"precious").hash;
    let r = c.raw("GET", &w.at(&format!("/contents/{hash}")), &[], "").await;
    assert!(r.body != b"precious"[..], "damaged bytes must not be sent as if they were right");
    let app = w.app().clone();
    std::thread::spawn(move || trove_server::library::verify(&app));
    let app = w.app().clone();
    until("the damage is noticed", || {
        app.db
            .read(|c| {
                Ok(c.query_row("SELECT count(*) FROM library WHERE damaged=1", [], |r| r.get::<_, i64>(0))?)
            })
            .unwrap()
            == 1
    })
    .await;
    assert_eq!(c.get(&w.at("/wanted")).await["contents"], json!([hash]));
    let (_, needed) = c.upload(&w.folder, b"precious").await;
    assert_eq!(needed, json!([[0, 0]]));
    until("it is healed", || fs::read(&file).is_ok_and(|d| d == b"precious")).await;
    // The file is in place a moment before that is written down.
    let written = "SELECT count(*) FROM event WHERE type='server.file_healed'";
    until("the healing is written down", || {
        app.db.read(|c| Ok(c.query_row(written, [], |r| r.get::<_, i64>(0))?)).unwrap() == 1
    })
    .await;
    assert_eq!(c.get(&w.at("/wanted")).await["contents"], json!([]));
    let e = w.admin.get("/api/v1/events?type=server.*").await;
    let kinds: Vec<_> = e["items"].as_array().unwrap().iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert!(kinds.contains(&"server.file_damaged") && kinds.contains(&"server.file_healed"), "{kinds:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_stream() {
    let w = World::new().await;
    let c = w.computer("laptop").await;
    let mut conn = c.connect().await;
    conn.ready().await.unwrap();
    let r = conn.send_request(c.request("GET", "/api/v1/stream", &[], "")).await.unwrap();
    assert_eq!(r.headers()["content-type"], "text/event-stream");
    let mut body = r.into_body();
    let mut text = String::new();
    let mut next = async |want: &str| {
        while !text.contains(want) {
            let f = tokio::time::timeout(Duration::from_secs(10), body.frame())
                .await
                .expect(want)
                .expect(want)
                .unwrap();
            text += std::str::from_utf8(&f.into_data().unwrap()).unwrap();
        }
        text.clear();
    };
    next(&format!("event: head\ndata: {{\"folder_id\":\"{}\"}}\n\n", w.folder)).await;
    w.admin.raw("PUT", &w.at("/files?path=/x"), &[], "x").await;
    next("event: head").await;
    w.admin.post("/api/v1/folders", json!({"name": "Second"})).await;
    next("event: access").await;
    let me = c.get("/api/v1/self").await["device"]["device_id"].as_str().unwrap().to_string();
    w.admin.delete(&format!("/api/v1/devices/{me}")).await;
    next("event: bye\ndata: {\"reason\":\"revoked\"}").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn agents() {
    let w = World::new().await;
    let agent = w.key("Hermes", "editor").await;
    let rpc = async |method: &str, params: Value| {
        agent.post("/mcp", json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params})).await
    };
    let v = rpc("initialize", json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}})).await;
    assert_eq!(v["result"]["protocolVersion"], "2025-06-18");
    let r =
        agent.call("POST", "/mcp", json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).await;
    assert_eq!((r.status, r.body.len()), (202, 0));
    let tools = rpc("tools/list", json!({})).await["result"]["tools"].clone();
    let names: Vec<_> = tools.as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"upload_file") && names.contains(&"revoke_device"));
    // Neither what its key may not do, nor what is not for agents.
    assert!(
        !names.contains(&"create_key") && !names.contains(&"set_access") && !names.contains(&"submit_ops")
    );
    let revoke = tools.as_array().unwrap().iter().find(|t| t["name"] == "revoke_device").unwrap().clone();
    assert_eq!(
        (&revoke["annotations"]["readOnlyHint"], &revoke["annotations"]["destructiveHint"]),
        (&json!(false), &json!(true))
    );

    let tool = async |name: &str, args: Value| {
        let v = rpc("tools/call", json!({"name": name, "arguments": args})).await["result"].clone();
        (v["isError"].as_bool().unwrap(), v["content"][0]["text"].as_str().unwrap().to_string())
    };
    let (bad, t) =
        tool("upload_file", json!({"folder_id": w.folder, "path": "/note.md", "content": "remember"})).await;
    assert!(!bad, "{t}");
    let id = serde_json::from_str::<Value>(&t).unwrap()["entry"]["entry_id"].clone();
    assert_eq!(
        tool("download_file", json!({"folder_id": w.folder, "entry_id": id})).await,
        (false, "remember".into())
    );
    let (bad, t) = tool("create_key", json!({"label": "x"})).await;
    assert!(bad && t.contains("forbidden"), "{t}");
    let (bad, t) = tool("get_entry", json!({"folder_id": w.folder, "entry_id": "nope", "extra": 1})).await;
    assert!(bad && t.contains("extra"), "{t}");
    let e = agent.get("/api/v1/events?type=file.created").await;
    assert_eq!(
        (e["items"][0]["key_label"].as_str(), e["items"][0]["operation"].as_str()),
        (Some("Hermes"), Some("upload_file"))
    );
    assert_eq!(agent.call("GET", "/mcp", Value::Null).await.status, 405);
}

#[tokio::test(flavor = "multi_thread")]
async fn events_show_only_what_one_may_see() {
    let w = World::new().await;
    let vera = w.key("Vera", "viewer").await;
    let out =
        w.admin.with(w.admin.post("/api/v1/keys", json!({"label": "Out"})).await["secret"].as_str().unwrap());
    w.admin.raw("PUT", &w.at("/files?path=/shared.txt"), &[], "x").await;
    let v = vera.get("/api/v1/events").await;
    let v = v["items"].as_array().unwrap();
    let shared = v.iter().find(|e| e["path"] == "/shared.txt").unwrap();
    assert!(shared["ip"].is_null() && shared["key_label"] == "Sam");
    assert!(!v.iter().any(|e| e["type"] == "config.updated" || e["type"] == "server.started"));
    let o = out.get("/api/v1/events").await;
    assert!(
        o["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["key_label"] == "Out" || e["data"]["target_key_id"].is_string()),
        "{o}"
    );
    // Paging gives everything once.
    let all = w.admin.get("/api/v1/events?limit=1000").await["items"].as_array().unwrap().len();
    let (mut n, mut before) = (0, String::new());
    loop {
        let p = w.admin.get(&format!("/api/v1/events?limit=3{before}")).await;
        n += p["items"].as_array().unwrap().len();
        match p["next_before"].as_i64() {
            Some(b) => before = format!("&before={b}"),
            None => break,
        }
    }
    assert!(n >= all, "{n} of {all}");
    assert_eq!(
        w.admin.call("GET", "/api/v1/events?type=nonsense", Value::Null).await.code(),
        "invalid_request"
    );
    let csv = w.admin.raw("GET", "/api/v1/events/export?format=csv&type=file.*", &[], "").await;
    assert!(csv.body.starts_with(b"id,at,type"), "{:?}", csv.body);
}

#[tokio::test(flavor = "multi_thread")]
async fn backup_and_restore() {
    let mut w = World::new().await;
    let c = w.computer("laptop").await;
    w.admin.raw("PUT", &w.at("/files?path=/before.txt"), &[], "1").await;
    until("it is on disk", || w.files().join("before.txt").exists()).await;
    assert!(w.admin.post("/api/v1/snapshot", json!({})).await["bytes"].as_i64().unwrap() > 0);
    w.admin.raw("PUT", &w.at("/files?path=/after.txt"), &[], "2").await;
    until("it is on disk", || w.files().join("after.txt").exists()).await;
    let cursor = c.get(&w.at("/changes")).await["cursor"].as_str().unwrap().to_string();
    let s = settings(&w.dir.0);
    assert!(server::restore(&s, &[]).is_err(), "never under a running server");
    w.server.take().unwrap().stop().await;
    // The library has moved to another disk in the meantime.
    let moved = w.dir.0.join("elsewhere");
    fs::create_dir(&moved).unwrap();
    fs::rename(w.files(), moved.join("Files")).unwrap();
    // The only admin key of now is one that the snapshot does not know, so the one from then has to work.
    let db = w.db();
    db.execute("UPDATE key SET revoked_at=1 WHERE scopes LIKE '%admin%'", []).unwrap();
    drop(db);
    let said = server::restore(&s, &[]).unwrap();
    assert!(said[0].contains("NOT FOUND"), "{said:?}");
    let said = server::restore(&s, std::slice::from_ref(&moved)).unwrap();
    assert!(said[0].contains("now at"), "{said:?}");
    let s = server::start(&s, trove_server::machine::Machine::look()).unwrap();
    let (admin, c) = (common::Client::new(&s, &w.admin.token), common::Client::new(&s, &c.token));
    w.server = Some(s);
    w.ready(&w.folder.clone()).await;
    // What came after the snapshot is found on disk again, and the device starts over.
    for i in 0.. {
        let l = admin.get(&w.at("/entries")).await;
        if l["items"].as_array().unwrap().len() == 2 {
            break;
        }
        assert!(i < 200, "{l}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        c.call("GET", &w.at(&format!("/changes?since={cursor}")), Value::Null).await.code(),
        "cursor_invalid"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_command_line() {
    let w = World::new().await;
    let s = settings(&w.dir.0);
    // On a server without a super admin this makes one. Its key opens nothing without a code.
    let key = server::recover_super_admin(&s).unwrap();
    let a = w.admin.with(&key).call("GET", "/api/v1/self", Value::Null).await;
    assert_eq!(a.code(), "code_required");
    assert_eq!(w.admin.get("/api/v1/self").await["super_admin"], true);
    assert!(server::add_library(&s, "/".as_ref()).is_err());
    assert!(server::add_library(&s, &w.dir.0).is_err(), "it holds Trove's own data");
    let more = w.dir.0.join("more");
    fs::create_dir_all(more.join("Photos")).unwrap();
    server::add_library(&s, &more).unwrap();
    assert!(
        w.admin.get("/api/v1/library").await["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["name"] == "Photos")
    );
    let live = server::Settings { listen: w.addr, ..settings(&w.dir.0) };
    tokio::task::spawn_blocking(move || server::healthcheck(&live).unwrap()).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn many_requests_on_one_connection() {
    let w = World::new().await;
    let conn = w.admin.connect().await;
    let mut jobs = tokio::task::JoinSet::new();
    for i in 0..200 {
        let (mut conn, r) = (
            conn.clone(),
            w.admin.request("PUT", &w.at(&format!("/files?path=/f/{i}.txt")), &[], format!("{i}")),
        );
        jobs.spawn(async move { send(&mut conn, r).await.status });
    }
    while let Some(s) = jobs.join_next().await {
        assert_eq!(s.unwrap(), 200);
    }
    assert_eq!(
        w.admin.get(&w.at("/entries?path=/f&limit=1000")).await["items"].as_array().unwrap().len(),
        200
    );
    until("all are on disk", || fs::read_dir(w.files().join("f")).is_ok_and(|d| d.count() == 200)).await;
}

/// The ID under which `who` sees what was just shared, and the item itself.
async fn shared(who: &common::Client, name: &str) -> (String, Value) {
    let all = who.get("/api/v1/shared").await;
    let v = all["items"].as_array().unwrap().iter().find(|i| i["name"] == name).cloned();
    let v = v.unwrap_or_else(|| panic!("{name} is not in {all}"));
    (format!("/api/v1/folders/{}", v["folder_id"].as_str().unwrap()), v)
}

#[tokio::test(flavor = "multi_thread")]
async fn sharing_one_directory() {
    let w = World::new().await;
    let a = &w.admin;
    let made = a.post("/api/v1/keys", json!({"label": "Vera"})).await;
    let (vera, vid) =
        (a.with(made["secret"].as_str().unwrap()), made["key_id"].as_str().unwrap().to_string());
    let made = a.post("/api/v1/keys", json!({"label": "Bo"})).await;
    let (bo, bid) = (a.with(made["secret"].as_str().unwrap()), made["key_id"].as_str().unwrap().to_string());
    for p in
        ["Private/secret.txt", "Private/Trip/plan.txt", "Private/Trip/Day/photo.png", "Private/Trip/old.bin"]
    {
        a.raw("PUT", &w.at(&format!("/files?path=/{p}")), &[], p.to_string()).await;
    }
    let id = async |path: &str, name: &str| {
        let v = a.get(&w.at(&format!("/entries?path={path}&q={name}"))).await;
        v["items"][0]["entry_id"].as_str().unwrap().to_string()
    };
    let (trip, secret) = (id("/Private", "trip").await, id("/Private", "secret").await);
    let share = |e: &str, k: &str| w.at(&format!("/entries/{e}/shares/{k}"));

    // Names are for those who can share something.
    a.raw("PUT", &w.at("/files?path=/Private/gone.txt"), &[], "x".to_string()).await;
    let gone = id("/Private", "gone").await;
    a.put(&share(&gone, &vid), json!({"role": "owner"})).await;
    vera.get("/api/v1/people").await;
    a.delete(&w.at(&format!("/entries/{gone}"))).await;
    assert_eq!(vera.call("GET", "/api/v1/people", Value::Null).await.code(), "forbidden");
    a.put(&share(&trip, &vid), json!({"role": "owner"})).await;
    let people = vera.get("/api/v1/people").await;
    a.delete(&share(&trip, &vid)).await;
    let names: Vec<_> = people["items"].as_array().unwrap().iter().map(|p| p["label"].clone()).collect();
    assert_eq!(names, ["Bo", "Sam"]);
    assert_eq!(vera.get("/api/v1/shared").await["items"], json!([]));
    assert_eq!(vera.call("PUT", &share(&trip, &bid), json!({"role": "viewer"})).await.code(), "not_found");

    // Looking.
    a.put(&share(&trip, &vid), json!({"role": "viewer"})).await;
    let (s, v) = shared(&vera, "Trip").await;
    assert_eq!(
        (v["role"].as_str(), v["download"].as_bool(), v["shared_by"].as_str()),
        (Some("viewer"), Some(true), Some("Sam"))
    );
    assert!(
        vera.get("/api/v1/folders").await["items"].as_array().unwrap().is_empty(),
        "apps must not see it"
    );
    let l = vera.get(&format!("{s}/entries")).await;
    assert!(!l.to_string().contains("Private") && l.get("parent").is_none(), "{l}");
    let names: Vec<_> = l["items"].as_array().unwrap().iter().map(|e| e["path"].as_str().unwrap()).collect();
    assert_eq!(names, ["/Day", "/old.bin", "/plan.txt"]);
    let (day, plan) =
        (l["items"][0]["entry_id"].as_str().unwrap(), l["items"][2]["entry_id"].as_str().unwrap());
    assert!(
        l["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["parent_id"].is_null() && e["folder_id"] == v["folder_id"])
    );
    let l = vera.get(&format!("{s}/entries?parent_id={day}")).await;
    assert_eq!(
        (l["parent"]["path"].as_str(), l["items"][0]["path"].as_str()),
        (Some("/Day"), Some("/Day/photo.png"))
    );
    let l = vera.get(&format!("{s}/entries?recursive=true&q=t")).await;
    assert_eq!(l["items"].as_array().unwrap().len(), 2, "{l}");
    assert_eq!(
        vera.raw("GET", &format!("{s}/entries/{plan}/content"), &[], "").await.body,
        "Private/Trip/plan.txt"
    );

    // Nothing outside, whichever way it is named.
    for bad in [
        format!("{s}/entries/{secret}"),
        format!("{s}/entries/{secret}/content"),
        format!("{s}/entries/{secret}/versions"),
        format!("{s}/entries/{trip}"),
        format!("{s}/entries?parent_id={trip}"),
        format!("{s}/entries?path=/Private"),
        w.at("/entries"),
        w.at(&format!("/entries/{plan}")),
    ] {
        assert_eq!(vera.call("GET", &bad, Value::Null).await.code(), "not_found", "{bad}");
    }
    assert_eq!(bo.call("GET", &format!("{s}/entries"), Value::Null).await.code(), "not_found");
    for op in ["changes", "access", "wanted"] {
        assert_eq!(
            vera.call("GET", &format!("{s}/{op}"), Value::Null).await.code(),
            "invalid_request",
            "{op}"
        );
    }
    for (m, tail, body) in [
        ("POST", "/entries".to_string(), json!({"path": "/New"})),
        ("DELETE", format!("/entries/{plan}"), Value::Null),
        ("PATCH", format!("/entries/{plan}"), json!({"name": "x"})),
        ("PUT", format!("/entries/{plan}/shares/{bid}"), json!({"role": "viewer"})),
    ] {
        assert_eq!(vera.call(m, &format!("{s}{tail}"), body).await.code(), "forbidden", "{m} {tail}");
    }

    // Changing.
    a.put(&share(&trip, &vid), json!({"role": "editor"})).await;
    assert_eq!(shared(&vera, "Trip").await.0, s, "the address stays");
    vera.post(&format!("{s}/entries"), json!({"path": "/New/Deep"})).await;
    let r = vera.raw("PUT", &format!("{s}/files?path=/New/mine.txt"), &[], "mine").await.json();
    assert_eq!(r["entry"]["path"], "/New/mine.txt");
    let mine = r["entry"]["entry_id"].as_str().unwrap();
    until("it is on the disk", || w.files().join("Private/Trip/New/mine.txt").exists()).await;
    let m = vera.patch(&format!("{s}/entries/{mine}"), json!({"parent_id": null, "name": "top.txt"})).await;
    assert_eq!((m["path"].as_str(), m["parent_id"].is_null()), (Some("/top.txt"), true));
    let out = id("", "private").await;
    for to in [&out, &trip, &secret] {
        let r = vera.call("PATCH", &format!("{s}/entries/{mine}"), json!({"parent_id": to})).await;
        assert_eq!(r.code(), "not_found");
    }
    vera.delete(&format!("{s}/entries/{mine}")).await;
    a.delete(&w.at(&format!("/entries/{secret}"))).await;
    let t = vera.get(&format!("{s}/entries?deleted=true")).await;
    assert_eq!((t["items"].as_array().unwrap().len(), t["items"][0]["path"].as_str()), (1, Some("/top.txt")));
    assert_eq!(
        vera.call("DELETE", &format!("{s}/entries/{mine}/trash"), Value::Null).await.code(),
        "forbidden"
    );
    vera.post(&format!("{s}/entries/{mine}/restore"), json!({})).await;

    // The log does not say where it was, except to those who can open the folder.
    let e = vera.get("/api/v1/events").await.to_string();
    assert!(e.contains("top.txt") && !e.contains("Private/"), "{e}");
    assert!(!e.contains("Files") && !e.contains(&w.folder), "{e}");
    let found = vera.get("/api/v1/events?q=private&type=file.*").await;
    assert_eq!(found["items"], json!([]), "a search must not tell either");
    assert!(a.get("/api/v1/events?type=share.*").await.to_string().contains("/Private/Trip"));

    // Handing on.
    a.put(&share(&trip, &vid), json!({"role": "owner"})).await;
    vera.put(&format!("{s}/entries/{day}/shares/{bid}"), json!({"role": "editor"})).await;
    let (b, _) = shared(&bo, "Day").await;
    assert_eq!(bo.get(&format!("{b}/entries")).await["items"][0]["path"], "/photo.png");
    let l = a.get(&w.at("/shares")).await;
    assert_eq!(l["items"].as_array().unwrap().len(), 2, "{l}");
    let l = vera.get(&format!("{s}/shares?entry_id={day}")).await;
    let seen: Vec<_> =
        l["items"].as_array().unwrap().iter().map(|i| (i["label"].as_str(), i["path"].as_str())).collect();
    assert_eq!(seen, [(Some("Bo"), Some("/Day")), (Some("Vera"), Some("/Trip"))]);

    // A share follows the item, sleeps while it is deleted and ends when it is taken away.
    a.patch(&w.at(&format!("/entries/{trip}")), json!({"parent_id": null, "name": "Journey"})).await;
    assert_eq!(shared(&vera, "Journey").await.0, s);
    a.delete(&w.at(&format!("/entries/{trip}?recursive=true"))).await;
    assert_eq!(vera.call("GET", &format!("{s}/entries"), Value::Null).await.code(), "not_found");
    assert_eq!(vera.get("/api/v1/shared").await["items"], json!([]));
    a.post(&w.at(&format!("/entries/{trip}/restore")), json!({})).await;
    vera.get(&format!("{s}/entries")).await;
    let link =
        vera.post(&format!("{s}/entries/{trip}/link"), json!({})).await["path"].as_str().unwrap().to_string();
    assert_eq!(a.with("").raw("GET", &link, &[], "").await.header("content-type"), "application/zip");
    // Several together stay inside as well, also when one of them has left since.
    let ask = |also: &str| {
        let (v, u) = (vera.clone(), format!("{s}/entries/{plan}/link"));
        let b = json!({"also": [also]});
        async move { v.call("POST", &u, b).await }
    };
    assert_eq!(ask(&out).await.code(), "not_found");
    let two = ask(day).await.json()["path"].as_str().unwrap().to_string();
    let zip = a.with("").raw("GET", &two, &[], "").await.body;
    let has = |z: &[u8], n: &str| z.windows(n.len()).any(|w| w == n.as_bytes());
    assert!(has(&zip, "photo.png") && has(&zip, "plan.txt"));
    // The name of the zip does not tell what the shared item is in.
    let l = vera.post(&format!("{s}/entries/{trip}/link"), json!({"also": [plan]})).await;
    let path = l["path"].as_str().unwrap();
    assert!(path.ends_with("/Journey.zip"), "{path}");
    let named = a.with("").raw("GET", path, &[], "").await;
    assert!(named.header("content-disposition").contains("Journey.zip"));
    a.patch(&w.at(&format!("/entries/{day}")), json!({"parent_id": out})).await;
    let zip = a.with("").raw("GET", &two, &[], "").await.body;
    assert!(!has(&zip, "photo.png") && has(&zip, "plan.txt"));
    a.delete(&share(&trip, &vid)).await;
    assert_eq!(vera.call("GET", &format!("{s}/entries"), Value::Null).await.code(), "not_found");
    assert_eq!(a.with("").raw("GET", &link, &[], "").await.status, 404);
}

#[tokio::test(flavor = "multi_thread")]
async fn sharing_without_downloads() {
    let mut w = World::new().await;
    let a = w.admin.clone();
    let made = a.post("/api/v1/keys", json!({"label": "Vera"})).await;
    let (vera, vid) =
        (a.with(made["secret"].as_str().unwrap()), made["key_id"].as_str().unwrap().to_string());
    let bid = a.post("/api/v1/keys", json!({"label": "Bo"})).await["key_id"].as_str().unwrap().to_string();
    for p in ["D/a.txt", "D/b.bin", "D/Open/c.txt"] {
        a.raw("PUT", &w.at(&format!("/files?path=/{p}")), &[], p).await;
    }
    let l = a.get(&w.at("/entries?recursive=true")).await;
    let id = |n: &str| {
        let e = l["items"].as_array().unwrap().iter().find(|e| e["name"] == n).unwrap();
        e["entry_id"].as_str().unwrap().to_string()
    };
    let (d, txt, bin, open) = (id("D"), id("a.txt"), id("b.bin"), id("Open"));
    let closed = json!({"role": "owner", "download": false});
    a.put(&w.at(&format!("/entries/{d}/shares/{vid}")), closed.clone()).await;
    let (s, _) = shared(&vera, "D").await;
    assert_eq!(
        vera.call("GET", &format!("{s}/entries/{txt}/content"), Value::Null).await.code(),
        "forbidden"
    );
    for (e, inline) in [(&txt, false), (&bin, true), (&d, true), (&open, false)] {
        let r = vera.call("POST", &format!("{s}/entries/{e}/link"), json!({"inline": inline})).await;
        assert_eq!(r.code(), "forbidden");
    }
    let r =
        vera.call("POST", &format!("{s}/entries/{txt}/link"), json!({"inline": true, "also": [bin]})).await;
    assert_eq!(r.code(), "forbidden");
    let l = vera.post(&format!("{s}/entries/{txt}/link"), json!({"inline": true})).await;
    let r = a.with("").raw("GET", l["path"].as_str().unwrap(), &[], "").await;
    assert_eq!((r.header("content-type"), &r.body[..]), ("text/plain; charset=utf-8", &b"D/a.txt"[..]));
    // A name that the browser shows does not stay a way in once it is another.
    let l = vera.post(&format!("{s}/entries/{txt}/link"), json!({"inline": true})).await;
    vera.patch(&format!("{s}/entries/{txt}"), json!({"name": "a.bin"})).await;
    assert_eq!(a.with("").raw("GET", l["path"].as_str().unwrap(), &[], "").await.status, 404);

    // Nobody gives more than they have, to others or to themselves.
    let to = |k: &str| format!("{s}/entries/{txt}/shares/{k}");
    assert_eq!(vera.call("PUT", &to(&bid), json!({"role": "viewer"})).await.code(), "forbidden");
    vera.put(&to(&bid), json!({"role": "viewer", "download": false})).await;
    assert_eq!(vera.call("PUT", &to(&vid), closed.clone()).await.code(), "invalid_request");
    a.put(&w.at(&format!("/entries/{open}/shares/{vid}")), json!({"role": "viewer"})).await;
    let r = vera.call("PATCH", &format!("{s}/entries/{txt}"), json!({"parent_id": open})).await;
    assert_eq!(r.code(), "forbidden");

    // A whole folder: it opens in the browser, and no computer can sync it.
    let access = w.at(&format!("/access/{vid}"));
    a.put(&access, json!({"role": "editor"})).await;
    assert_eq!(vera.get("/api/v1/self").await["access"][0]["role"], "editor");
    assert_eq!(
        vera.get("/api/v1/shared").await["items"].as_array().unwrap().len(),
        1,
        "D is there with more rights"
    );
    a.put(&access, json!({"role": "viewer", "download": false})).await;
    assert_eq!(vera.get("/api/v1/self").await["access"], json!([]));
    assert_eq!(vera.call("GET", &w.at("/changes"), Value::Null).await.code(), "not_found");
    let (whole, v) = shared(&vera, "Files").await;
    assert_eq!((v["download"].as_bool(), v["entry_id"].is_null()), (Some(false), true));
    assert_eq!(vera.get(&format!("{whole}/entries")).await["items"][0]["path"], "/D");
    for role in ["editor", "viewer", "viewer"] {
        a.put(&access, json!({"role": role, "download": false})).await;
        let (same, v) = shared(&vera, "Files").await;
        assert_eq!((same, v["role"].as_str()), (whole.clone(), Some(role)), "the address stays");
    }
    let l = a.get(&w.at("/access")).await;
    assert!(
        l["items"].as_array().unwrap().iter().any(|i| i["label"] == "Vera" && i["download"] == false),
        "{l}"
    );
    w.restart().await;
    let vera = w.admin.with(&vera.token);
    vera.get(&format!("{whole}/entries")).await;
    w.admin.delete(&access).await;
    assert_eq!(vera.call("GET", &format!("{whole}/entries"), Value::Null).await.code(), "not_found");
}

#[tokio::test(flavor = "multi_thread")]
async fn sharing_one_file() {
    let w = World::new().await;
    let a = &w.admin;
    let made = a.post("/api/v1/keys", json!({"label": "Vera"})).await;
    let (vera, vid) =
        (a.with(made["secret"].as_str().unwrap()), made["key_id"].as_str().unwrap().to_string());
    let v = a.raw("PUT", &w.at("/files?path=/In/list.txt"), &[], "one").await.json();
    a.raw("PUT", &w.at("/files?path=/In/other.txt"), &[], "other").await;
    let id = v["entry"]["entry_id"].as_str().unwrap();
    a.put(&w.at(&format!("/entries/{id}/shares/{vid}")), json!({"role": "editor"})).await;
    let (s, v) = shared(&vera, "list.txt").await;
    assert_eq!((v["type"].as_str(), v["size"].as_i64()), (Some("file"), Some(3)));
    let l = vera.get(&format!("{s}/entries")).await;
    assert_eq!(
        (l["items"].as_array().unwrap().len(), l["items"][0]["path"].as_str()),
        (1, Some("/list.txt"))
    );
    let hash = l["items"][0]["content_hash"].as_str().unwrap();
    let r = vera.raw("PUT", &format!("{s}/files?path=/list.txt&base_content={hash}"), &[], "two").await;
    assert_eq!((r.status, r.json()["entry"]["path"].as_str()), (200, Some("/list.txt")));
    // Whoever has seen an older one does not overwrite this, and nothing appears beside it.
    for tail in [
        format!("path=/list.txt&base_content={hash}"),
        "path=/list.txt".into(),
        "path=/new.txt".into(),
        "path=/a/list.txt".into(),
    ] {
        assert_eq!(
            vera.raw("PUT", &format!("{s}/files?{tail}"), &[], "three").await.code(),
            "invalid_request",
            "{tail}"
        );
    }
    assert_eq!(
        vera.call("POST", &format!("{s}/entries"), json!({"path": "/x"})).await.code(),
        "invalid_request"
    );
    assert_eq!(vera.call("DELETE", &format!("{s}/entries/{id}"), Value::Null).await.code(), "forbidden");
    let r = vera.call("PATCH", &format!("{s}/entries/{id}"), json!({"parent_id": null, "name": "x"})).await;
    assert_eq!(r.code(), "invalid_request");
    assert_eq!(
        vera.patch(&format!("{s}/entries/{id}"), json!({"name": "todo.txt"})).await["path"],
        "/todo.txt"
    );
    assert_eq!(a.get(&w.at(&format!("/entries/{id}"))).await["path"], "/In/todo.txt");
    assert_eq!(a.get(&w.at("/entries?path=/In")).await["items"].as_array().unwrap().len(), 2);
    let old = vera.get(&format!("{s}/entries/{id}/versions")).await;
    let old = old["items"][0]["version_id"].as_str().unwrap();
    vera.post(&format!("{s}/entries/{id}/restore"), json!({"version_id": old})).await;
    assert_eq!(vera.raw("GET", &format!("{s}/entries/{id}/content"), &[], "").await.body, "one");

    // Whatever happens while an upload arrives, it does not end up beside the file.
    let count = async || a.get(&w.at("/entries?path=/In")).await["items"].as_array().unwrap().len();
    for what in ["rename", "change", "stop"] {
        let e = a.get(&w.at(&format!("/entries/{id}"))).await;
        let (name, hash) = (e["name"].as_str().unwrap(), e["content_hash"].as_str().unwrap());
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Result<_, std::io::Error>>();
        let rx = Box::pin(futures_util::stream::unfold(rx, async |mut rx| Some((rx.recv().await?, rx))));
        let r = hyper::Request::builder()
            .method("PUT")
            .uri(format!("https://nas.test{s}/files?path=/{name}&base_content={hash}"))
            .header("authorization", format!("Bearer {}", vera.token))
            .body(http_body_util::StreamBody::new(rx))
            .unwrap();
        let mut conn = vera.connect_with().await;
        let answer = tokio::spawn(conn.send_request(r));
        let staging = w.files().join(trove_engine::fs::STAGING);
        until("the upload has begun", || {
            std::fs::read_dir(&staging)
                .is_ok_and(|d| d.flatten().any(|f| f.file_name().to_string_lossy().starts_with("put-")))
        })
        .await;
        match what {
            "rename" => drop(vera.patch(&format!("{s}/entries/{id}"), json!({"name": "new.txt"})).await),
            "change" => {
                a.raw("PUT", &w.at(&format!("/files?path=/In/{name}&base_content={hash}")), &[], what).await;
            }
            _ => drop(a.delete(&w.at(&format!("/entries/{id}/shares/{vid}"))).await),
        }
        tx.send(Ok(hyper::body::Frame::data(bytes::Bytes::from("late")))).unwrap();
        drop(tx);
        let status = answer.await.unwrap().unwrap().status().as_u16();
        assert_eq!(status, if what == "stop" { 404 } else { 400 }, "{what}");
        assert_eq!(count().await, 2, "{what}");
    }
    let now = a.raw("GET", &w.at(&format!("/entries/{id}/content")), &[], "").await;
    assert_eq!(now.body, "change");
}

/// Receives what is posted, as ntfy would, and answers with `status`.
fn post_box(status: &'static str) -> (String, std::sync::mpsc::Receiver<Value>) {
    use std::io::{Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/my-topic", l.local_addr().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let (mut s, mut got) = (s.unwrap(), Vec::new());
            let body = loop {
                let mut b = [0; 4096];
                let n = s.read(&mut b).unwrap();
                got.extend_from_slice(&b[..n]);
                let text = String::from_utf8_lossy(&got).into_owned();
                if let Some((_, b)) = text.split_once("\r\n\r\n")
                    && let Ok(v) = serde_json::from_str::<Value>(b)
                {
                    break v;
                }
            };
            let _ = write!(s, "HTTP/1.1 {status}\r\ncontent-length: 17\r\n\r\n{{\"error\":\"sorry\"}}");
            let _ = tx.send(body);
        }
    });
    (url, rx)
}

#[tokio::test(flavor = "multi_thread")]
async fn alerts() {
    const MINUTE: i64 = 60_000;
    let mut w = World::new().await;
    let laptop = w.computer("laptop").await;
    let (url, rx) = post_box("200 OK");
    let set = |v: Value| w.admin.call("PATCH", "/api/v1/alerts", v);
    let tick = |w: &World, at: i64| {
        let app = w.app().clone();
        tokio::task::spawn_blocking(move || trove_server::alerts::tick(&app, at))
    };
    let mail = json!({"to": "sam@example.com", "host": "mail.invalid", "password": "very secret"});

    w.admin.call("PATCH", "/api/v1/config", json!({"server_name": "Trove"})).await;
    // Only admins, and nobody ever sees the password again.
    let other = w.key("Vera", "owner").await;
    assert_eq!(other.call("GET", "/api/v1/alerts", Value::Null).await.code(), "forbidden");
    assert_eq!(set(json!({"push": {"url": "ntfy.sh/x"}})).await.code(), "invalid_request");
    let v = set(json!({"email": mail, "push": {"url": url}})).await.json();
    assert_eq!(
        (v["email"]["user"].as_str(), v["email"]["port"].as_i64()),
        (Some("sam@example.com"), Some(465))
    );
    assert_eq!(v["email"]["password_set"], true);
    // The same once more changes nothing, and is logged as a call.
    set(json!({"email": mail})).await;
    // It stays with the server it was meant for.
    let elsewhere = json!({"email": {"to": "sam@example.com", "host": "evil.invalid"}});
    assert_eq!(set(elsewhere).await.code(), "invalid_request");
    let same =
        json!({"email": {"to": "vera@example.com", "user": "sam@example.com", "host": "mail.invalid"}});
    assert_eq!(set(same).await.json()["email"]["password_set"], true);
    let log = w.admin.get("/api/v1/events?limit=1000").await.to_string();
    assert!(
        log.contains("update_alerts") && !log.contains("very secret") && !log.contains("my-topic"),
        "{log}"
    );

    let v = w.admin.post("/api/v1/alerts/test", json!({})).await;
    assert_eq!((&v["phone"]["sent"], &v["email"]["sent"]), (&json!(true), &json!(false)), "{v}");
    let got = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        (got["topic"].as_str(), got["title"].as_str()),
        (Some("my-topic"), Some("Trove: Alerts work"))
    );
    assert!(w.admin.get("/api/v1/alerts").await["failed"]["email"].is_string());
    let ask = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "test_alerts", "arguments": {}}});
    let v = w.admin.post("/mcp", ask).await;
    assert_eq!(v["result"]["isError"], false, "{v}");
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap()["title"], "Trove: Alerts work");
    set(json!({"email": null})).await;
    assert_eq!(w.admin.get("/api/v1/alerts").await["failed"], json!({}));

    // A disk that disappears, in time that passes faster.
    let now = now_ms();
    tick(&w, now).await.unwrap();
    assert!(rx.try_recv().is_err(), "nothing is wrong");
    let (here, away) = (w.files(), w.dir.0.join("away"));
    fs::rename(&here, &away).unwrap();
    let app = w.app().clone();
    let id = w.folder.clone();
    app.handle(&id).unwrap().send(trove_server::library::Msg::Arrived);
    until("the folder is missed", || app.handle(&id).unwrap().state().missing).await;
    tick(&w, now).await.unwrap();
    let s = w.admin.get("/api/v1/status").await;
    assert_eq!(
        (s["problems"][0]["kind"].as_str(), s["problems"].as_array().unwrap().len()),
        (Some("folder_missing"), 1)
    );
    assert!(rx.try_recv().is_err(), "it may come back in a moment");
    tick(&w, now + 11 * MINUTE).await.unwrap();
    let got = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!((got["title"].as_str(), got["priority"].as_i64()), (Some("Trove: Disk not found"), Some(4)));
    assert!(got["message"].as_str().unwrap().contains("Files"), "{got}");
    assert!(!got.to_string().contains(w.dir.0.to_str().unwrap()), "paths stay at home: {got}");
    drop(app);

    // A restart does not repeat it.
    w.restart().await;
    let app = w.app().clone();
    until("the folder is missed", || app.handle(&id).unwrap().state().missing).await;
    tick(&w, now + 12 * MINUTE).await.unwrap();
    assert!(rx.try_recv().is_err());

    fs::rename(&away, &here).unwrap();
    until("the folder is found", || !app.handle(&id).unwrap().state().missing).await;
    tick(&w, now + 13 * MINUTE).await.unwrap();
    tick(&w, now + 50 * MINUTE).await.unwrap();
    let got = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(got["title"], "Trove: Solved: Disk not found");

    // A computer that goes silent, and a service that refuses. The alert waits until somebody takes it.
    let (refuses, no) = post_box("429 Too Many Requests");
    w.admin.call("PATCH", "/api/v1/alerts", json!({"push": {"url": refuses}})).await;
    let late = now + 5 * 24 * 60 * MINUTE;
    // The snapshots stop too, as far as this clock is concerned.
    tick(&w, late).await.unwrap();
    tick(&w, late + 61 * MINUTE).await.unwrap();
    assert!(
        no.recv_timeout(Duration::from_secs(5)).unwrap()["title"]
            .as_str()
            .unwrap()
            .contains("not connecting")
    );
    let failed = w.admin.get("/api/v1/alerts").await["failed"]["phone"].clone();
    assert!(failed.as_str().unwrap().contains("429: sorry"), "{failed}");
    tick(&w, late + 62 * MINUTE).await.unwrap();
    assert!(no.try_recv().is_err(), "not every minute");
    w.admin.call("PATCH", "/api/v1/alerts", json!({"push": {"url": url}})).await;
    // Not even a database that cannot be written holds it up, as on a full disk.
    let only = |on: &'static str| app.db.raw(|c| Ok(c.pragma_update(None, "query_only", on)?)).unwrap();
    only("ON");
    tick(&w, late + 63 * MINUTE).await.unwrap();
    let got = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(got["message"].as_str().unwrap().contains("laptop (Sam) has not connected for 5 days"), "{got}");
    tick(&w, late + 64 * MINUTE).await.unwrap();
    assert!(rx.try_recv().is_err(), "it was told");
    only("OFF");
    drop((app, laptop));
}

#[tokio::test(flavor = "multi_thread")]
async fn load_and_usage() {
    let w = World::new().await;
    let vera = w.key("Vera", "editor").await;
    assert_eq!(vera.call("GET", "/api/v1/load", Value::Null).await.status, 403);
    assert_eq!(vera.call("GET", "/api/v1/usage", Value::Null).await.status, 403);

    let data = vec![7u8; 300_000];
    let a = vera.raw("PUT", &w.at("/files?path=a.bin"), &[], data.clone()).await;
    assert_eq!(a.status, 200, "{:?}", a.body);
    let entry = a.json()["entry"]["entry_id"].as_str().unwrap().to_string();
    let got = vera.raw("GET", &w.at(&format!("/entries/{entry}/content")), &[], vec![]).await;
    assert_eq!(got.body.len(), data.len());
    // The figures are read every five seconds.
    let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let u = loop {
        let u = w.admin.get("/api/v1/usage").await;
        if u["total"]["download_bytes"] == 300_000 {
            break u;
        }
        assert!(std::time::Instant::now() < end, "{u}");
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    };
    let first = &u["items"][0];
    assert_eq!((&first["key_label"], &first["upload_bytes"]), (&json!("Vera"), &json!(300_000)), "{u}");
    assert_eq!(first["changes"], 1);
    assert_eq!(u["timeline"].as_array().unwrap().len(), 24);
    assert_eq!(u["timeline"].as_array().unwrap().iter().filter(|t| t["upload_bytes"] == 300_000).count(), 1);
    let one =
        w.admin.get(&format!("/api/v1/usage?hours=744&key_id={}", first["key_id"].as_str().unwrap())).await;
    assert_eq!((one["items"].as_array().unwrap().len(), one["timeline"].as_array().unwrap().len()), (1, 31));

    let l = w.admin.get("/api/v1/load?history=hour").await;
    assert!(l["now"]["memory"].as_f64().is_some_and(|m| m > 0.0), "{l}");
    assert!(!l["history"].as_array().unwrap().is_empty() && l["strains"].as_array().unwrap().is_empty());
    assert!(l["devices"].as_array().unwrap().iter().any(|d| d["key_label"] == "Vera"), "{l}");
    assert!(l["history"].as_array().unwrap().iter().any(|s| s["upload"].as_f64().unwrap() > 1000.0), "{l}");

    // What was counted outlives the server.
    let mut w = w;
    w.restart().await;
    let u = w.admin.get("/api/v1/usage?hours=1").await;
    assert_eq!(u["total"]["upload_bytes"], 300_000, "{u}");
}
