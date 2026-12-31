//! Writes down what needs no transaction of its own: calls, sign-ins and summaries of sync traffic.

use crate::{
    app::{App, Later},
    event::{Actor, Event},
    index,
};
use serde_json::json;
use std::{
    collections::HashMap,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};
use trove_core::time::now_ms;

#[derive(Default)]
struct Sum {
    actor: Actor,
    entries: u64,
    files: u64,
    bytes: u64,
    cursor: Option<String>,
    written: Option<Instant>,
}

/// Runs until every sender is gone or the server stops, and then writes what is left.
pub fn run(app: &Arc<App>, rx: &mpsc::Receiver<Later>) {
    let mut counted = Instant::now();
    let mut pulled: HashMap<(String, String), Sum> = HashMap::new();
    loop {
        let mut some = Vec::new();
        let mut flush = Vec::new();
        let mut open = true;
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(l) => some.push(l),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => open = false,
        }
        // Gather for a moment, so that a busy server does one transaction and not hundreds.
        let end = Instant::now() + Duration::from_millis(500);
        while some.len() < 10_000 && !matches!(some.last(), Some(Later::Flush(_))) {
            match rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
                Ok(l) if !some.is_empty() || matches!(l, Later::Flush(_)) => some.push(l),
                Ok(l) => some.push(l),
                Err(_) => break,
            }
        }
        let stopping = app.stopping.load(std::sync::atomic::Ordering::Relaxed);
        let mut events = Vec::new();
        let mut seen = HashMap::new();
        for l in some {
            match l {
                Later::Event(at, who, e) => events.push((at, who, e)),
                Later::Seen(s) => {
                    // The latest is enough, unless an earlier one is worth an event.
                    let id = s.actor.device_id.clone().unwrap_or_default();
                    let notable = s.notable || seen.get(&id).is_some_and(|o: &crate::auth::Seen| o.notable);
                    seen.insert(id, crate::auth::Seen { notable, ..s });
                }
                Later::Pulled { actor, folder, entries, files, bytes, cursor } => {
                    let key = (actor.device_id.clone().unwrap_or_default(), folder);
                    let s = pulled.entry(key).or_default();
                    s.actor = Actor { request_id: None, ..actor };
                    (s.entries, s.files, s.bytes) = (s.entries + entries, s.files + files, s.bytes + bytes);
                    s.cursor = cursor.or(s.cursor.take());
                }
                Later::Flush(done) => flush.push(done),
            }
        }
        let due = |s: &Sum| {
            (s.entries + s.files + s.bytes > 0)
                && (stopping || !open || s.written.is_none_or(|t| t.elapsed() >= Duration::from_secs(60)))
        };
        let ending = stopping || !open;
        let used = (ending || counted.elapsed() >= Duration::from_secs(60)).then(|| app.db.meter.take_used());
        let used = used.filter(|u| !u.is_empty());
        if !events.is_empty() || used.is_some() || !seen.is_empty() || pulled.values().any(due) {
            let done = app.db.write(Actor::none(), |tx| {
                if let Some(u) = &used {
                    u.write(tx)?;
                }
                for s in seen.values() {
                    s.write(tx)?;
                }
                for (at, who, e) in &events {
                    e.insert(tx.c, *at, who)?;
                }
                for ((_, folder), s) in pulled.iter_mut().filter(|(_, s)| due(s)) {
                    let name = index::folder(tx.c, folder)?.map_or(String::new(), |f| f.name);
                    let who = s.actor.device_name.clone().unwrap_or_default();
                    let msg = format!("{who} received {} from {name}", amount(s.entries, s.files));
                    let data =
                        json!({"entries": s.entries, "files": s.files, "bytes": s.bytes, "cursor": s.cursor});
                    Event::new("sync.pulled", msg).folder(folder, &name).data(data).insert(
                        tx.c,
                        now_ms(),
                        &s.actor,
                    )?;
                    (s.entries, s.files, s.bytes, s.written) = (0, 0, 0, Some(Instant::now()));
                }
                Ok(())
            });
            if let Err(e) = done {
                eprintln!("error: cannot write the event log: {}", e.message);
                used.into_iter().for_each(|u| app.db.meter.put_back(u));
            } else if used.is_some() {
                counted = Instant::now();
            }
        }
        pulled.retain(|_, s| {
            s.entries + s.files + s.bytes > 0
                || s.written.is_some_and(|t| t.elapsed() < Duration::from_secs(120))
        });
        for f in flush {
            let _ = f.send(());
        }
        if !open || (stopping && events.is_empty()) {
            return;
        }
    }
}

fn amount(entries: u64, files: u64) -> String {
    let n = |n: u64, what: &str| format!("{n} {what}{}", if n == 1 { "" } else { "s" });
    match (entries, files) {
        (e, 0) => n(e, "change"),
        (0, f) => n(f, "file"),
        (e, f) => format!("{} and {}", n(e, "change"), n(f, "file")),
    }
}
