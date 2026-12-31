//! A whole server on a real disk, and a small client that talks to it over TLS.
#![allow(dead_code)]

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{HeaderMap, Request, client::conn::http2};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};
use trove_core::{
    frame,
    hash::{BLOCK_SIZE, Content},
    id,
    time::now_ms,
};
use trove_server::{
    machine::Machine,
    server::{self, Server, Settings},
    tls::Pinned,
};

pub struct Dir(pub PathBuf);
impl Dir {
    pub fn new() -> Dir {
        static N: AtomicU32 = AtomicU32::new(0);
        let base = std::env::var_os("TROVE_TEST_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
        let d = base.join(format!("trove-test-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&d).unwrap();
        Dir(d.canonicalize().unwrap())
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub struct World {
    pub dir: Dir,
    pub server: Option<Server>,
    pub addr: SocketAddr,
    pub admin: Client,
    pub folder: String,
}

pub fn settings(dir: &Path) -> Settings {
    Settings {
        data: dir.join("data"),
        listen: "127.0.0.1:0".parse().unwrap(),
        setup_code: Some("test-code".into()),
        plain_http: false,
        backup: Some(dir.join("second")),
    }
}

impl World {
    /// A server before its setup.
    pub async fn bare() -> World {
        let dir = Dir::new();
        let server = server::start(&settings(&dir.0), Machine::look()).unwrap();
        let admin = Client::new(&server, "");
        World { addr: server.addr, dir, admin, server: Some(server), folder: String::new() }
    }
    /// A server with an admin key and one folder, "Files". It has no super admin, like one from before 0.7, so
    /// this admin may do everything.
    pub async fn new() -> World {
        let w = World::with_super_admin().await.0;
        w.without_super_admin();
        w
    }
    pub fn without_super_admin(&self) {
        self.db()
            .execute_batch(
                "CREATE TEMP TABLE t AS SELECT key_id FROM key WHERE scopes LIKE '%\"super\"%';
                 DELETE FROM key_secret WHERE key_id IN (SELECT key_id FROM t);
                 DELETE FROM device WHERE key_id IN (SELECT key_id FROM t);
                 DELETE FROM key WHERE key_id IN (SELECT key_id FROM t);",
            )
            .unwrap();
    }
    /// The same, as it is from 0.7 on, and the key of the super admin.
    pub async fn with_super_admin() -> (World, String) {
        let mut w = World::bare().await;
        let v = w
            .admin
            .post("/api/v1/setup", json!({"code": "TEST CODE", "label": "Sam", "address": "nas.test"}))
            .await;
        w.admin.token = v["secret"].as_str().unwrap_or_else(|| panic!("{v}")).into();
        w.folder = v["access"][0]["folder_id"].as_str().unwrap().into();
        w.ready(&w.folder.clone()).await;
        (w, v["super_admin_key"].as_str().unwrap().into())
    }
    pub fn files(&self) -> PathBuf {
        self.dir.0.join("data/files/Files")
    }
    pub fn app(&self) -> &Arc<trove_server::app::App> {
        &self.server.as_ref().unwrap().app
    }
    pub fn db(&self) -> Connection {
        Connection::open(self.dir.0.join("data/trove.db")).unwrap()
    }
    pub async fn ready(&self, folder: &str) {
        let app = self.app().clone();
        let folder = folder.to_string();
        until("the folder is ready", || {
            app.disk(&folder).is_ok() && app.handle(&folder).unwrap().state().events.is_some()
        })
        .await;
    }
    pub async fn restart(&mut self) {
        self.server.take().unwrap().stop().await;
        let s = server::start(&settings(&self.dir.0), Machine::look()).unwrap();
        let token = self.admin.token.clone();
        self.admin = Client::new(&s, &token);
        self.addr = s.addr;
        self.server = Some(s);
    }
    /// A key with one role on the first folder.
    pub async fn key(&self, label: &str, role: &str) -> Client {
        let v = self
            .admin
            .post(
                "/api/v1/keys",
                json!({"label": label, "access": [{"folder_id": self.folder, "role": role}]}),
            )
            .await;
        self.admin.with(v["secret"].as_str().unwrap())
    }
    pub async fn computer(&self, name: &str) -> Client {
        let v = self.admin.post("/api/v1/devices", json!({"kind": "sync", "name": name})).await;
        self.admin.with(v["token"].as_str().unwrap_or_else(|| panic!("{v}")))
    }
    pub fn at(&self, tail: &str) -> String {
        format!("/api/v1/folders/{}{tail}", self.folder)
    }
}

/// Waits for something that happens by itself.
pub async fn until(what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(30);
    while !f() {
        assert!(Instant::now() < end, "waited too long until {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[derive(Clone)]
pub struct Client {
    addr: SocketAddr,
    pin: Option<String>,
    pub token: String,
}

pub struct Answer {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl Answer {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| panic!("{e}: {:?}", self.body))
    }
    pub fn code(&self) -> String {
        self.json()["error"]["code"].as_str().unwrap_or("none").into()
    }
    pub fn header(&self, n: &str) -> &str {
        self.headers.get(n).map_or("", |v| v.to_str().unwrap())
    }
}

type Conn<B = Full<Bytes>> = http2::SendRequest<B>;

impl Client {
    pub fn new(s: &Server, token: &str) -> Client {
        Client { addr: s.addr, pin: s.app.tls.as_ref().map(|t| t.pin()), token: token.into() }
    }
    pub fn with(&self, token: &str) -> Client {
        Client { token: token.into(), ..self.clone() }
    }

    pub async fn connect(&self) -> Conn {
        self.connect_with().await
    }
    /// A connection for bodies of any kind, such as one that arrives slowly.
    pub async fn connect_with<B>(&self) -> Conn<B>
    where
        B: hyper::body::Body<Data = Bytes> + Send + Unpin + 'static,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let tcp = tokio::net::TcpStream::connect(self.addr).await.unwrap();
        tcp.set_nodelay(true).unwrap();
        let mut config = Pinned::client(self.pin.clone().unwrap()).unwrap();
        config.alpn_protocols = vec![b"h2".to_vec()];
        let tls = tokio_rustls::TlsConnector::from(Arc::new(config));
        let s = tls.connect("nas.test".try_into().unwrap(), tcp).await.unwrap();
        let (send, conn) = http2::Builder::new(TokioExecutor::new())
            .initial_stream_window_size(8 << 20)
            .initial_connection_window_size(32 << 20)
            .handshake(TokioIo::new(s))
            .await
            .unwrap();
        tokio::spawn(conn);
        send
    }

    pub fn request(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: impl Into<Bytes>,
    ) -> Request<Full<Bytes>> {
        let mut r = Request::builder().method(method).uri(format!("https://nas.test{path}"));
        if !self.token.is_empty() {
            r = r.header("authorization", format!("Bearer {}", self.token));
        }
        for (k, v) in headers {
            r = r.header(*k, *v);
        }
        r.body(Full::new(body.into())).unwrap()
    }

    pub async fn raw(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: impl Into<Bytes>,
    ) -> Answer {
        let mut conn = self.connect().await;
        send(&mut conn, self.request(method, path, headers, body)).await
    }
    pub async fn call(&self, method: &str, path: &str, body: Value) -> Answer {
        let body = if body.is_null() { vec![] } else { serde_json::to_vec(&body).unwrap() };
        self.raw(method, path, &[], body).await
    }
    async fn good(&self, method: &str, path: &str, body: Value) -> Value {
        let a = self.call(method, path, body).await;
        assert_eq!(a.status, 200, "{method} {path}: {:?}", a.body);
        a.json()
    }
    pub async fn get(&self, path: &str) -> Value {
        self.good("GET", path, Value::Null).await
    }
    pub async fn post(&self, path: &str, body: Value) -> Value {
        self.good("POST", path, body).await
    }
    pub async fn put(&self, path: &str, body: Value) -> Value {
        self.good("PUT", path, body).await
    }
    pub async fn patch(&self, path: &str, body: Value) -> Value {
        self.good("PATCH", path, body).await
    }
    pub async fn delete(&self, path: &str) -> Value {
        self.good("DELETE", path, Value::Null).await
    }

    /// Announces a content and sends whatever the server lacks. Returns its hash and what was needed.
    pub async fn upload(&self, folder: &str, data: &[u8]) -> (Content, Value) {
        let c = Content::of(data);
        let v = self
            .post(
                &format!("/api/v1/folders/{folder}/uploads"),
                json!({"contents": [{"content_hash": c.hash, "size": c.size, "blocks": c.blocks}]}),
            )
            .await;
        let needed = v["uploads"][0]["needed"].clone();
        let mut body = Vec::new();
        for r in needed.as_array().unwrap() {
            for i in r[0].as_u64().unwrap()..=r[1].as_u64().unwrap() {
                let block = data.chunks(BLOCK_SIZE).nth(i as usize).unwrap();
                frame::write(&mut body, &c.hash, i as u32, Some(block));
            }
        }
        if !body.is_empty() {
            let a = self.raw("POST", &format!("/api/v1/folders/{folder}/blocks"), &[], body).await;
            assert_eq!(a.status, 200, "{:?}", a.body);
        }
        (c, needed)
    }
}

pub async fn send(conn: &mut Conn, r: Request<Full<Bytes>>) -> Answer {
    conn.ready().await.unwrap();
    // When the body fails at once, that can arrive before the head does.
    let Ok(r) = conn.send_request(r).await else {
        return Answer { status: 0, headers: Default::default(), body: Bytes::new() };
    };
    let (head, body) = r.into_parts();
    let body = body.collect().await.map(|b| b.to_bytes()).unwrap_or_default();
    Answer { status: head.status.as_u16(), headers: head.headers, body }
}

pub fn ulid() -> String {
    id::new("", now_ms())
}

/// What an authenticator app does with the secret it was shown.
pub struct Phone {
    secret: Vec<u8>,
    /// Each code works once, so tests move on by a step. The server takes the next one too.
    last: i64,
}
impl Phone {
    pub fn scan(v: &Value) -> Phone {
        let bits: String = v["secret"]
            .as_str()
            .unwrap()
            .bytes()
            .map(|c| format!("{:05b}", if c < b'A' { c - b'2' + 26 } else { c - b'A' }))
            .collect();
        let secret = (0..bits.len() / 8).map(|i| u8::from_str_radix(&bits[i * 8..i * 8 + 8], 2).unwrap());
        assert!(v["uri"].as_str().unwrap().starts_with("otpauth://totp/Trove:"));
        let qr = v["qr"].as_array().unwrap();
        assert!(qr.len() > 20 && qr.iter().all(|r| r.as_str().unwrap().len() == qr.len()));
        Phone { secret: secret.collect(), last: 0 }
    }
    pub fn code(&mut self) -> String {
        self.last = (now_ms() / 30_000 - 1).max(self.last + 1);
        format!("{:06}", trove_server::codes::code_at(&self.secret, self.last))
    }
}
/// Lets the server forget which codes were used, as if time had passed.
pub fn later(w: &World, p: &mut Phone) {
    w.db().execute("UPDATE second_factor SET last_step=0", []).unwrap();
    p.last = 0;
}

pub async fn page(w: &World, key: &str, more: Value) -> Answer {
    let mut body = json!({"kind": "browser", "name": "a page"});
    body.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    w.admin.with(key).call("POST", "/api/v1/devices", body).await
}
/// Signs the super admin in for the first time.
pub async fn first(w: &World, key: &str) -> (Client, Phone, Vec<String>) {
    let mut phone = Phone::scan(&w.admin.with(key).post("/api/v1/self/code", json!({})).await);
    let v = page(w, key, json!({"code": phone.code()})).await.json();
    let codes = v["recovery_codes"].as_array().unwrap_or_else(|| panic!("{v}")).iter();
    let codes = codes.map(|c| c.as_str().unwrap().to_string()).collect();
    (w.admin.with(v["token"].as_str().unwrap()), phone, codes)
}
pub async fn confirm(c: &Client, p: &mut Phone) {
    c.post("/api/v1/self/code/confirm", json!({"code": p.code()})).await;
}
