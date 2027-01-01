//! Who uses the server now and how much, and what that asks of it (docs/live.md). `get_load` and `get_usage`
//! show it.
//!
//! Counting has to cost nothing. While data moves, only a few numbers in memory grow. Every five seconds one
//! thread reads them, and what people have used goes to the database at most once a minute.

use crate::{
    app::{App, lock},
    db::{SERVER_KEY, Tx},
    error::Result,
    event::Actor,
    keys::at,
    library::nap,
    machine::rotational,
    ops::Call,
    problems::Problem,
    strain::{self, Gauge, Strain, judge},
};
use rusqlite::{Connection, params};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
use trove_core::time::now_ms;

/// Seconds between two samples.
const EVERY: u64 = 5;
/// Samples in a minute, over which the server is judged. Shorter peaks are nobody's business.
const MINUTE: usize = 60 / EVERY as usize;
const HOUR: i64 = 3_600_000;
/// How long people's use is remembered.
pub const KEPT_DAYS: i64 = 31;
/// How long the server has to be at its limit before it is a problem that people are told about. A first
/// upload of everything may well take an evening.
const LASTING: i64 = 2 * HOUR;
/// How long it has to be calm before that is over.
const SETTLED: i64 = 10 * 60_000;

/// What happened in five seconds, or on average in a longer time. Rates are per second and bytes.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Sample {
    #[serde(serialize_with = "written")]
    pub at: i64,
    /// File data from people's computers to the server, and back.
    pub upload: f32,
    pub download: f32,
    pub requests: f32,
    /// Milliseconds an ordinary request took.
    pub answer_ms: f32,
    /// In percent of the whole machine, by all programs and by Trove.
    pub cpu: Option<f32>,
    pub own_cpu: Option<f32>,
    /// In percent of what Trove may use.
    #[serde(skip)]
    pub own_limit: Option<f32>,
    pub memory: Option<f32>,
    #[serde(skip)]
    pub swapped: f32,
    /// How much of the time the busiest disk had something to do.
    pub disk: Option<f32>,
    pub disk_name: Option<String>,
    #[serde(skip)]
    pub disk_full: bool,
    /// All disks and all programs.
    pub disk_read: f32,
    pub disk_write: f32,
    #[serde(skip)]
    pub own_disk: f32,
    /// How much of the time the database was being written to.
    pub database: f32,
    /// Received and sent by all programs, and how full the connection is, where that can be seen.
    pub network: Option<[f32; 2]>,
    pub link: Option<f32>,
    /// Connections that found no place, and uploads that wait for memory.
    pub refused: f32,
    pub waiting: f32,
}

fn written<S: serde::Serializer>(t: &i64, s: S) -> std::result::Result<S::Ok, S::Error> {
    at(Some(*t)).serialize(s)
}

fn average<'a>(some: impl Iterator<Item = &'a Sample> + Clone) -> Sample {
    let n = some.clone().count().max(1) as f32;
    let mean = |f: fn(&Sample) -> f32| some.clone().map(f).sum::<f32>() / n;
    let known = |f: fn(&Sample) -> Option<f32>| {
        let v: Vec<f32> = some.clone().filter_map(f).collect();
        (!v.is_empty()).then(|| v.iter().sum::<f32>() / v.len() as f32)
    };
    let last = some.clone().last();
    Sample {
        at: last.map_or(0, |s| s.at),
        upload: mean(|s| s.upload),
        download: mean(|s| s.download),
        requests: mean(|s| s.requests),
        answer_ms: mean(|s| s.answer_ms),
        cpu: known(|s| s.cpu),
        own_cpu: known(|s| s.own_cpu),
        own_limit: known(|s| s.own_limit),
        memory: known(|s| s.memory),
        swapped: mean(|s| s.swapped),
        disk: known(|s| s.disk),
        // The one that was at its limit, or else the busiest.
        disk_name: some
            .clone()
            .max_by(|a, b| {
                let of = |s: &Sample| (s.disk_full, s.disk.unwrap_or(0.0));
                of(a).0.cmp(&of(b).0).then(of(a).1.total_cmp(&of(b).1))
            })
            .and_then(|s| s.disk_name.clone()),
        disk_full: mean(|s| f32::from(u8::from(s.disk_full))) >= 0.75,
        disk_read: mean(|s| s.disk_read),
        disk_write: mean(|s| s.disk_write),
        own_disk: mean(|s| s.own_disk),
        database: mean(|s| s.database),
        network: known(|s| Some(s.network?[0])).zip(known(|s| Some(s.network?[1]))).map(|(a, b)| [a, b]),
        link: known(|s| s.link),
        refused: mean(|s| s.refused),
        waiting: mean(|s| s.waiting),
    }
}

/// File data that one device moves.
#[derive(Default)]
struct Flow {
    key: String,
    upload: AtomicU64,
    download: AtomicU64,
}

#[derive(Default)]
struct Watched {
    flow: Arc<Flow>,
    /// The counts at the last sample, and those of the samples before.
    last: (u64, u64),
    rates: VecDeque<(f32, f32)>,
}

/// One request that moves file data. The device counts as active while it lives.
#[derive(Clone)]
pub struct Moving(Arc<Flow>);
impl Moving {
    pub fn received(&self, bytes: usize) {
        self.0.upload.fetch_add(bytes as u64, Relaxed);
    }
    pub fn sent(&self, bytes: usize) {
        self.0.download.fetch_add(bytes as u64, Relaxed);
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Used {
    upload: u64,
    download: u64,
    changes: u64,
}
impl Used {
    fn add(&mut self, o: Used) {
        self.upload += o.upload;
        self.download += o.download;
        self.changes += o.changes;
    }
}

#[derive(Default)]
struct Past {
    /// The last hour, and the last day by the minute.
    fine: VecDeque<Sample>,
    minutes: VecDeque<Sample>,
    strains: Vec<Strain>,
    /// Since when the server is at its limit, and when it last was.
    since: Option<i64>,
    until: i64,
}

#[derive(Default)]
pub struct Meter {
    flows: Mutex<HashMap<String, Watched>>,
    /// By hour and key, until it is in the database.
    used: Mutex<HashMap<(i64, String), Used>>,
    past: Mutex<Past>,
    requests: AtomicU64,
    answers: AtomicU64,
    answering: AtomicU64,
    writing: AtomicU64,
    refused: AtomicU64,
    waiting: AtomicU64,
}

/// Counts an upload that waits for memory while it lives.
pub struct Waiting<'a>(&'a AtomicU64);
impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Relaxed);
    }
}

impl Meter {
    pub fn moving(&self, who: &Actor) -> Moving {
        let mut flows = lock(&self.flows);
        let w = flows.entry(who.device_id.clone().unwrap_or_default()).or_insert_with(|| Watched {
            flow: Arc::new(Flow { key: who.key_id.clone().unwrap_or_default(), ..Flow::default() }),
            ..Watched::default()
        });
        Moving(w.flow.clone())
    }
    pub fn asked(&self) {
        self.requests.fetch_add(1, Relaxed);
    }
    pub fn answered(&self, took: Duration) {
        self.answers.fetch_add(1, Relaxed);
        self.answering.fetch_add(took.as_micros() as u64, Relaxed);
    }
    /// The database was written to, by `who`, with so many changed files.
    pub fn wrote(&self, who: Option<&str>, took: Duration, changes: usize) {
        self.writing.fetch_add(took.as_micros() as u64, Relaxed);
        if let Some(k) = who.filter(|_| changes > 0) {
            self.count(k, Used { changes: changes as u64, ..Used::default() });
        }
    }
    pub fn refused(&self) {
        self.refused.fetch_add(1, Relaxed);
    }
    pub fn waiting(&self) -> Waiting<'_> {
        self.waiting.fetch_add(1, Relaxed);
        Waiting(&self.waiting)
    }

    fn count(&self, key: &str, u: Used) {
        lock(&self.used).entry((now_ms() / HOUR, key.into())).or_default().add(u);
    }

    /// What has moved since the last time.
    fn sample(&self, secs: f32) -> Sample {
        let mut s = Sample { at: now_ms(), ..Sample::default() };
        let mut used: HashMap<String, Used> = HashMap::new();
        lock(&self.flows).retain(|_, w| {
            let now = (w.flow.upload.load(Relaxed), w.flow.download.load(Relaxed));
            let (up, down) = (now.0 - w.last.0, now.1 - w.last.1);
            w.last = now;
            let rate = (up as f32 / secs, down as f32 / secs);
            (s.upload, s.download) = (s.upload + rate.0, s.download + rate.1);
            w.rates.push_back(rate);
            if w.rates.len() > MINUTE {
                w.rates.pop_front();
            }
            if up + down > 0 {
                used.entry(w.flow.key.clone()).or_default().add(Used {
                    upload: up,
                    download: down,
                    changes: 0,
                });
            }
            // Nothing of a device is kept that has been quiet for a minute.
            Arc::strong_count(&w.flow) > 1 || w.rates.iter().any(|r| r.0 + r.1 > 0.0)
        });
        used.iter().filter(|(k, _)| !k.is_empty()).for_each(|(k, u)| self.count(k, *u));
        let take = |a: &AtomicU64| a.swap(0, Relaxed) as f32;
        s.requests = take(&self.requests) / secs;
        s.answer_ms = take(&self.answering) / 1000.0 / take(&self.answers).max(1.0);
        s.database = (take(&self.writing) / 1e4 / secs).min(100.0);
        s.refused = take(&self.refused) / secs;
        s.waiting = self.waiting.load(Relaxed) as f32;
        s
    }

    fn keep(&self, s: Sample, spinning: bool) {
        let mut p = lock(&self.past);
        let now = s.at;
        p.fine.push_back(s);
        if p.fine.len() > 60 * MINUTE {
            p.fine.pop_front();
        }
        let last = average(p.fine.iter().rev().take(MINUTE).rev());
        // Right after the start there is nothing to judge.
        p.strains = if p.fine.len() < MINUTE { vec![] } else { judge(&last, spinning) };
        if !p.strains.is_empty() {
            p.since.get_or_insert(now);
            p.until = now;
        } else if now - p.until > SETTLED {
            p.since = None;
        }
        if p.minutes.back().is_none_or(|m| now - m.at >= 60_000 - 500) {
            p.minutes.push_back(last);
            if p.minutes.len() > 24 * 60 {
                p.minutes.pop_front();
            }
        }
    }

    /// Takes what is not in the database yet. If it cannot be written, `put_back` has to follow.
    pub fn take_used(&self) -> UsedUp {
        UsedUp(std::mem::take(&mut *lock(&self.used)))
    }
    pub fn put_back(&self, u: UsedUp) {
        let mut all = lock(&self.used);
        u.0.into_iter().for_each(|(k, u)| all.entry(k).or_default().add(u));
    }
}

pub struct UsedUp(HashMap<(i64, String), Used>);
impl UsedUp {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn write(&self, tx: &Tx) -> Result<()> {
        let mut q = tx.c.prepare_cached(
            "INSERT INTO usage VALUES (?1,?2,?3,?4,?5) ON CONFLICT DO UPDATE SET
             upload=upload+excluded.upload, download=download+excluded.download, changes=changes+excluded.changes",
        )?;
        for ((hour, key), u) in &self.0 {
            q.execute(params![hour, key, u.upload as i64, u.download as i64, u.changes as i64])?;
        }
        Ok(())
    }
}

/// Looks at everything every five seconds until the server stops.
pub fn run(app: &Arc<App>) {
    let meter = &app.db.meter;
    let mut gauge = Gauge::default();
    let (mut ours, mut spinning, mut turn, mut last) = (None, false, 0usize, Instant::now());
    gauge.read(&mut Sample::default(), app.machine.cores, None);
    loop {
        nap(app, Duration::from_secs(EVERY));
        if app.stopping.load(Relaxed) {
            return;
        }
        if turn.is_multiple_of(MINUTE) {
            let handles = app.handles();
            let folders = handles.iter().filter(|h| !h.state().missing).map(|h| h.directory.as_path());
            ours = strain::ours(std::iter::once(app.data.as_path()).chain(folders));
            spinning = rotational(&app.data) == Some(true);
        }
        turn += 1;
        let secs = last.elapsed().as_secs_f32().max(0.1);
        last = Instant::now();
        let mut s = meter.sample(secs);
        gauge.read(&mut s, app.machine.cores, ours.as_deref());
        meter.keep(s, spinning);
    }
}

/// What Trove does by itself at the moment, which explains much of the load at night.
fn doing(app: &App, c: &Connection) -> Result<Vec<String>> {
    let mut out = Vec::new();
    if let Some(p) = lock(&app.backup.progress).as_ref() {
        let what = match p.doing {
            "checking" => "Trove is reading back files from the backup, to see that they are good.",
            "restoring" => "Trove is bringing files back from the backup.",
            _ => "Trove is copying files to the backup.",
        };
        out.push(what.into());
    }
    for h in app.handles() {
        if h.state().indexing {
            let name: String =
                c.query_row("SELECT name FROM folder WHERE folder_id=?1", [&h.id], |r| r.get(0))?;
            out.push(format!("Trove is reading all files of {name} for the first time."));
        }
    }
    Ok(out)
}

fn summary(now: &Sample, strains: &[Strain]) -> (&'static str, &'static str) {
    if !strains.is_empty() {
        return ("full", "The server is at its limit, so syncing is slower than usual.");
    }
    let most = [now.cpu, now.disk, now.link, Some(now.database)].into_iter().flatten().fold(0.0, f32::max);
    if most >= 70.0 {
        return ("busy", "The server is busy, but keeps up.");
    }
    if now.upload + now.download > 1e5 {
        return (
            "ok",
            "The server has room to spare. If syncing is slow, the cause is a computer or the network, not the server.",
        );
    }
    ("ok", "The server has little to do.")
}

/// Everything that `get_load` returns. Not logged, because an open page asks every few seconds.
pub fn get_load(call: &Call, c: &Connection) -> Result<Value> {
    let (app, meter) = (&call.app, &call.app.db.meter);
    let (now, minute, strains, since, history) = {
        let p = lock(&meter.past);
        let history: Vec<Sample> = match call.text("history") {
            Some("hour") => p.fine.iter().cloned().collect(),
            // As many points as a screen can show.
            Some("day") => {
                let all: Vec<&Sample> = p.minutes.iter().collect();
                all.chunks(5).map(|c| average(c.iter().copied())).collect()
            }
            _ => vec![],
        };
        let minute = average(p.fine.iter().rev().take(MINUTE).rev());
        (
            p.fine.back().cloned(),
            minute,
            p.strains.clone(),
            p.since.filter(|_| !p.strains.is_empty()),
            history,
        )
    };
    let (level, words) = summary(&minute, &strains);
    let rates: HashMap<String, (f32, f32, bool)> = lock(&meter.flows)
        .iter()
        .map(|(d, w)| {
            // Large blocks arrive in jumps, so the last fifteen seconds count.
            let some: Vec<_> = w.rates.iter().rev().take(3).collect();
            let n = some.len().max(1) as f32;
            let sum = some.iter().fold((0.0, 0.0), |a, r| (a.0 + r.0, a.1 + r.1));
            (d.clone(), (sum.0 / n, sum.1 / n, Arc::strong_count(&w.flow) > 1))
        })
        .collect();
    let mut q = c.prepare_cached(
        "SELECT d.device_id, d.name, d.kind, d.key_id, k.label, d.last_seen_at,
           (SELECT json_group_array(json_object('name', f.name, 'status', s.status)) FROM device_folder s
            JOIN folder f USING (folder_id) WHERE s.device_id=d.device_id AND f.removed_at IS NULL)
         FROM device d JOIN key k USING (key_id)
         WHERE d.revoked_at IS NULL AND d.kind<>'library' AND d.last_seen_at>?1 ORDER BY k.label, d.name",
    )?;
    let rows = q.query_map([call.now - 2 * 60_000], |r| {
        let id: String = r.get(0)?;
        let (upload, download, moving) = rates.get(&id).copied().unwrap_or_default();
        let (mut issues, mut pending, mut stopped) = (0, 0, vec![]);
        for f in serde_json::from_str::<Vec<Value>>(&r.get::<_, String>(6)?).unwrap_or_default() {
            let v: Value = f["status"].as_str().and_then(|s| serde_json::from_str(s).ok()).unwrap_or_default();
            issues += v["issues"].as_array().map_or(0, Vec::len);
            pending += v["pending"]["count"].as_u64().unwrap_or(0);
            if v["state"] == "stopped" {
                stopped.push(f["name"].clone());
            }
        }
        Ok(json!({
            "device_id": id, "name": r.get::<_, String>(1)?, "kind": r.get::<_, String>(2)?,
            "key_id": r.get::<_, String>(3)?, "key_label": r.get::<_, String>(4)?, "last_seen_at": at(r.get(5)?),
            "upload": upload, "download": download, "moving": moving, "pending": pending, "issues": issues,
            "stopped": stopped
        }))
    })?;
    let devices: Vec<Value> = rows.collect::<rusqlite::Result<_>>()?;
    Ok(json!({
        "level": level, "summary": words, "strains": strains, "since": at(since), "doing": doing(app, c)?,
        "now": now, "minute": minute, "history": history, "every_seconds": EVERY, "devices": devices,
        "machine": {"cores": app.machine.cores, "memory_bytes": app.machine.memory,
            "own_memory_bytes": strain::own_memory(), "uptime_seconds": (call.now - app.started) / 1000},
    }))
}

/// Who used how much in the last hours or days.
pub fn get_usage(call: &Call, c: &Connection) -> Result<Value> {
    let hours = call.whole("hours").unwrap_or(24);
    // The hour that has just begun counts too.
    let (now, key) = (call.now / HOUR, call.text("key_id"));
    let first = now - hours + 1;
    // By the hour for up to two days, and otherwise by 24 hours that end now.
    let step = if hours <= 48 { 1 } else { 24 };
    let (mut people, mut times) = (HashMap::<String, Used>::new(), BTreeMap::<i64, Used>::new());
    let mut add = |hour: i64, k: String, u: Used| {
        if hour >= first && key.is_none_or(|w| w == k) {
            times.entry((now - hour) / step).or_default().add(u);
            people.entry(k).or_default().add(u);
        }
    };
    let mut q =
        c.prepare_cached("SELECT hour, key_id, upload, download, changes FROM usage WHERE hour>=?1")?;
    let rows = q.query_map([first], |r| {
        let n = |i| r.get::<_, i64>(i).map(|n| n as u64);
        Ok((r.get(0)?, r.get(1)?, Used { upload: n(2)?, download: n(3)?, changes: n(4)? }))
    })?;
    for r in rows {
        let (hour, k, u) = r?;
        add(hour, k, u);
    }
    lock(&call.app.db.meter.used).iter().for_each(|((h, k), u)| add(*h, k.clone(), *u));
    let mut total = Used::default();
    let mut items = Vec::new();
    for (k, u) in people {
        total.add(u);
        let label: String = c.query_row("SELECT label FROM key WHERE key_id=?1", [&k], |r| r.get(0))?;
        items.push((
            u,
            json!({"key_id": k, "key_label": label, "server": k == SERVER_KEY, "upload_bytes": u.upload,
            "download_bytes": u.download, "changes": u.changes}),
        ));
    }
    items.sort_by_key(|(u, _)| std::cmp::Reverse((u.upload + u.download, u.changes)));
    let timeline: Vec<Value> = (0..(hours as u64).div_ceil(step as u64) as i64)
        .rev()
        .map(|i| {
            let u = times.get(&i).copied().unwrap_or_default();
            json!({"at": at(Some((now - i * step - step + 1) * HOUR)), "upload_bytes": u.upload,
                "download_bytes": u.download, "changes": u.changes})
        })
        .collect();
    // An update may have brought the counting only a while ago.
    let since: Option<i64> = c.query_row("SELECT min(hour) FROM usage", [], |r| r.get(0))?;
    Ok(json!({
        "items": items.into_iter().map(|(_, v)| v).collect::<Vec<_>>(), "timeline": timeline,
        "total": {"upload_bytes": total.upload, "download_bytes": total.download, "changes": total.changes},
        "counted_since": at(Some(since.unwrap_or(now).max(first) * HOUR)),
    }))
}

/// A server that cannot keep up for hours, for the list of problems.
pub fn problems(app: &App, _: &Connection, now: i64) -> Result<Vec<Problem>> {
    let p = lock(&app.db.meter.past);
    let Some(s) = p.strains.first().filter(|_| p.since.is_some_and(|t| now - t >= LASTING)) else {
        return Ok(vec![]);
    };
    Ok(vec![Problem {
        kind: "server_full",
        about: String::new(),
        serious: false,
        wait: 0,
        title: "The server is at its limit",
        text: format!("The server has been at its limit for hours, so syncing is slow. {}", s.text),
        detail: None,
    }])
}

pub fn prune(tx: &Tx) -> Result<()> {
    tx.c.execute("DELETE FROM usage WHERE hour<?1", [tx.now / HOUR - KEPT_DAYS * 24])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn who(device: &str) -> Actor {
        Actor { key_id: Some("key_a".into()), device_id: Some(device.into()), ..Actor::default() }
    }

    #[test]
    fn what_moves_is_counted_once() {
        let m = Meter::default();
        let a = m.moving(&who("dev_1"));
        let b = m.moving(&who("dev_1"));
        a.received(3000);
        b.received(2000);
        b.sent(500);
        let s = m.sample(5.0);
        assert_eq!((s.upload, s.download), (1000.0, 100.0));
        assert_eq!(m.sample(5.0).upload, 0.0);
        m.wrote(Some("key_a"), Duration::from_secs(1), 7);
        m.wrote(None, Duration::from_secs(1), 7);
        assert_eq!(m.sample(5.0).database, 40.0);
        let used: Vec<Used> = m.take_used().0.into_values().collect();
        assert_eq!(used.iter().map(|u| (u.upload, u.download, u.changes)).max(), Some((5000, 500, 7)));
        // It is forgotten when it has been quiet for a while, but not while a request is open.
        drop(a);
        (0..MINUTE + 1).for_each(|_| drop(m.sample(5.0)));
        assert_eq!(lock(&m.flows).len(), 1);
        drop(b);
        m.sample(5.0);
        assert!(lock(&m.flows).is_empty());
    }

    #[test]
    fn only_what_lasts_is_a_strain() {
        let m = Meter::default();
        let mut now = 0;
        let mut go = |n: usize, database: f32| {
            for _ in 0..n {
                now += 5000;
                m.keep(Sample { at: now, database, ..Sample::default() }, false);
            }
            let p = lock(&m.past);
            (p.strains.len(), p.since.is_some())
        };
        assert_eq!(go(20, 5.0), (0, false));
        assert_eq!(go(6, 100.0), (0, false));
        assert_eq!(go(12, 100.0), (1, true));
        // A short pause is not the end of it.
        assert_eq!(go(12, 0.0), (0, true));
        assert_eq!(go(12, 100.0), (1, true));
        assert_eq!(go(150, 0.0), (0, false));
        assert_eq!(go(2000, 0.0), (0, false));
        let p = lock(&m.past);
        assert_eq!(p.fine.len(), 720);
        assert!((180..190).contains(&p.minutes.len()), "{}", p.minutes.len());
    }
}
