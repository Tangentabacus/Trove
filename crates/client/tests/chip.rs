//! A computer that proves which one it is, against a real server (docs/keys.md §10).
#![cfg(unix)]

#[path = "../../server/tests/common/mod.rs"]
mod common;

use common::{Client, Dir, World, until};
use ring::{
    rand::SystemRandom,
    signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair},
};
use serde_json::{Value, json};
use std::{
    fs,
    sync::{Arc, Mutex},
};
use trove_client::{chip::Chip, config::Config, engine::Engine};

/// Stands in for a security chip. Without a key, it is one that was cleared or cannot be used.
#[derive(Default)]
struct Fake {
    key: Mutex<Option<EcdsaKeyPair>>,
    broken: bool,
}

impl Chip for Fake {
    fn public(&self) -> Result<Vec<u8>, String> {
        let k = self.key.lock().unwrap();
        Ok(k.as_ref().ok_or("there is no key")?.public_key().as_ref().to_vec())
    }
    fn renew(&self) -> Result<Vec<u8>, String> {
        if self.broken {
            return Err("there is no chip".into());
        }
        let (r, a) = (SystemRandom::new(), &ECDSA_P256_SHA256_FIXED_SIGNING);
        let k = EcdsaKeyPair::generate_pkcs8(a, &r).unwrap();
        *self.key.lock().unwrap() = Some(EcdsaKeyPair::from_pkcs8(a, k.as_ref(), &r).unwrap());
        self.public()
    }
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, String> {
        let k = self.key.lock().unwrap();
        let k = k.as_ref().ok_or("there is no key")?;
        Ok(k.sign(&SystemRandom::new(), message).unwrap().as_ref().to_vec())
    }
}

struct Computer {
    engine: Option<Arc<Engine>>,
    dir: Dir,
}

impl Computer {
    fn new(chip: Arc<Fake>) -> Computer {
        let mut c = Computer { engine: None, dir: Dir::new() };
        c.start(chip);
        c
    }
    fn start(&mut self, chip: Arc<Fake>) {
        self.engine = Some(Engine::start_with_chip(&self.dir.0.join("home"), chip).unwrap().unwrap());
    }
    async fn stop(&mut self) {
        let e = self.engine.take().unwrap();
        tokio::task::spawn_blocking(move || e.stop()).await.unwrap();
    }
    async fn ask(&self, v: Value) -> Result<Value, (&'static str, String)> {
        let e = self.engine.clone().unwrap();
        tokio::task::spawn_blocking(move || e.handle(&v)).await.unwrap()
    }
    async fn pair(&self, w: &World) -> Result<Value, (&'static str, String)> {
        let v = w.admin.post("/api/v1/handoff", json!({"kind": "sync"})).await;
        let link = v["link"].as_str().unwrap();
        let link = link.replace("nas.test", "127.0.0.1").replace(":9443", &format!(":{}", w.addr.port()));
        self.ask(json!({"do": "pair", "link": link, "name": "Laptop"})).await
    }
    async fn folder(&self, w: &World) {
        let v = json!({"do": "add_folder", "folder_id": w.folder, "path": self.dir.0.join("Files")});
        self.ask(v).await.unwrap();
    }
    fn state(&self) -> String {
        let s = self.engine.as_ref().unwrap().handle(&json!({"do": "status"})).unwrap();
        s["connection"]["state"].as_str().unwrap().into()
    }
    fn token(&self) -> String {
        Config::load(&self.dir.0.join("home")).unwrap().server.unwrap().token
    }
    async fn syncs(&self, w: &World, name: &str) {
        fs::write(self.dir.0.join("Files").join(name), name).unwrap();
        until("a file is on the server", || w.files().join(name).exists()).await;
    }
}

async fn computers(c: &Client) -> Vec<Value> {
    let all = c.get("/api/v1/devices").await;
    let live = |d: &&Value| d["kind"] == "sync" && d["revoked_at"].is_null();
    all["items"].as_array().unwrap().iter().filter(live).cloned().collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_chip_replaces_the_key_until_it_is_another_one() {
    let mut w = World::new().await;
    let chip = Arc::new(Fake::default());
    let mut c = Computer::new(chip.clone());
    c.pair(&w).await.unwrap();
    c.folder(&w).await;
    c.syncs(&w, "a.txt").await;
    let d = computers(&w.admin).await;
    assert!(d.len() == 1 && d[0]["chip_since"].is_string(), "{d:?}");
    // What is on the disk is worth nothing elsewhere.
    let copied = w.admin.with(&c.token());
    assert_eq!(copied.call("GET", "/api/v1/self", Value::Null).await.status, 401);

    // Both can start again, and nobody notices.
    c.stop().await;
    c.start(chip.clone());
    c.syncs(&w, "b.txt").await;
    let port = w.addr.port();
    w.server.take().unwrap().stop().await;
    let s = common::settings(&w.dir.0);
    let s = trove_server::server::Settings { listen: format!("127.0.0.1:{port}").parse().unwrap(), ..s };
    let s = trove_server::server::start(&s, trove_server::machine::Machine::look()).unwrap();
    w.admin = Client::new(&s, &w.admin.token);
    w.server = Some(s);
    c.syncs(&w, "c.txt").await;
    let denied = w.admin.get("/api/v1/events?type=auth.denied").await;
    assert_eq!(denied["items"].as_array().unwrap().len(), 1, "only the copy: {denied:#}");

    // The same disk with another chip. An admin resets it, and it goes on by itself.
    c.stop().await;
    let other = Arc::new(Fake::default());
    c.start(other.clone());
    until("the chip is wrong", || c.state() == "chip_wrong").await;
    assert!(other.public().is_err(), "a key was made that no server knows");
    let id = d[0]["device_id"].as_str().unwrap();
    w.admin.delete(&format!("/api/v1/devices/{id}/chip")).await;
    c.syncs(&w, "d.txt").await;

    // Or the person connects it again. The folder stays, and the computer is in the list once.
    c.stop().await;
    c.start(chip);
    until("the chip is wrong again", || c.state() == "chip_wrong").await;
    c.pair(&w).await.unwrap();
    c.syncs(&w, "e.txt").await;
    let d = computers(&w.admin).await;
    assert!(d.len() == 1 && d[0]["device_id"] != id && d[0]["chip_since"].is_string(), "{d:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_chip_it_works_unless_the_server_wants_one() {
    let w = World::new().await;
    let c = Computer::new(Arc::new(Fake { broken: true, ..Fake::default() }));
    c.pair(&w).await.unwrap();
    c.folder(&w).await;
    c.syncs(&w, "a.txt").await;
    assert!(computers(&w.admin).await[0]["chip_since"].is_null());

    w.admin.patch("/api/v1/config", json!({"chip_check": "required"})).await;
    let d = Computer::new(Arc::new(Fake { broken: true, ..Fake::default() }));
    assert_eq!(d.pair(&w).await.unwrap_err().0, "chip_required");
    assert_eq!(computers(&w.admin).await.len(), 1);
    Computer::new(Arc::default()).pair(&w).await.unwrap();
    // A computer that began without the check takes part once it is wanted.
    w.admin.patch("/api/v1/config", json!({"chip_check": "off"})).await;
    let e = Computer::new(Arc::default());
    e.pair(&w).await.unwrap();
    e.folder(&w).await;
    e.syncs(&w, "b.txt").await;
    w.admin.patch("/api/v1/config", json!({"chip_check": "required"})).await;
    e.syncs(&w, "c.txt").await;
    assert_eq!(computers(&w.admin).await.iter().filter(|d| d["chip_since"].is_string()).count(), 2);
}
