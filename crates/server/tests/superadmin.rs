//! The super admin, admins and codes from a phone (docs/keys.md §2 and §11).

mod common;
use common::*;
use serde_json::{Value, json};
use trove_core::time::now_ms;
use trove_server::{alerts, server, superadmin};

#[tokio::test(flavor = "multi_thread")]
async fn signing_in() {
    let (w, key) = World::with_super_admin().await;
    let top = w.admin.with(&key);
    // The key alone opens nothing, in any way.
    for (m, path, body) in [
        ("GET", "/api/v1/self", Value::Null),
        ("GET", "/api/v1/keys", Value::Null),
        ("POST", "/api/v1/handoff", json!({"kind": "browser"})),
        ("POST", "/api/v1/self/code/confirm", json!({"code": "123456"})),
        ("POST", "/mcp", json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})),
    ] {
        assert_eq!(top.call(m, path, body).await.code(), "code_required", "{path}");
    }
    let sync = json!({"kind": "sync", "name": "laptop", "code": "123456"});
    assert_eq!(top.call("POST", "/api/v1/devices", sync).await.code(), "invalid_request");
    assert_eq!(page(&w, &key, json!({})).await.code(), "code_setup_required");
    assert_eq!(page(&w, &key, json!({"code": "123456"})).await.code(), "code_setup_required");

    let (c, mut phone, recovery) = first(&w, &key).await;
    assert_eq!(recovery.len(), 8);
    let me = c.get("/api/v1/self").await;
    assert_eq!((&me["role"], &me["access"]), (&json!("super"), &json!([])));
    assert!(me["code_since"].is_string());
    // Nobody can scan again, and a code works once.
    assert_eq!(top.call("POST", "/api/v1/self/code", json!({})).await.code(), "invalid_request");
    assert_eq!(page(&w, &key, json!({})).await.code(), "code_required");
    let code = phone.code();
    assert_eq!(page(&w, &key, json!({"code": code})).await.status, 200);
    assert_eq!(page(&w, &key, json!({"code": code})).await.code(), "code_wrong");
    // So does a recovery code, however it is written.
    let r = recovery[0].to_uppercase().replace('-', " ");
    assert_eq!(page(&w, &key, json!({"code": r})).await.status, 200);
    assert_eq!(page(&w, &key, json!({"code": r})).await.code(), "code_wrong");
    // A browser is never remembered for it.
    assert_eq!(page(&w, &key, json!({"known_browser": "x"})).await.code(), "code_required");

    // The session ends without use. What the page asks by itself is no use.
    let ends = || -> i64 {
        let q = "SELECT max(expires_at) FROM device JOIN key USING (key_id) WHERE scopes LIKE '%super%' AND token_hash NOTNULL";
        w.db().query_row(q, [], |r| r.get(0)).unwrap()
    };
    assert!(ends() - now_ms() <= superadmin::IDLE);
    let soon = now_ms() + 100_000;
    w.db().execute("UPDATE device SET expires_at=?1 WHERE kind='browser'", [soon]).unwrap();
    c.get("/api/v1/self").await;
    w.app().flush_log();
    assert_eq!(ends(), soon);
    assert_eq!(c.raw("GET", "/api/v1/self", &[("x-trove-used", "1")], "").await.status, 200);
    w.app().flush_log();
    assert!(ends() > soon);
    // However much it is used, it ends within the day.
    w.db()
        .execute("UPDATE device SET created_at=created_at-?1 WHERE kind='browser'", [superadmin::LONGEST])
        .unwrap();
    assert_eq!(c.call("GET", "/api/v1/self", Value::Null).await.code(), "unauthorized");

    // Guessing ends soon, for the right code too.
    let mut last = String::new();
    for _ in 0..8 {
        last = page(&w, &key, json!({"code": "000 000"})).await.code();
    }
    assert_eq!(last, "rate_limited");
    later(&w, &mut phone);
    assert_eq!(page(&w, &key, json!({"code": phone.code()})).await.code(), "rate_limited");

    // Each of these goes out as an alert, and none is a problem on the overview.
    let app = w.app();
    app.flush_log();
    let news = app.db.read(|c| superadmin::news(app, c, now_ms())).unwrap();
    let count = |s: &str| news.iter().filter(|p| p.text.contains(s)).count();
    assert_eq!(count("signed in"), 3, "{:?}", news.iter().map(|p| &p.text).collect::<Vec<_>>());
    assert!(count("wrong code") >= 1);
    alerts::tick(app, now_ms());
    assert!(!w.admin.get("/api/v1/status").await["problems"].to_string().contains("super_admin"));

    // The command on the server is the way back. It ends the old key, its pages and the phone.
    let new = server::recover_super_admin(&settings(&w.dir.0)).unwrap();
    assert_eq!(page(&w, &key, json!({"code": "123456"})).await.code(), "unauthorized");
    let (again, ..) = first(&w, &new).await;
    assert_eq!(again.get("/api/v1/self").await["key_id"], me["key_id"]);
    assert_eq!(w.admin.get("/api/v1/self").await["label"], "Sam");
    let log = w.admin.raw("GET", "/api/v1/events/export", &[], "").await;
    let log = String::from_utf8(log.body.to_vec()).unwrap();
    assert!(log.contains("replaced by a command on the server"));
    for s in [&key[4..], &new[4..], &recovery[1], &r, &code, "otpauth"] {
        assert!(!log.contains(s), "a secret is in the log: {s}");
    }
}

/// What only the super admin may do, and every way an admin could try to get there.
#[tokio::test(flavor = "multi_thread")]
async fn admins_and_the_super_admin() {
    let (w, key) = World::with_super_admin().await;
    let (top, mut phone, _) = first(&w, &key).await;
    let keys = w.admin.get("/api/v1/keys").await["items"].clone();
    let id = |role: &str| {
        let k = keys.as_array().unwrap().iter().find(|k| k["role"] == role).unwrap();
        k["key_id"].as_str().unwrap().to_string()
    };
    let (sam, super_id) = (id("admin"), id("super"));

    let vera = w.key("Vera", "editor").await;
    let vera_id = vera.get("/api/v1/self").await["key_id"].as_str().unwrap().to_string();
    let at = |id: &str, tail: &str| format!("/api/v1/keys/{id}{tail}");
    let as_admin = json!({"scopes": ["admin"]});

    // Each needs a code of its own. One that fails gives it back.
    later(&w, &mut phone);
    assert_eq!(top.call("PATCH", &at(&vera_id, ""), as_admin.clone()).await.code(), "code_required");
    confirm(&top, &mut phone).await;
    assert_eq!(top.call("PATCH", &at("key_none", ""), as_admin.clone()).await.code(), "not_found");
    top.patch(&at(&vera_id, ""), as_admin.clone()).await;
    assert_eq!(top.call("DELETE", &at(&vera_id, ""), Value::Null).await.code(), "code_required");
    // Vera keeps the folder and can run the server, too.
    let me = vera.get("/api/v1/self").await;
    assert_eq!((&me["role"], &me["access"][0]["role"]), (&json!("admin"), &json!("editor")));
    vera.post("/api/v1/keys", json!({"label": "Tim"})).await;
    let boss_pc = w.admin.post("/api/v1/devices", json!({"kind": "sync", "name": "pc"})).await;
    let pc = format!("/api/v1/devices/{}", boss_pc["device_id"].as_str().unwrap());
    let super_page = top.get("/api/v1/self").await["device"]["device_id"].as_str().unwrap().to_string();

    let asked = w.admin.with("").post("/api/v1/key-requests", json!({"name": "Sam"})).await;
    let approve = format!("/api/v1/key-requests/{}/approve", asked["request_id"].as_str().unwrap());
    let place = json!({"kind": "directory", "path": "/nowhere"});
    for (m, path, body) in [
        ("POST", "/api/v1/keys".into(), json!({"label": "x", "scopes": ["admin"]})),
        ("PATCH", at(&vera_id, ""), json!({"scopes": []})),
        ("PATCH", at(&sam, ""), json!({"scopes": ["audit.read"]})),
        ("PATCH", at(&sam, ""), json!({"label": "Nobody"})),
        ("POST", at(&sam, "/roll"), json!({})),
        ("DELETE", at(&sam, ""), Value::Null),
        ("POST", at(&sam, "/deploy-link"), json!({})),
        ("DELETE", at(&sam, "/deploy-link"), Value::Null),
        ("DELETE", at(&sam, "/code"), Value::Null),
        ("POST", approve.clone(), json!({"key_id": sam, "code": "000000"})),
        ("POST", at(&super_id, "/roll"), json!({})),
        ("DELETE", at(&super_id, ""), Value::Null),
        ("DELETE", at(&super_id, "/code"), Value::Null),
        ("PATCH", at(&super_id, ""), json!({"scopes": []})),
        ("PATCH", at(&super_id, ""), json!({"label": "x"})),
        ("POST", approve, json!({"key_id": super_id, "code": "000000"})),
        ("DELETE", format!("/api/v1/devices/{super_page}"), Value::Null),
        ("DELETE", pc.clone(), Value::Null),
        ("PATCH", pc.clone(), json!({"name": "x"})),
        ("DELETE", format!("{pc}/chip"), Value::Null),
        ("PATCH", "/api/v1/config".into(), json!({"chip_check": "off"})),
        ("PATCH", "/api/v1/config".into(), json!({"server_name": "x", "trusted_proxies": ["10.0.0.1"]})),
        ("PATCH", "/api/v1/config".into(), json!({"event_retention_days": 30})),
        ("PATCH", "/api/v1/config".into(), json!({"address": "elsewhere.test"})),
        ("PATCH", "/api/v1/alerts".into(), json!({"push": null})),
        ("PUT", "/api/v1/backup".into(), place),
        ("DELETE", "/api/v1/backup".into(), Value::Null),
        ("POST", "/api/v1/backup/restore".into(), json!({})),
        ("PATCH", "/api/v1/away".into(), json!({"on": true})),
    ] {
        let a = vera.call(m, &path, body).await;
        assert_eq!(a.code(), "forbidden", "{m} {path}");
        assert!(a.json()["error"]["message"].as_str().unwrap().contains("super admin"), "{path}");
    }
    // Nor through the tools for agents.
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "update_key", "arguments": {"key_id": sam, "scopes": []}}});
    assert!(vera.post("/mcp", call).await.to_string().contains("super admin"));
    // Nobody can be made a second one.
    let more = json!({"label": "x", "scopes": ["super"]});
    assert_eq!(vera.call("POST", "/api/v1/keys", more).await.code(), "invalid_request");
    assert_eq!(vera.call("POST", "/api/v1/super-admin", json!({})).await.code(), "invalid_request");
    // Colors and groups are for every admin, and so are one's own computers and key.
    vera.patch(&at(&sam, ""), json!({"color": "pink", "group": "Office"})).await;
    vera.patch("/api/v1/config", json!({"server_name": "Home"})).await;
    let rolled = vera.post(&at(&vera_id, "/roll"), json!({})).await;
    let vera = w.admin.with(rolled["secret"].as_str().unwrap());

    // The super admin gets no files, from nobody.
    let role = json!({"role": "owner"});
    let access = w.at(&format!("/access/{super_id}"));
    assert_eq!(w.admin.call("PUT", &access, role.clone()).await.code(), "invalid_request");
    assert_eq!(vera.get("/api/v1/people").await["items"].as_array().unwrap().len(), 2);
    assert_eq!(top.call("POST", "/api/v1/handoff", json!({"kind": "sync"})).await.code(), "invalid_request");
    let f = top.post("/api/v1/folders", json!({"name": "Team", "owner": vera_id})).await;
    assert_eq!(f["role"], Value::Null);
    let folders = top.get("/api/v1/folders").await["items"].clone();
    let team = folders.as_array().unwrap().iter().find(|f| f["name"] == "Team").unwrap();
    assert_eq!(team["people"][0]["label"], "Vera");
    assert_eq!(top.post("/api/v1/folders", json!({"name": "Later"})).await["role"], Value::Null);
    let theirs = json!({"name": "x", "owner": sam});
    let tim = w.key("Tim", "owner").await;
    assert_eq!(tim.call("POST", "/api/v1/folders", theirs).await.code(), "forbidden");
    assert!(tim.get("/api/v1/folders").await["items"][0].get("people").is_none());

    // It cannot be left without one.
    later(&w, &mut phone);
    confirm(&top, &mut phone).await;
    assert_eq!(top.call("DELETE", &at(&super_id, ""), Value::Null).await.code(), "last_admin");
    top.patch(&at(&sam, ""), json!({"scopes": []})).await;
    assert_eq!(w.admin.call("GET", "/api/v1/keys", Value::Null).await.code(), "forbidden");
}

/// Codes that somebody turned on for themselves.
#[tokio::test(flavor = "multi_thread")]
async fn codes_for_everybody() {
    let (w, _) = World::with_super_admin().await;
    let me = w.admin.get("/api/v1/self").await["key_id"].as_str().unwrap().to_string();
    let laptop = w.computer("laptop").await;
    let v = w.admin.post("/api/v1/devices", json!({"kind": "browser", "name": "page"})).await;
    let first = w.admin.with(v["token"].as_str().unwrap());
    assert_eq!(first.call("DELETE", "/api/v1/devices/dev_none", Value::Null).await.code(), "not_found");
    let mut phone = Phone::scan(&first.post("/api/v1/self/code", json!({})).await);
    first.post("/api/v1/keys", json!({"label": "Tim"})).await;
    assert_eq!(
        first.call("POST", "/api/v1/self/code/confirm", json!({"code": "12"})).await.code(),
        "code_wrong"
    );
    let on = first.post("/api/v1/self/code/confirm", json!({"code": phone.code()})).await;
    assert_eq!(on["recovery_codes"].as_array().unwrap().len(), 8);
    let known = on["known_browser"].as_str().unwrap().to_string();

    // The computer that syncs is not asked, and the key alone opens nothing.
    laptop.get(&w.at("/changes")).await;
    laptop.post("/api/v1/handoff", json!({"kind": "browser"})).await;
    assert_eq!(laptop.call("POST", "/api/v1/handoff", json!({"kind": "sync"})).await.code(), "code_required");
    let key = w.admin.token.clone();
    assert_eq!(w.admin.call("GET", "/api/v1/self", Value::Null).await.code(), "code_required");
    let sync = |more: Value| {
        let mut b = json!({"kind": "sync", "name": "new"});
        b.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        b
    };
    for more in [json!({}), json!({"known_browser": known})] {
        assert_eq!(w.admin.call("POST", "/api/v1/devices", sync(more)).await.code(), "code_required");
    }

    // A new browser is asked, and after that it is known. Somebody else's is not.
    assert_eq!(page(&w, &key, json!({})).await.code(), "code_required");
    let a = page(&w, &key, json!({"code": phone.code()})).await.json();
    let mine = json!({"known_browser": a["known_browser"]});
    let v = page(&w, &key, mine.clone()).await.json();
    assert!(v.get("known_browser").is_none(), "{v}");
    let quiet = w.admin.with(v["token"].as_str().unwrap());
    let tim = w.admin.with(a["token"].as_str().unwrap()).post("/api/v1/keys", json!({"label": "Ann"})).await;

    // Everyday work goes on without a code. What could do harm takes one, which covers what follows.
    quiet.post(&w.at("/entries"), json!({"path": "/x"})).await;
    let tim_id = tim["key_id"].as_str().unwrap();
    quiet.patch(&format!("/api/v1/keys/{tim_id}"), json!({"color": "red", "group": "Kids"})).await;
    for (m, p, b) in [
        ("POST", "/api/v1/keys".to_string(), json!({"label": "x"})),
        ("DELETE", format!("/api/v1/keys/{tim_id}"), Value::Null),
        ("POST", format!("/api/v1/keys/{tim_id}/roll"), json!({})),
        ("POST", "/api/v1/handoff".to_string(), json!({"kind": "sync"})),
        ("DELETE", format!("/api/v1/keys/{me}/code"), Value::Null),
        ("PATCH", "/api/v1/config".to_string(), json!({"retention_days": 1})),
    ] {
        assert_eq!(quiet.call(m, &p, b).await.code(), "code_required", "{m} {p}");
    }
    later(&w, &mut phone);
    confirm(&quiet, &mut phone).await;
    quiet.post("/api/v1/keys", json!({"label": "x"})).await;
    // A computer that was connected with that code needs none, and neither do those that IT sets up.
    let code =
        quiet.post("/api/v1/handoff", json!({"kind": "sync"})).await["code"].as_str().unwrap().to_string();
    w.admin.with(&code).post("/api/v1/devices", sync(json!({}))).await;
    let link = quiet.post(&format!("/api/v1/keys/{me}/deploy-link"), json!({})).await;
    let link = link["link"].as_str().unwrap().split("key=").nth(1).unwrap().to_string();
    w.admin.with(&link).post("/api/v1/devices", sync(json!({}))).await;
    // Signing out never asks.
    let v = page(&w, &key, mine.clone()).await.json();
    let out = format!("/api/v1/devices/{}?keep_added=true", v["device_id"].as_str().unwrap());
    w.admin.with(v["token"].as_str().unwrap()).delete(&out).await;

    // Off again: the key is enough, and the browsers that were known are forgotten.
    quiet.delete(&format!("/api/v1/keys/{me}/code")).await;
    w.admin.get("/api/v1/self").await;
    let n: i64 = w.db().query_row("SELECT count(*) FROM known_browser", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 0);
}

/// A server from before 0.7: nothing changes until its admin makes a super admin.
#[tokio::test(flavor = "multi_thread")]
async fn older_servers() {
    let w = World::new().await;
    assert_eq!(w.admin.get("/api/v1/self").await["super_admin"], false);
    let ann = w.admin.post("/api/v1/keys", json!({"label": "Ann", "scopes": ["admin"]})).await;
    let ann = w.admin.with(ann["secret"].as_str().unwrap());
    let shown = w.admin.post("/api/v1/super-admin", json!({})).await;
    let key = shown["secret"].as_str().unwrap();
    // It is only shown so far.
    assert_eq!(page(&w, key, json!({})).await.code(), "unauthorized");
    ann.patch("/api/v1/config", json!({"chip_check": "on"})).await;
    for (who, key) in [(&ann, key), (&w.admin, ann.token.as_str())] {
        let a = who.call("POST", "/api/v1/super-admin", json!({"key": key})).await;
        assert_eq!(a.code(), "invalid_request");
    }
    assert_eq!(w.admin.post("/api/v1/super-admin", json!({"key": key})).await["created"], true);
    let me = w.admin.get("/api/v1/self").await;
    assert_eq!((&me["super_admin"], &me["access"][0]["role"]), (&json!(true), &json!("owner")));
    assert_eq!(ann.call("PATCH", "/api/v1/config", json!({"chip_check": "off"})).await.code(), "forbidden");
    first(&w, key).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn names_colors_and_groups() {
    let w = World::new().await;
    let vera = w.key("Vera", "viewer").await;
    let id = vera.get("/api/v1/self").await["key_id"].as_str().unwrap().to_string();
    let at = format!("/api/v1/keys/{id}");
    let own = w.admin.get(&at).await["color"].clone();
    let v = w.admin.patch(&at, json!({"label": "Vera B", "color": "amber", "group": " Office "})).await;
    assert_eq!(
        (&v["label"], &v["color"], &v["group"]),
        (&json!("Vera B"), &json!("amber"), &json!("Office"))
    );
    assert_eq!(w.admin.call("PATCH", &at, json!({"color": "beige"})).await.code(), "invalid_request");
    assert_eq!(vera.call("PATCH", &at, json!({"color": "red"})).await.code(), "forbidden");
    w.admin.post("/api/v1/groups/rename", json!({"from": "Office", "to": "Team"})).await;
    assert_eq!(w.admin.get(&at).await["group"], "Team");
    w.admin.post("/api/v1/groups/rename", json!({"from": "Team", "to": null})).await;
    let v = w.admin.patch(&at, json!({"color": null})).await;
    assert_eq!((&v["color"], &v["group"]), (&own, &Value::Null));
    let none = json!({"from": "Team", "to": "x"});
    assert_eq!(w.admin.call("POST", "/api/v1/groups/rename", none).await.code(), "not_found");
}
