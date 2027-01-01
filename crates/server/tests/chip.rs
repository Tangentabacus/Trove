//! Computers that are tied to their security chip (docs/keys.md §10). A key in memory stands in for the chip.

mod common;

use common::{Client, World};
use ring::{
    rand::SystemRandom,
    signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair},
};
use serde_json::{Value, json};
use trove_core::chip::{hex, message_for};

struct Chip(EcdsaKeyPair);

impl Chip {
    fn new() -> Chip {
        let (r, a) = (SystemRandom::new(), &ECDSA_P256_SHA256_FIXED_SIGNING);
        let k = EcdsaKeyPair::generate_pkcs8(a, &r).unwrap();
        Chip(EcdsaKeyPair::from_pkcs8(a, k.as_ref(), &r).unwrap())
    }
    /// What the app sends for a challenge.
    fn proof(&self, token: &str, challenge: &str) -> Value {
        let s = self.0.sign(&SystemRandom::new(), &message_for(token, challenge)).unwrap();
        json!({"challenge": challenge, "signature": hex(s.as_ref()), "public_key": hex(self.0.public_key().as_ref())})
    }
    async fn prove(&self, c: &Client) -> common::Answer {
        let v = c.get("/api/v1/self/challenge").await;
        c.call("POST", "/api/v1/self/proof", self.proof(&c.token, v["challenge"].as_str().unwrap())).await
    }
    async fn session(&self, c: &Client) -> Client {
        let a = self.prove(c).await;
        assert_eq!(a.status, 200, "{:?}", a.body);
        c.with(a.json()["token"].as_str().unwrap())
    }
}

async fn code(c: &Client, method: &str, path: &str) -> String {
    c.call(method, path, Value::Null).await.code()
}
const ME: &str = "/api/v1/self";

#[tokio::test(flavor = "multi_thread")]
async fn a_copied_token_opens_nothing() {
    let mut w = World::new().await;
    let c = w.computer("Laptop").await;
    // As before, until the computer has shown a chip.
    let id = c.get(ME).await["device"]["device_id"].as_str().unwrap().to_string();
    let (mine, other) = (Chip::new(), Chip::new());
    let s = mine.session(&c).await;
    assert!(s.get(ME).await["device"]["chip_since"].is_string());
    assert_eq!(s.get(ME).await["device"]["device_id"], id.as_str());

    // The token is all that a copy of the disk has.
    for (m, p) in [("GET", ME), ("GET", "/api/v1/stream"), ("GET", &w.at("/changes")), ("POST", "/mcp")] {
        assert_eq!(code(&c, m, p).await, "unauthorized", "{p}");
    }
    assert_eq!(code(&c, "DELETE", &format!("/api/v1/devices/{id}")).await, "unauthorized");
    assert_eq!(other.prove(&c).await.code(), "chip_wrong");
    // It is no guessing, so it does not shut out the computers next to it, however often it is tried.
    for _ in 0..15 {
        assert_eq!(code(&c, "GET", ME).await, "unauthorized");
    }
    let log = w.admin.get("/api/v1/events?type=auth.denied").await;
    let e = &log["items"][0];
    assert_eq!((e["data"]["reason"].as_str(), e["device_name"].as_str()), (Some("chip"), Some("Laptop")));

    // A signature is good once, and only for the computer that it was made for.
    let ask = c.get("/api/v1/self/challenge").await;
    let proof = mine.proof(&c.token, ask["challenge"].as_str().unwrap());
    let d = w.computer("Desk").await;
    assert_eq!(d.call("POST", "/api/v1/self/proof", proof.clone()).await.code(), "invalid_request");
    let ask = c.get("/api/v1/self/challenge").await;
    let proof = mine.proof(&c.token, ask["challenge"].as_str().unwrap());
    assert_eq!(c.call("POST", "/api/v1/self/proof", proof.clone()).await.status, 200);
    assert_eq!(c.call("POST", "/api/v1/self/proof", proof).await.code(), "invalid_request");

    // Sessions end with the server's memory, and make no noise.
    w.restart().await;
    let (c, s) = (w.admin.with(&c.token), w.admin.with(&s.token));
    for _ in 0..15 {
        assert_eq!(code(&s, "GET", ME).await, "session_expired");
    }
    let s = mine.session(&c).await;
    s.get(ME).await;

    // Cut off means cut off.
    w.admin.delete(&format!("/api/v1/devices/{id}")).await;
    assert_eq!(code(&s, "GET", ME).await, "unauthorized");
    assert_eq!(code(&c, "GET", "/api/v1/self/challenge").await, "unauthorized");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_admin_can_reset_it() {
    let w = World::new().await;
    let c = w.computer("Laptop").await;
    let (old, new) = (Chip::new(), Chip::new());
    let s = old.session(&c).await;
    let id = s.get(ME).await["device"]["device_id"].as_str().unwrap().to_string();
    let path = format!("/api/v1/devices/{id}/chip");
    // Not the computer itself, and nobody without the admin scope.
    assert_eq!(code(&s, "DELETE", &path).await, "forbidden");
    assert_eq!(code(&w.key("Vera", "owner").await, "DELETE", &path).await, "forbidden");
    assert_eq!(new.prove(&c).await.code(), "chip_wrong");

    let d = w.admin.delete(&path).await;
    assert!(d["chip_since"].is_null());
    assert_eq!(code(&s, "GET", ME).await, "session_expired");
    // The new chip takes the place by itself, and the old one is a stranger.
    new.session(&c).await.get(ME).await;
    assert_eq!(old.prove(&c).await.code(), "chip_wrong");
    let log = w.admin.get("/api/v1/events?type=device.chip").await;
    let on: Vec<_> = log["items"].as_array().unwrap().iter().map(|e| e["data"]["on"].clone()).collect();
    assert_eq!(on, [json!(true), json!(false), json!(true)]);

    // Connected again with the key instead, the computer is in the list once.
    let v =
        w.admin.post("/api/v1/devices", json!({"kind": "sync", "name": "Laptop", "replaces": c.token})).await;
    assert!(v["token"].is_string());
    let all = w.admin.get("/api/v1/devices").await;
    let live = |d: &&Value| d["kind"] == "sync" && d["revoked_at"].is_null();
    assert_eq!(all["items"].as_array().unwrap().iter().filter(live).count(), 1);
    // Nobody can cut off a computer of somebody else like this.
    let vera = w.key("Vera", "viewer").await;
    let mine = w.admin.with(v["token"].as_str().unwrap());
    vera.post("/api/v1/devices", json!({"kind": "sync", "name": "X", "replaces": mine.token})).await;
    mine.get(ME).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn it_can_be_off_or_required() {
    let w = World::new().await;
    let (with, without) = (w.computer("New").await, w.computer("Old").await);
    let chip = Chip::new();
    let s = chip.session(&with).await;
    let set = |v: &'static str| w.admin.patch("/api/v1/config", json!({"chip_check": v}));
    set("off").await;
    with.get(ME).await;
    s.get(ME).await;
    assert_eq!(with.get("/api/v1/self/challenge").await["check"], false);
    set("required").await;
    assert_eq!(code(&with, "GET", ME).await, "unauthorized");
    chip.session(&with).await.get(ME).await;
    assert_eq!(code(&without, "GET", ME).await, "chip_required");
    // Browsers and keys have no chip and need none.
    w.admin.get(ME).await;
    let b = w.admin.post("/api/v1/devices", json!({"kind": "browser", "name": "Page"})).await;
    w.admin.with(b["token"].as_str().unwrap()).get(ME).await;
    set("on").await;
    let id = without.get(ME).await["device"]["device_id"].as_str().unwrap().to_string();
    set("required").await;
    without.delete(&format!("/api/v1/devices/{id}")).await;
}
