//! How the window and the command line talk to the engine: lines of JSON over a local connection.
//!
//! The port and a secret are in a file that only this user can read. Each side proves that it knows the
//! secret, so no other user of the computer can ask for anything, or pretend to be the engine.
//!
//! The engine that works for everybody on a computer has two such files. One is for administrators, and one
//! that everybody can read gives little more than a look at how it goes ([`Engine::handle_anyone`]).

use crate::{Result, config, engine::Engine};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    path::Path,
    sync::Arc,
    time::Duration,
};
use trove_core::{hash::block_hash, secret};

const FILE: &str = "control";
const LONGEST: u64 = 1 << 20;
/// How many connections are served at once. Each has a thread, and every user of a shared computer may connect.
const MOST: usize = 200;

fn proof(secret: &str) -> String {
    block_hash(format!("engine {secret}").as_bytes()).to_string()
}

/// `anyone` is for the file that every user of the computer can read.
pub fn serve(engine: &Arc<Engine>, home: &Path, anyone: bool) -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let secret = secret::new("");
    config::write_whole(&home.join(FILE), format!("{} {secret}", listener.local_addr()?.port()).as_bytes())?;
    let (engine, count) = (engine.clone(), Arc::new(()));
    std::thread::Builder::new().name("control".into()).spawn(move || {
        for s in listener.incoming().flatten() {
            let (engine, secret, one) = (engine.clone(), secret.clone(), count.clone());
            if Arc::strong_count(&count) > MOST + 1 {
                continue;
            }
            let _ = std::thread::Builder::new().name("control".into()).spawn(move || {
                let _one = one;
                talk(&engine, s, &secret, anyone)
            });
        }
    })?;
    Ok(())
}

fn talk(engine: &Engine, mut s: TcpStream, secret: &str, anyone: bool) -> Result<()> {
    s.set_nodelay(true)?;
    writeln!(s, "{}", proof(secret))?;
    let mut lines = BufReader::new(s.try_clone()?);
    let mut line = String::new();
    // Somebody who does not know the secret gets neither time nor an answer.
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    (&mut lines).take(200).read_line(&mut line)?;
    if block_hash(line.trim().as_bytes()) != block_hash(secret.as_bytes()) {
        return Ok(());
    }
    s.set_read_timeout(None)?;
    loop {
        line.clear();
        if (&mut lines).take(LONGEST).read_line(&mut line)? == 0 {
            return Ok(());
        }
        let answer = match serde_json::from_str::<Value>(&line) {
            Ok(v) if anyone => engine.handle_anyone(&v),
            Ok(v) => engine.handle_owner(&v),
            Err(e) => Err(("invalid", format!("That is not JSON: {e}"))),
        };
        let answer = match answer {
            Ok(v) => json!({"ok": v}),
            Err((code, message)) => json!({"error": {"code": code, "message": message}}),
        };
        writeln!(s, "{answer}")?;
        if !anyone && line.contains("\"quit\"") && answer["ok"] == "bye" {
            engine.leave();
        }
    }
}

/// A connection to the engine.
pub struct Remote {
    s: TcpStream,
    lines: BufReader<TcpStream>,
}

impl Remote {
    /// Fails if no engine is running.
    pub fn open(home: &Path) -> Result<Remote> {
        let text = fs::read_to_string(home.join(FILE))?;
        let (port, secret) = text.trim().split_once(' ').ok_or("the control file is damaged")?;
        let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, port.parse()?))?;
        s.set_nodelay(true)?;
        // Long enough for an engine on a computer whose disk is busy.
        s.set_read_timeout(Some(Duration::from_secs(30)))?;
        let mut lines = BufReader::new(s.try_clone()?);
        let mut line = String::new();
        (&mut lines).take(200).read_line(&mut line)?;
        if line.trim() != proof(secret) {
            return Err("something else answers in place of the engine".into());
        }
        writeln!(s, "{secret}")?;
        // Pairing and creating folders wait for the server.
        s.set_read_timeout(Some(Duration::from_secs(180)))?;
        Ok(Remote { s, lines })
    }
    /// Sends one request. The answer has either `ok` or `error`.
    pub fn ask(&mut self, v: &Value) -> Result<Value> {
        writeln!(self.s, "{v}")?;
        let mut line = String::new();
        if self.lines.read_line(&mut line)? == 0 {
            return Err("the engine stopped".into());
        }
        Ok(serde_json::from_str(&line)?)
    }
}
