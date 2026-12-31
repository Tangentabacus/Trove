//! A computer that leaves home, with the real `trove-away` on both sides and a stand-in for Tailscale's
//! service (docs/away.md §7). Needs both programs:
//!
//! cd away && go build -o ../target/trove-away . && go build -o ../target/testnet ./testnet
//! TROVE_AWAY_PROGRAM=$PWD/target/trove-away TROVE_AWAY_TESTNET=$PWD/target/testnet cargo test --test away
#![cfg(unix)]

#[path = "../../server/tests/common/mod.rs"]
mod common;

use common::{Dir, World, until};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use trove_client::engine::Engine;

struct Tailscale(Child, String);
impl Tailscale {
    fn start(program: &str) -> Tailscale {
        let mut c = Command::new(program).stdout(Stdio::piped()).spawn().unwrap();
        let mut at = String::new();
        BufReader::new(c.stdout.take().unwrap()).read_line(&mut at).unwrap();
        Tailscale(c, at.trim().into())
    }
    fn get(&self, path: &str) {
        let host = self.1.strip_prefix("http://").unwrap();
        let mut s = TcpStream::connect(host).unwrap();
        write!(s, "GET {path} HTTP/1.1\r\nhost: {host}\r\nconnection: close\r\n\r\n").unwrap();
        let mut a = String::new();
        s.read_to_string(&mut a).unwrap();
        assert!(a.starts_with("HTTP/1.1 200"), "{path}: {a}");
    }
    /// Somebody signs in with a browser.
    fn confirm(&self, url: &str) {
        assert!(url.starts_with(&self.1), "{url}");
        self.get(&format!("/confirm?url={url}"));
    }
}
impl Drop for Tailscale {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The network at home: an address of the server that can be cut off.
struct Home {
    addr: SocketAddr,
    to: SocketAddr,
    up: Arc<AtomicBool>,
    open: Arc<Mutex<Vec<TcpStream>>>,
}
impl Home {
    fn new(to: SocketAddr) -> Home {
        let mut h =
            Home { addr: "127.0.0.1:0".parse().unwrap(), to, up: Arc::default(), open: Arc::default() };
        h.connect();
        h
    }
    fn connect(&mut self) {
        // The listener from before may need a moment to go.
        let bind =
            |_| TcpListener::bind(self.addr).map_err(|_| std::thread::sleep(Duration::from_millis(50))).ok();
        let l = (0..100).find_map(bind).expect("its address is free again");
        self.addr = l.local_addr().unwrap();
        self.up.store(true, Ordering::Relaxed);
        let (to, up, open) = (self.to, self.up.clone(), self.open.clone());
        std::thread::spawn(move || {
            for a in l.incoming().map(Result::unwrap) {
                if !up.load(Ordering::Relaxed) {
                    return;
                }
                let Ok(b) = TcpStream::connect(to) else { continue };
                for (mut from, mut to) in [
                    (a.try_clone().unwrap(), b.try_clone().unwrap()),
                    (b.try_clone().unwrap(), a.try_clone().unwrap()),
                ] {
                    std::thread::spawn(move || {
                        let _ = std::io::copy(&mut from, &mut to);
                        let _ = to.shutdown(std::net::Shutdown::Both);
                    });
                }
                open.lock().unwrap().extend([a, b]);
            }
        });
    }
    fn leave(&self) {
        self.up.store(false, Ordering::Relaxed);
        // Wakes the listener, so that it goes away.
        let _ = TcpStream::connect(self.addr);
        for s in self.open.lock().unwrap().drain(..) {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }
}

async fn soon<T>(what: &str, seconds: u32, mut f: impl AsyncFnMut() -> Option<T>) -> T {
    for _ in 0..seconds * 10 {
        if let Some(v) = f().await {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("it takes too long until {what}");
}

#[tokio::test(flavor = "multi_thread")]
async fn leaving_and_coming_home() {
    let (Ok(testnet), Ok(_)) = (std::env::var("TROVE_AWAY_TESTNET"), std::env::var("TROVE_AWAY_PROGRAM"))
    else {
        return eprintln!("skipped: TROVE_AWAY_PROGRAM and TROVE_AWAY_TESTNET are not set");
    };
    let tailscale = Tailscale::start(&testnet);
    // Nothing else runs yet that could read it.
    unsafe { std::env::set_var("TROVE_AWAY_CONTROL", &tailscale.1) };
    let mut w = World::new().await;
    assert_eq!(w.admin.get("/api/v1/self").await["away"], Value::Null);
    assert_eq!(w.admin.get("/api/v1/away").await["state"], "off");

    // The owner turns it on and signs in.
    assert_eq!(w.admin.patch("/api/v1/away", json!({"on": true})).await["on"], true);
    let state = async |w: &World, want: &str| {
        let a = w.admin.get("/api/v1/away").await;
        (a["state"] == want).then_some(a)
    };
    // The address to sign in at comes a moment after the state.
    let a = soon("the server has to sign in", 30, async || {
        state(&w, "sign_in").await.filter(|a| a["sign_in_url"].is_string())
    })
    .await;
    // Nobody but an admin can take the server into their network.
    let sam = w.key("Sam", "editor").await;
    assert_eq!(sam.call("GET", "/api/v1/away", Value::Null).await.status, 403);
    tailscale.confirm(a["sign_in_url"].as_str().unwrap());
    // So does its own address, which is written down first.
    let a = soon("the server is connected", 30, async || {
        state(&w, "on").await.filter(|a| a["address"].is_string())
    })
    .await;
    let afar = a["address"].as_str().unwrap().to_string();
    assert!(afar.starts_with("100.64."), "{a}");

    // A computer is connected at home.
    let mut home = Home::new(w.addr);
    let dir = Dir::new();
    let engine = Engine::start(&dir.0.join("home")).unwrap().unwrap();
    let ask = async |v: Value| {
        let e = engine.clone();
        tokio::task::spawn_blocking(move || e.handle(&v)).await.unwrap().unwrap()
    };
    let link =
        sam.post("/api/v1/handoff", json!({"kind": "sync"})).await["link"].as_str().unwrap().to_string();
    let link = format!("trove://{}/{}", home.addr, &link[link.find('#').unwrap()..]);
    ask(json!({"do": "pair", "link": link, "name": "Laptop"})).await;
    ask(json!({"do": "add_folder", "folder_id": w.folder, "path": dir.0.join("Files")})).await;
    let away = || engine.handle(&json!({"do": "status"})).unwrap()["away"].clone();
    let v = away();
    assert_eq!((&v["address"], &v["on"], &v["used"]), (&json!(afar), &json!(false), &json!(false)));

    // It joins as well, and knows that this will work before it leaves.
    let url = ask(json!({"do": "away_sign_in"})).await["url"].as_str().unwrap().to_string();
    tailscale.confirm(&url);
    soon("the laptop reaches the server from afar", 30, async || (away()["works"] == true).then_some(()))
        .await;
    assert_eq!(away()["used"], false);

    let (here, there) = (dir.0.join("Files"), w.files());
    let arrives = async |name: &str, from: &std::path::Path, to: &std::path::Path| {
        let data = vec![7; 6_000_000];
        fs::write(from.join(name), &data).unwrap();
        until(&format!("{name} arrives"), || fs::read(to.join(name)).is_ok_and(|d| d == data)).await;
    };
    arrives("at home", &there, &here).await;
    home.leave();
    arrives("down from afar", &there, &here).await;
    arrives("up from afar", &here, &there).await;
    assert_eq!(away()["used"], true);
    // The log says where it really came from.
    let devices = w.admin.get("/api/v1/devices").await;
    let laptop = devices["items"].as_array().unwrap().iter().find(|d| d["name"] == "Laptop").unwrap().clone();
    assert!(laptop["last_ip"].as_str().unwrap().starts_with("100.64."), "{laptop}");

    // Back home, the short way is used again.
    home.connect();
    soon("the laptop is back home", 45, async || (away()["used"] == false).then_some(())).await;
    arrives("back home", &there, &here).await;

    // Both find their place again after a restart, without anybody signing in.
    w.restart().await;
    assert_eq!(w.admin.get("/api/v1/self").await["away"]["address"], json!(afar));
    soon("the server is connected again", 30, || state(&w, "on")).await;

    // Turning it off reaches the laptop, once it hears from the server.
    home.leave();
    home.to = w.addr;
    home.connect();
    w.admin.patch("/api/v1/away", json!({"on": false})).await;
    assert_eq!(w.admin.get("/api/v1/away").await["state"], "off");
    assert!(!w.dir.0.join("data/away").exists());
    soon("the laptop knows", 45, async || away()["address"].is_null().then_some(())).await;
    ask(json!({"do": "away", "on": false})).await;
    assert_eq!(away(), Value::Null);
    assert!(!dir.0.join("home/away").exists());
    tokio::task::spawn_blocking(move || engine.stop()).await.unwrap();
}
