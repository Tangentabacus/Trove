//! Mass changes by one computer, and going back to an earlier time (docs/protocol.md §6.5, docs/storage.md §5).

mod common;

use common::{Client, World, until};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, path::Path, time::Duration};
use trove_core::{
    hash::Content,
    id,
    time::{format, now_ms},
};

/// What an encrypted file looks like.
fn noise(n: usize) -> Vec<u8> {
    let mut v = vec![0; 3000];
    blake3::Hasher::new().update(&n.to_le_bytes()).finalize_xof().fill(&mut v);
    v
}

fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in fs::read_dir(d).into_iter().flatten().flatten() {
            if e.file_name() == ".trove" {
                continue;
            }
            let name = e.path().strip_prefix(dir).unwrap().to_str().unwrap().to_string();
            if e.path().is_dir() {
                out.insert(format!("{name}/"), vec![]);
                todo.push(e.path());
            } else if let Ok(data) = fs::read(e.path()) {
                out.insert(name, data);
            }
        }
    }
    out
}
async fn become_(what: &str, dir: &Path, want: &BTreeMap<String, Vec<u8>>) {
    for _ in 0..400 {
        if files(dir) == *want {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let have = files(dir);
    let names = |a: &BTreeMap<String, Vec<u8>>, b: &BTreeMap<String, Vec<u8>>| {
        a.iter().filter(|(k, v)| b.get(*k) != Some(v)).map(|(k, _)| k.clone()).take(10).collect::<Vec<_>>()
    };
    panic!("{what}: wrong or too much: {:?}, missing: {:?}", names(&have, want), names(want, &have));
}

struct Pc<'a> {
    w: &'a World,
    api: Client,
    batch: u64,
}

impl Pc<'_> {
    async fn new<'a>(w: &'a World, name: &str) -> Pc<'a> {
        Pc { w, api: w.computer(name).await, batch: 0 }
    }
    async fn send(&mut self, ops: Vec<Value>) -> Vec<Value> {
        self.batch += 1;
        let v = self.api.post(&self.w.at("/ops"), json!({"batch": self.batch, "ops": ops})).await;
        v["results"].as_array().unwrap().clone()
    }
    async fn data(&self, bytes: &[u8]) -> Value {
        let (c, _) = self.api.upload(&self.w.folder, bytes).await;
        json!({"size": c.size, "mtime": format(now_ms()), "content_hash": c.hash, "blocks": c.blocks})
    }
    async fn create(&mut self, parent: Option<&str>, name: &str, bytes: Option<&[u8]>) -> String {
        let id = id::new("ent_", now_ms());
        let mut op =
            json!({"op": "create", "entry_id": id, "type": "dir", "parent_id": parent, "name": name});
        if let Some(b) = bytes {
            merge(&mut op, self.data(b).await);
            op["type"] = "file".into();
        }
        assert_eq!(self.send(vec![op]).await[0]["status"], "applied");
        id
    }
    /// Many small texts in a directory.
    async fn fill(&mut self, dir: &str, n: usize) -> Vec<String> {
        let mut ops = Vec::new();
        for i in 0..n {
            let mut op = json!({"op": "create", "entry_id": id::new("ent_", now_ms()), "type": "file", "parent_id": dir, "name": format!("{i}.txt")});
            merge(&mut op, self.data(text(i).as_bytes()).await);
            ops.push(op);
        }
        self.send(ops).await.iter().map(|r| r["entry_id"].as_str().unwrap().to_string()).collect()
    }
    async fn modify(&self, id: &str, old: &[u8], new: &[u8]) -> Value {
        let mut op = json!({"op": "modify", "entry_id": id, "base_content": Content::of(old).hash});
        merge(&mut op, self.data(new).await);
        op
    }
}
fn text(i: usize) -> String {
    format!("This is letter number {i}.")
}
fn merge(a: &mut Value, b: Value) {
    a.as_object_mut().unwrap().extend(b.as_object().unwrap().clone());
}
fn delete(id: &str, old: &[u8]) -> Value {
    json!({"op": "delete", "entry_id": id, "base_content": Content::of(old).hash})
}
fn all(results: &[Value], status: &str) -> usize {
    results.iter().filter(|r| r["status"] == status).count()
}
/// Makes everything so far look older than it is.
fn age(w: &World) {
    w.db().execute("UPDATE change SET at=at-?1", [3 * 3_600_000]).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn encrypted_files_wait_and_come_back() {
    let w = World::new().await;
    let mut pc = Pc::new(&w, "laptop").await;
    let mut other = Pc::new(&w, "desktop").await;
    let dir = pc.create(None, "Letters", None).await;
    let ids = pc.fill(&dir, 120).await;
    age(&w);
    until("they are on disk", || files(&w.files()).len() == 121).await;
    let good = files(&w.files());

    // A few at a time get through. Each is renamed too.
    let mut ops = Vec::new();
    for (i, id) in ids.iter().enumerate() {
        ops.push(pc.modify(id, text(i).as_bytes(), &noise(i)).await);
        ops.push(json!({"op": "move", "entry_id": id, "parent_id": dir, "name": format!("{i}.txt.locked")}));
    }
    let first = pc.send(ops.drain(..60).collect()).await;
    assert_eq!(all(&first, "applied"), 60);
    assert_eq!(w.admin.get("/api/v1/holds").await["items"], json!([]));
    // From the 50th on it is noticed.
    let rest = pc.send(ops.clone()).await;
    assert_eq!((all(&rest, "applied"), all(&rest, "rejected")), (90, 90));
    assert!(rest.iter().all(|r| r["status"] == "applied" || r["reason"] == "held"));
    // New files, ordinary edits and other computers go on.
    let new = pc.create(None, "new.txt", Some(b"new")).await;
    let edit = pc.modify(&new, b"new", b"newer").await;
    assert_eq!(pc.send(vec![edit]).await[0]["status"], "applied");
    let theirs = other.modify(&ids[119], text(119).as_bytes(), b"an edit elsewhere").await;
    assert_eq!(other.send(vec![theirs]).await[0]["status"], "applied");
    // A repeat stays held and is not counted twice.
    assert_eq!(all(&pc.send(ops.iter().step_by(2).take(5).cloned().collect()).await, "rejected"), 5);

    let h = &w.admin.get("/api/v1/holds").await["items"][0];
    assert_eq!(
        (&h["kind"], &h["files"], &h["device_name"]),
        (&json!("damaged"), &json!(120), &json!("laptop"))
    );
    let status = w.admin.get("/api/v1/status").await.to_string();
    assert!(status.contains("120 files in Files became unreadable"), "{status}");
    let answer = std::format!("/api/v1/holds/{}/answer", h["hold_id"].as_str().unwrap());
    // Nobody else hears of it or can answer.
    let stranger = w.key("Kim", "editor").await;
    assert_eq!(stranger.get("/api/v1/holds").await["items"], json!([]));
    assert_eq!(stranger.call("POST", &answer, json!({"answer": "allow"})).await.status, 404);

    w.admin.post(&answer, json!({"answer": "undo"})).await;
    assert_eq!(w.admin.get("/api/v1/holds").await["items"], json!([]));
    // The computer tries again, and is told that it worked. Then it learns that all is as before.
    let held: Vec<Value> = ops.iter().step_by(2).take(89).cloned().collect();
    assert_eq!(all(&pc.send(held).await, "applied"), 89);
    let mut want = good.clone();
    want.insert("new.txt".into(), b"newer".to_vec());
    want.insert("Letters/119.txt.locked".into(), b"an edit elsewhere".to_vec());
    want.remove("Letters/119.txt");
    become_("undone", &w.files(), &want).await;
    assert_eq!(w.admin.get("/api/v1/holds").await["items"], json!([]));
    // What the computer had made of a file is still there as an older version.
    let v = w.admin.get(&w.at(&std::format!("/entries/{}/versions", ids[50]))).await;
    assert!(v.to_string().contains(&Content::of(&noise(50)).hash.to_string()), "{v}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mass_deletion_waits_for_a_yes() {
    let mut w = World::new().await;
    let mut pc = Pc::new(&w, "laptop").await;
    let dir = pc.create(None, "Old", None).await;
    let ids = pc.fill(&dir, 150).await;
    let keep = pc.create(None, "keep.txt", Some(b"keep")).await;
    // What came just now may go again.
    let ops: Vec<Value> = ids.iter().enumerate().map(|(i, id)| delete(id, text(i).as_bytes())).collect();
    assert_eq!(all(&pc.send(ops[..100].to_vec()).await, "applied"), 100);
    let ids = [pc.fill(&dir, 100).await, ids[100..].to_vec()].concat();
    age(&w);
    let texts: Vec<usize> = (0..100).chain(100..150).collect();
    let mut ops: Vec<Value> = ids.iter().zip(texts).map(|(id, i)| delete(id, text(i).as_bytes())).collect();
    // The directory goes with its files.
    ops.push(json!({"op": "delete", "entry_id": dir}));
    let r = pc.send(ops.clone()).await;
    assert_eq!(all(&r, "rejected"), 151);
    // Editing goes on.
    let edit = pc.modify(&keep, b"keep", b"kept").await;
    assert_eq!(pc.send(vec![edit]).await[0]["status"], "applied");
    // It outlives a restart.
    let batch = pc.batch;
    let token = pc.api.token.clone();
    w.restart().await;
    w.ready(&w.folder.clone()).await;
    let mut pc = Pc { w: &w, api: w.admin.with(&token), batch };
    let h = w.admin.get("/api/v1/holds").await["items"][0].clone();
    assert_eq!((&h["kind"], &h["files"]), (&json!("deleted"), &json!(150)));
    let answer = std::format!("/api/v1/holds/{}/answer", h["hold_id"].as_str().unwrap());
    // The computer itself may answer, because the question is about it.
    pc.api.post(&answer, json!({"answer": "allow"})).await;
    assert_eq!(all(&pc.send(ops).await, "applied"), 151);
    until("they are gone", || !w.files().join("Old").exists()).await;
    assert_eq!(fs::read(w.files().join("keep.txt")).unwrap(), b"kept");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_goes_back_in_time() {
    let w = World::new().await;
    let mut pc = Pc::new(&w, "laptop").await;
    let a = pc.create(None, "A", None).await;
    let b = pc.create(None, "B", None).await;
    let inner = pc.create(Some(&a), "Inner", None).await;
    let one = pc.create(Some(&a), "one.txt", Some(b"one")).await;
    let two = pc.create(Some(&a), "two.txt", Some(b"two")).await;
    let deep = pc.create(Some(&inner), "deep.txt", Some(b"deep")).await;
    let other = pc.create(Some(&b), "other.txt", Some(b"other")).await;
    let before = [
        ("A/", ""),
        ("B/", ""),
        ("A/Inner/", ""),
        ("A/one.txt", "one"),
        ("A/two.txt", "two"),
        ("A/Inner/deep.txt", "deep"),
        ("B/other.txt", "other"),
    ];
    let before: BTreeMap<String, Vec<u8>> =
        before.iter().map(|(n, d)| (n.to_string(), d.as_bytes().to_vec())).collect();
    become_("the start", &w.files(), &before).await;
    let early = format(1_000_000);
    assert_eq!(
        w.admin.call("GET", &w.at(&std::format!("/rewind?at={early}")), Value::Null).await.code(),
        "invalid_request"
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    let then = format(now_ms());
    tokio::time::sleep(Duration::from_millis(20)).await;

    // Two files swap names, a directory changes places with the one it was in, and more.
    let mv = |id: &str, parent: Option<&str>, name: &str| json!({"op": "move", "entry_id": id, "parent_id": parent, "name": name});
    let edit = pc.modify(&deep, b"deep", b"deeper").await;
    let r = pc
        .send(vec![
            mv(&one, Some(&a), "t"),
            mv(&two, Some(&a), "one.txt"),
            mv(&one, Some(&a), "two.txt"),
            mv(&inner, None, "Outer"),
            mv(&a, Some(&inner), "Inner"),
            edit,
            delete(&other, b"other"),
            json!({"op": "delete", "entry_id": b}),
        ])
        .await;
    assert_eq!(all(&r, "applied"), 8, "{r:?}");
    // Something new has the name of something that was deleted.
    let b2 = pc.create(None, "B", None).await;
    pc.create(Some(&b2), "new.txt", Some(b"new")).await;
    let after: BTreeMap<String, Vec<u8>> = [
        ("Outer/", ""),
        ("Outer/deep.txt", "deeper"),
        ("Outer/Inner/", ""),
        ("Outer/Inner/one.txt", "two"),
        ("Outer/Inner/two.txt", "one"),
        ("B/", ""),
        ("B/new.txt", "new"),
    ]
    .iter()
    .map(|(n, d)| (n.to_string(), d.as_bytes().to_vec()))
    .collect();
    become_("the changes", &w.files(), &after).await;

    let v = w.admin.get(&w.at(&std::format!("/rewind?at={then}"))).await;
    assert_eq!(
        (&v["changed"], &v["deleted"], &v["added"], &v["not_recoverable"]),
        (&json!(1), &json!(1), &json!(1), &json!(0)),
        "{v}"
    );
    // Outer, Inner and the old B come back, and the new B was not there.
    assert_eq!((&v["directories"], &v["added_directories"]), (&json!(3), &json!(1)), "{v}");
    let viewer = w.key("Kim", "viewer").await;
    assert_eq!(viewer.call("POST", &w.at("/rewind"), json!({"at": then})).await.status, 403);

    // What is new stays unless it is asked to go.
    let v = w.admin.post(&w.at("/rewind"), json!({"at": then})).await;
    let mut want = before.clone();
    want.insert("B (conflict copy)/".into(), vec![]);
    want.insert("B (conflict copy)/new.txt".into(), b"new".to_vec());
    become_("back, with what is new", &w.files(), &want).await;
    // A mistake can be undone the same way.
    let undo = v["undo_at"].clone();
    w.admin.post(&w.at("/rewind"), json!({"at": undo, "remove_added": true})).await;
    become_("forward again", &w.files(), &after).await;
    w.admin.post(&w.at("/rewind"), json!({"at": then, "remove_added": true})).await;
    become_("back", &w.files(), &before).await;

    // Only one directory.
    tokio::time::sleep(Duration::from_millis(20)).await;
    let then = format(now_ms());
    tokio::time::sleep(Duration::from_millis(20)).await;
    let ops = vec![
        pc.modify(&one, b"one", b"1").await,
        pc.modify(&other, b"other", b"changed").await,
        mv(&two, Some(&b), "two.txt"),
    ];
    assert_eq!(all(&pc.send(ops).await, "applied"), 3);
    w.admin.post(&w.at("/rewind"), json!({"at": then, "entry_id": a})).await;
    let mut want = before.clone();
    want.insert("B/other.txt".into(), b"changed".to_vec());
    become_("only one directory", &w.files(), &want).await;
}
