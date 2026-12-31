//! One folder: the loop that keeps it in step with the server (docs/protocol.md §7.2). Every folder has
//! a thread and a database of its own, so that trouble in one is no trouble for the others.

use crate::{
    Result,
    checkup::{self, Damaged},
    cloud,
    config::{self, Folder},
    demand::Demand,
    disk::Disk,
    engine::Shared,
    lock,
    net::{Fail, Net},
    store::Sql,
    transfer::{Moving, Old, Progress, Wire, part},
    watch::{News, Watcher},
};
use bytes::Bytes;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    fs,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::Ordering,
        mpsc::{self, Receiver, Sender},
    },
    time::{Duration, Instant},
};
use trove_core::{
    hash::Hash,
    id::EntryId,
    proto::{Batch, BatchResponse, ChangePage, Kind, Op},
    time::{self, now_ms},
};
use trove_engine::{
    Issue,
    apply::{Get, Source},
    client::{Api, Client, KEPT, Position, Pushed, Store, Tended, Want, seq, untouched},
    fs::{Fs, STAGING, join, split},
    realfs::{self, RealFs},
    scan::{Marks, Options},
    state::{Base, State},
    touched::{Touched, nearest},
};

pub enum Msg {
    /// The server has news.
    Pull,
    /// The server's disk may have damaged files, and wants good copies.
    Wanted,
    /// Something happened at this path.
    At(String),
    /// Look at this path right away.
    Look(String),
    /// Anything may have changed.
    Compare,
    /// The watcher is gone.
    Blind,
    /// The server has the content of this file now.
    Sent(String),
    /// This content is in staging now.
    Got(Hash),
    /// A large file was read, or could not be.
    Read(String),
    /// Something outside changed: the connection, the role, a pause, or a retry that is due.
    Nudge,
    /// Somebody wants everything tried again now.
    Now,
    /// Somebody chose which directories to leave out: these, and no others.
    Skip(BTreeSet<EntryId>),
    /// Somebody chose how to settle a problem, and waits to hear whether it worked.
    Fix(Fix, Sender<std::result::Result<(), String>>),
    /// Somebody wants every file checked now.
    Check,
    /// What the check-up of that number has to say.
    Checked(u64, checkup::News),
    /// Somebody wants to free space, and needs the folder's disk for that. Nothing comes back if every file
    /// has to be here.
    Lend(Sender<Arc<Disk>>),
}

pub enum Fix {
    /// Gives the item at a path another name, on the server if it cannot be stored here.
    Rename { path: String, name: String },
    /// Ends a conflict, by the ID of its copy. Without one, all of them.
    Settle { copy: Option<EntryId>, keep: Keep },
    /// Ends the doubt about a file that the disk seems to have altered, or about all of them: takes the
    /// server's version, or sends the one that is here.
    Mend { path: Option<String>, theirs: bool },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Keep {
    /// The one that has the file's own name.
    Current,
    Copy,
    /// Both, and the copy gets an ordinary name.
    Both,
}

/// Two versions of one file that were both kept (docs/protocol.md §6.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pair {
    pub copy_id: EntryId,
    pub path: String,
    pub copy_path: String,
    /// When each was changed, in ms, and its size.
    pub current: (i64, u64),
    pub copy: (i64, u64),
    /// Only files can be chosen between.
    pub files: bool,
}

/// A mass change by this computer that waits until somebody says whether it is meant.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Question {
    pub hold_id: String,
    /// `damaged`, `changed` or `deleted`.
    pub kind: String,
    pub files: usize,
    pub paths: Vec<String>,
}

/// What to show of a folder.
#[derive(Clone, Debug, Default)]
pub struct View {
    /// `starting`, `ok`, `syncing`, `paused`, `offline` or `stopped`.
    pub state: &'static str,
    pub reason: String,
    /// Why it stopped: `missing`, `gone`, `no_access` or `error`.
    pub cause: &'static str,
    pub issues: Vec<Issue>,
    pub conflicts: Arc<Vec<Pair>>,
    pub questions: Vec<Question>,
    pub progress: Progress,
    pub moving: Vec<Moving>,
    /// Large files that are being read before they can be compared or sent.
    pub reading: u64,
    /// Which one of them it is at.
    pub reading_now: String,
    /// Everything was in step then, in ms.
    pub synced_at: Option<i64>,
    pub files: u64,
    pub bytes: u64,
    pub check: checkup::View,
    /// Whether files can be online only.
    pub on_demand: bool,
    /// Where the directory is on the server now that this stands for, if it is not the whole folder.
    pub top: Option<String>,
}

/// What the places on this computer have in common that belong to one folder of the server. To the server
/// they are one: it numbers batches, and keeps one status, for each device and folder.
#[derive(Default)]
pub struct Common {
    /// The highest number of a batch that may have been sent.
    batch: u64,
    /// The latest status of each, by [`Folder::key`].
    reports: BTreeMap<String, Value>,
}

impl Common {
    /// Forgets a place that is not synced any more.
    pub fn leave(&mut self, key: &str) {
        self.reports.remove(key);
    }
    /// One status for all of them. The worst state counts.
    fn status(&self) -> Value {
        let rank = |s: &Value| ["ok", "paused", "syncing", "stopped"].iter().position(|n| s["state"] == *n);
        let mut all = self.reports.values();
        let mut one = all.next().cloned().unwrap_or_default();
        for r in all {
            if rank(r) > rank(&one) {
                one["state"] = r["state"].clone();
            }
            if one["reason"].is_null() && !r["reason"].is_null() {
                one["reason"] = r["reason"].clone();
            }
            let at = |v: &Value| seq(v["cursor"].as_str().unwrap_or(""));
            one["synced_at"] = match (one["synced_at"].as_i64(), r["synced_at"].as_i64()) {
                (Some(a), Some(b)) => a.min(b).into(),
                _ => Value::Null,
            };
            if at(r) < at(&one) {
                one["cursor"] = r["cursor"].clone();
            }
            for n in ["count", "bytes"] {
                let sum = one["pending"][n].as_u64().unwrap_or(0) + r["pending"][n].as_u64().unwrap_or(0);
                one["pending"][n] = sum.into();
            }
            if let (Some(l), Some(more)) = (one["issues"].as_array_mut(), r["issues"].as_array()) {
                l.extend(more.iter().take(200usize.saturating_sub(l.len())).cloned());
            }
        }
        one
    }
}

pub struct Handle {
    pub folder: Folder,
    pub view: Arc<Mutex<View>>,
    tell: Sender<Msg>,
    thread: Option<std::thread::JoinHandle<()>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
}

impl Handle {
    pub fn start(shared: Arc<Shared>, net: Arc<Net>, folder: Folder) -> std::io::Result<Handle> {
        let (tell, hear) = mpsc::channel();
        let view = Arc::new(Mutex::new(View { state: "starting", ..View::default() }));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let shared_line = shared.common(&folder.folder_id);
        let mut w = Worker {
            shared,
            net,
            folder: folder.clone(),
            tell: tell.clone(),
            view: view.clone(),
            stop: stop.clone(),
            open: None,
            trouble: ("", String::new()),
            open_at: Instant::now(),
            common: shared_line,
            reported: Value::Null,
            report_at: Instant::now(),
            reported_at: Instant::now(),
        };
        let thread = std::thread::Builder::new().name("folder".into()).spawn(move || w.run(&hear))?;
        Ok(Handle { folder, view, tell, thread: Some(thread), stop })
    }
    pub fn send(&self, m: Msg) {
        let _ = self.tell.send(m);
    }
    pub fn sender(&self) -> Sender<Msg> {
        self.tell.clone()
    }
    /// Asks it to stop, without waiting.
    pub fn halt(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.send(Msg::Nudge);
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.halt();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

const ROOT: &str = ".trove/root";

/// Which folder and device a directory belongs to. The server's own copy names no device.
pub fn owner(dir: &Path) -> Option<(String, Option<String>)> {
    let text = fs::read_to_string(dir.join(ROOT)).ok()?;
    let mut lines = text.lines().map(str::to_string);
    Some((lines.next()?, lines.next()))
}

/// Makes a directory into the home of a folder. Files in it are left as they are.
pub fn claim(dir: &Path, folder: &str, device: &str) -> std::io::Result<()> {
    fs::create_dir_all(dir.join(STAGING))?;
    realfs::hide(&dir.join(".trove"));
    config::write_whole(&dir.join(ROOT), format!("{folder}\n{device}\n").as_bytes())
}

struct Worker {
    shared: Arc<Shared>,
    net: Arc<Net>,
    folder: Folder,
    tell: Sender<Msg>,
    view: Arc<Mutex<View>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    open: Option<Open>,
    /// Why the folder is not open, as in [`View::cause`] and in words.
    trouble: (&'static str, String),
    open_at: Instant,
    common: Arc<Mutex<Common>>,
    reported: Value,
    report_at: Instant,
    reported_at: Instant,
}

/// A folder whose directory is there.
struct Open {
    client: Client<Arc<Disk>, Sql>,
    wire: Arc<Wire>,
    place: (u64, u64),
    look_at: Instant,
    watcher: Option<Watcher>,
    marks: Marks,
    touched: Touched,
    /// Paths whose upload is finished, to be looked at together.
    sent: Vec<String>,
    sent_at: Instant,
    compare_at: Instant,
    /// Whether everything was compared since the start.
    compared: bool,
    pull: bool,
    pull_at: Instant,
    /// When to ask next whether the server wants good copies of damaged files.
    wanted_at: Instant,
    /// Nothing is sent before then, because the server had trouble with the last batch.
    push_at: Instant,
    apply: bool,
    apply_at: Instant,
    /// Entries that wait for a content.
    waiting: HashMap<EntryId, Hash>,
    /// Entries that could not be brought up to date: how often, and when to try again.
    later: HashMap<EntryId, (u32, i64, Issue)>,
    /// The same for changes that could not be sent, by path.
    refused: HashMap<String, (u32, i64, Issue)>,
    /// Entries whose change the server holds back, and what it wants to know.
    held: HashSet<EntryId>,
    questions: Vec<Question>,
    found: BTreeMap<String, Issue>,
    /// Files that another program had locked: how often, and when to look again. Nothing tells when that ends.
    locked: HashMap<String, (u32, Instant)>,
    /// Since when files have been changing all the time.
    restless: HashMap<String, i64>,
    strikes: u32,
    /// How many operations a batch may have. Less than usual while looking for one that fails.
    most: usize,
    synced_at: Option<i64>,
    count: (u64, u64),
    conflicts: Arc<Vec<Pair>>,
    /// Whether there may be other conflicts than those.
    recount: bool,
    tidy_at: Instant,
    /// Only in on-demand folders.
    demand: Option<Demand>,
    /// Items whose mark may have to change, and whether they are new here.
    tend: VecDeque<(EntryId, bool)>,
    /// The same, for those that another program had open: how often, and when to try again.
    tend_later: HashMap<EntryId, (u32, Instant)>,
    room_at: Instant,
    /// When old files were last freed, and after how many days.
    cleared: Option<(u32, Instant)>,
    /// Whether everything the server had to say was heard since the start.
    informed: bool,
    check: checkup::Notes,
    check_run: Option<checkup::Run>,
    /// Somebody asked for one, and it begins as soon as the folder was compared.
    check_wanted: bool,
    /// None begins before then.
    check_at: Instant,
    /// Where the directory is on the server that this stands for, if it is not the whole folder. While it
    /// is not there, nothing happens here, so that the files stay.
    top: Top,
    /// Whether the batch that waits for its answer may have been sent already.
    sent_before: bool,
}

enum Top {
    /// It is the whole folder.
    All,
    At(String),
    /// The server has not told of it yet.
    Unknown,
    Gone,
}

const MOST: usize = 1000;
const MINUTE: Duration = Duration::from_secs(60);

fn backoff(tries: u32) -> i64 {
    (60_000 << tries.min(6)).min(3_600_000)
}

/// The API as the loop sees it, which remembers what went wrong.
struct Line<'a> {
    net: &'a Net,
    folder: &'a str,
    fail: Option<Fail>,
}

impl Api for Line<'_> {
    fn list_changes(&mut self, cursor: &str) -> Option<ChangePage> {
        let path = format!("/api/v1/folders/{}/changes?since={cursor}&limit=1000", self.folder);
        self.ask("GET", &path, Bytes::new())
    }
    fn submit(&mut self, batch: &Batch) -> Option<BatchResponse> {
        let body = serde_json::to_vec(batch).expect("a batch can be written");
        self.ask("POST", &format!("/api/v1/folders/{}/ops", self.folder), body.into())
    }
}
impl Line<'_> {
    fn ask<T: serde::de::DeserializeOwned>(&mut self, method: &str, path: &str, body: Bytes) -> Option<T> {
        let answer =
            self.net.send(method, path, &[("content-type", "application/json")], body).and_then(|b| {
                serde_json::from_slice(&b)
                    .map_err(|e| Fail::Offline(format!("the answer makes no sense: {e}")))
            });
        answer.map_err(|e| self.fail = Some(e)).ok()
    }
}

impl Worker {
    fn log(&self, what: impl std::fmt::Display) {
        self.shared.log(format!("{}: {what}", self.folder.title()));
    }

    fn run(&mut self, hear: &Receiver<Msg>) {
        loop {
            let wait = self.next().saturating_duration_since(Instant::now());
            let first = hear.recv_timeout(wait.max(Duration::from_millis(1))).ok();
            if self.stop.load(Ordering::Relaxed) {
                return self.close();
            }
            for m in first.into_iter().chain(std::iter::from_fn(|| hear.try_recv().ok())) {
                self.hear(m);
            }
            let step = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.step()));
            let failed = match step {
                Ok(Ok(())) => None,
                Ok(Err(e)) => Some(e.to_string()),
                Err(_) => Some("a check inside the program failed".into()),
            };
            if let Some(e) = failed {
                // Start this folder over from what is on disk. The others are not affected.
                self.log(format_args!("starting over: {e}"));
                self.close();
                self.trouble = ("error", e);
                self.open_at = Instant::now() + Duration::from_secs(30);
            }
            self.show();
            self.report();
        }
    }

    fn close(&mut self) {
        if let Some(o) = self.open.take() {
            o.wire.stop();
            o.wire.disk.stop();
            o.client.saved.rollback();
        }
    }

    fn active(&self) -> bool {
        self.shared.online.load(Ordering::Relaxed) && !self.shared.paused()
    }
    fn role(&self) -> Option<String> {
        self.shared.role(&self.folder.folder_id)
    }

    /// When there is something to do next.
    fn next(&self) -> Instant {
        let now = Instant::now();
        let Some(o) = &self.open else { return self.open_at.max(now) };
        let mut t = o.look_at.min(self.report_at.max(now + Duration::from_secs(1)));
        if matches!(o.top, Top::Unknown | Top::Gone) {
            if self.active() && self.role().is_some() {
                t = if o.pull { now } else { t.min(o.pull_at) };
            }
        } else if self.active() && self.role().is_some() {
            t = t.min(o.compare_at).min(o.pull_at);
            if o.pull {
                t = now;
            }
            if o.compared {
                t = t.min(o.wanted_at);
            }
            if !o.marks.is_empty() {
                t = t.min(o.push_at);
            }
            if o.apply {
                t = t.min(o.apply_at);
            }
            if !o.sent.is_empty() {
                t = t.min(o.sent_at);
            }
            t = o.touched.due().map_or(t, |d| t.min(d));
            if o.compared && !o.tend.is_empty() {
                t = now;
            }
            t = o.tend_later.values().map(|l| l.1).fold(t, Instant::min);
            if o.check_due() {
                t = now;
            }
            if o.demand.is_some() {
                t = t.min(o.room_at);
            }
            t = o.locked.values().map(|l| l.1.max(o.push_at)).fold(t, Instant::min);
        }
        t.max(now)
    }

    fn hear(&mut self, m: Msg) {
        if let Msg::Skip(ids) = m {
            // If the folder is not open, this happens when it is.
            self.folder.skip = ids;
            if self.open.is_some()
                && let Err(e) = self.skip()
            {
                self.log(format_args!("starting over: {e}"));
                self.close();
                self.open_at = Instant::now();
            }
            return;
        }
        let Some(o) = &mut self.open else {
            match m {
                Msg::Now => self.open_at = Instant::now(),
                Msg::Fix(_, reply) => drop(reply.send(Err("The folder is not there at the moment".into()))),
                _ => {}
            }
            return;
        };
        let soon = Instant::now() + Duration::from_secs(2);
        match m {
            Msg::Pull => o.pull = true,
            // Damage rarely comes alone, so there may be more in a moment.
            Msg::Wanted => o.wanted_at = o.wanted_at.min(soon),
            Msg::At(p) => {
                // What happens in Trove's own directory is its own business.
                let own = p.split('/').next().is_some_and(|f| f.eq_ignore_ascii_case(".trove"));
                if !own && !p.is_empty() && !o.touched.add(p) {
                    o.compare_at = o.compare_at.min(soon);
                }
            }
            Msg::Look(p) => o.sent.push(p),
            Msg::Sent(p) => o.sent.push(p),
            Msg::Compare => o.compare_at = o.compare_at.min(soon),
            Msg::Blind => {
                o.watcher = None;
                o.compare_at = o.compare_at.min(soon);
            }
            Msg::Got(h) => {
                o.waiting.retain(|_, w| *w != h);
                o.apply = true;
            }
            Msg::Read(p) => {
                if let Some(o) = &self.open
                    && let Some((s, c)) = o.wire.disk.known(&p)
                {
                    // Only saves work after a restart.
                    let _ = o.client.saved.remember_read(&p, &s, &c);
                }
                self.open.as_mut().expect("it was open just now").sent.push(p);
            }
            Msg::Nudge | Msg::Skip(_) => {}
            Msg::Check => {
                // One that runs by itself may be from yesterday.
                if o.is_there() && o.check_run.as_ref().is_none_or(|r| !r.by_hand) {
                    (o.check_run, o.check.now) = (None, None);
                    (o.check_wanted, o.check_at) = (true, Instant::now());
                }
            }
            Msg::Checked(number, news) => {
                if o.check_run.as_ref().is_some_and(|r| r.number == number)
                    && let Err(e) = self.checked(news)
                {
                    self.log(format_args!("what a check-up found could not be noted: {e}"));
                }
            }
            Msg::Lend(reply) => {
                if o.demand.is_some() && o.is_there() {
                    let _ = reply.send(o.wire.disk.clone());
                }
            }
            Msg::Fix(f, reply) => {
                let done = self.fix(f);
                if let Err(e) = &done {
                    self.log(format_args!("a problem could not be settled: {e}"));
                }
                // Whoever asked looks at the list next, and it must not be there any more.
                self.show();
                let _ = reply.send(done);
            }
            Msg::Now => {
                o.later.values_mut().for_each(|l| l.1 = 0);
                o.refused.clear();
                o.wire.retry(true);
                if let Some(d) = &o.demand {
                    d.retry(true);
                }
                (o.pull, o.apply) = (true, true);
                (o.compare_at, o.push_at) = (Instant::now(), Instant::now());
                o.look_at = Instant::now();
            }
        }
    }

    /// Leaves out what the settings say (docs/protocol.md §7.6).
    fn skip(&mut self) -> Result<()> {
        let ids = self.folder.skip.clone();
        if !self.within(|o, _| o.client.skip(ids))?.0 {
            return Ok(());
        }
        let o = self.open.as_mut().expect("it is open");
        // What waited for a download may be left out now.
        o.waiting.clear();
        o.later.clear();
        // What is on this disk and not yet on the server is found before anything goes.
        o.compare_at = Instant::now();
        o.apply = true;
        Ok(())
    }

    /// Opens the folder if its directory is there, and notices when it goes.
    fn look(&mut self) -> Result<bool> {
        let now = Instant::now();
        let dir = self.folder.path.clone();
        if self.open.as_ref().is_some_and(|o| now < o.look_at) {
            return Ok(true);
        }
        // For everybody on a computer it has to be the very directory that was chosen: one that somebody put in
        // its place, or a link, could lead the service to files that are none of its business.
        let place = realfs::identity(&dir)
            .ok()
            .filter(|p| self.folder.everyone.as_ref().is_none_or(|e| e.place == *p))
            .unwrap_or((0, 0));
        let ours = owner(&dir).is_some_and(|(f, d)| f == self.folder.key() && d.is_some());
        if !ours || place == (0, 0) {
            if self.open.is_some() {
                self.log("its directory is gone");
            }
            self.close();
            self.trouble =
                ("missing", format!("{} is not there. If it is on another disk, connect it", dir.display()));
            self.open_at = now + Duration::from_secs(10);
            return Ok(false);
        }
        if let Some(o) = self.open.as_mut().filter(|o| o.place == place) {
            o.look_at = now + Duration::from_secs(30);
            return Ok(true);
        }
        self.close();
        self.open = Some(self.start(&dir, place)?);
        self.trouble = ("", String::new());
        Ok(true)
    }

    fn start(&mut self, dir: &Path, place: (u64, u64)) -> Result<Open> {
        let mut real = RealFs::open(dir)?;
        if real.place()? != place {
            return Err("the folder was replaced just now".into());
        }
        self.open_up(&mut real)?;
        let real = Arc::new(real);
        real.set_readers(2);
        let _ = real.mkdir(STAGING);
        let mut store = Sql::open(&self.shared.state_file(&self.folder.key()))?
            .with_top(self.folder.top.as_ref().map(|t| t.id.clone()));
        let disk = Arc::new(Disk::new(real, self.shared.settings().storage_sense));
        let demand = self.on_demand(dir, &mut store, &disk)?;
        for (p, s, c) in store.reads()? {
            disk.remember(p, s, c);
        }
        let mut client = Client::new(disk.clone(), store);
        client.saved.begin()?;
        client.restart(now_ms())?;
        client.skip(self.folder.skip.iter().cloned())?;
        // Downloads that nobody wants any more.
        for n in disk.names(STAGING)? {
            let hash =
                n.strip_suffix(".part").or(n.strip_suffix(".tmp")).and_then(|h| h.parse::<Hash>().ok());
            if let Some(h) = hash
                && !client.saved.on_server(&h)?
            {
                let _ = disk.remove(&join(STAGING, &n));
            }
        }
        client.saved.commit()?;
        let pool = self.shared.pool.clone();
        let wire = Wire::new(&self.folder.folder_id, disk.clone(), self.net.clone(), pool, self.tell.clone());
        let (d, tell) = (disk, self.tell.clone());
        std::thread::Builder::new().name("reader".into()).spawn(move || {
            d.read_large(|p, _| drop(tell.send(Msg::Read(p.into()))));
        })?;
        let now = Instant::now();
        let count = client.saved.count()?;
        let check = checkup::Notes::read(client.saved.checkup()?);
        // A batch from before the start may have reached the server, or not.
        let sent_before = client.saved.outbox()?.is_some();
        {
            let mut c = lock(&self.common);
            c.batch = c.batch.max(client.saved.position()?.batch);
        }
        let top = self.find_top(&client.saved, false)?;
        Ok(Open {
            client,
            wire,
            place,
            look_at: now + Duration::from_secs(30),
            // Watching starts first, so that nothing falls between it and the comparison.
            watcher: self.watch(dir),
            marks: Marks::default(),
            touched: Touched::default(),
            sent: vec![],
            sent_at: now,
            compare_at: now,
            compared: false,
            pull: true,
            pull_at: now,
            wanted_at: now,
            push_at: now,
            apply: true,
            apply_at: now,
            waiting: HashMap::new(),
            later: HashMap::new(),
            refused: HashMap::new(),
            held: HashSet::new(),
            questions: vec![],
            found: BTreeMap::new(),
            locked: HashMap::new(),
            restless: HashMap::new(),
            strikes: 0,
            most: MOST,
            synced_at: None,
            count,
            conflicts: Arc::default(),
            recount: true,
            tidy_at: now + 10 * MINUTE,
            demand,
            tend: VecDeque::new(),
            tend_later: HashMap::new(),
            room_at: now + Duration::from_secs(20),
            cleared: None,
            informed: false,
            check,
            check_run: None,
            check_wanted: false,
            check_at: now + 5 * MINUTE,
            top,
            sent_before,
        })
    }

    /// Gives a folder for everybody on this computer the permissions that go with the key's role.
    fn open_up(&mut self, real: &mut RealFs) -> Result<()> {
        let role = self.role();
        let Some(e) = &mut self.folder.everyone else { return Ok(()) };
        if let Some(r) = role {
            let change = r != "viewer";
            e.done &= e.change == change;
            e.change = change;
        }
        real.share(e.change)?;
        if !e.done {
            real.open_up_all(&self.stop)?;
            e.done = true;
        }
        let (change, done) = (e.change, e.done);
        self.shared.save(|c| {
            c.folders
                .iter_mut()
                .filter(|f| f.key() == self.folder.key())
                .filter_map(|f| f.everyone.as_mut())
                .for_each(|e| (e.change, e.done) = (change, done));
        })
    }

    /// Makes the folder an on-demand folder, if this system can do that (docs/client.md §7).
    fn on_demand(&self, dir: &Path, store: &mut Sql, disk: &Arc<Disk>) -> Result<Option<Demand>> {
        let (was, id) = (store.was_on_demand()?, &self.folder.key());
        if was && !self.folder.on_demand {
            cloud::detach(dir, id)?;
        }
        if was && !cloud::registered(dir) {
            // Windows deletes files that are online only when a folder stops being an on-demand folder.
            // Nobody may take that for a deletion, so everything is compared from the start.
            self.log("Windows forgot that this is an on-demand folder, so everything is compared again");
            store.begin()?;
            store.reset()?;
            store.set_on_demand(false)?;
            store.commit()?;
        }
        if !self.folder.on_demand {
            return Ok(None);
        }
        match Demand::start(&self.shared, &self.net, disk, (dir, &self.folder), &self.tell) {
            Ok(d) => {
                store.set_on_demand(true)?;
                disk.real.set_on_demand(true);
                Ok(Some(d))
            }
            // Files that are online only would look like somebody else's.
            Err(e) if store.was_on_demand()? => Err(e.into()),
            Err(e) => {
                if e.kind() != std::io::ErrorKind::Unsupported {
                    self.log(format_args!(
                        "every file is kept here, because on-demand files do not work: {e}"
                    ));
                }
                Ok(None)
            }
        }
    }

    fn watch(&self, dir: &Path) -> Option<Watcher> {
        let tell = self.tell.clone();
        let hear = move |n| {
            let _ = tell.send(match n {
                News::At(p) => Msg::At(p),
                News::Lost => Msg::Compare,
                News::Ended => Msg::Blind,
            });
        };
        Watcher::new(dir, hear)
            .map_err(|e| {
                self.log(format_args!("no news from the file system, comparing every 10 minutes: {e}"))
            })
            .ok()
    }

    fn step(&mut self) -> Result<()> {
        if !self.look()? || !self.active() {
            return Ok(());
        }
        let Some(role) = self.role() else { return Ok(()) };
        if self.folder.everyone.as_ref().is_some_and(|e| e.change != (role != "viewer")) {
            self.log("what people may do here has changed");
            self.close();
            self.open_at = Instant::now();
            return Ok(());
        }
        let now = Instant::now();
        let o = self.open.as_mut().expect("it was just looked at");
        o.wire.retry(false);
        if let Some(d) = &o.demand {
            d.retry(false);
            if now >= o.room_at && o.is_there() {
                o.room_at = now + MINUTE;
                d.keep_room();
                let days = self.shared.free_after(&self.folder.key());
                // Looking at every file takes a while in a large folder.
                let pause = if days == Some(0) { 5 * MINUTE } else { 60 * MINUTE };
                if let Some(days) = days
                    && o.compared
                    && o.cleared.is_none_or(|(d, at)| d != days || now >= at + pause)
                {
                    o.cleared = Some((days, now));
                    let (shared, name) = (self.shared.clone(), self.folder.name.clone());
                    let state = self.shared.state_file(&self.folder.key());
                    d.free_old(days, state, move |what| shared.log(format_args!("{name}: {what}")));
                }
            }
        }
        if o.pull || now >= o.pull_at {
            return self.pull();
        }
        if matches!(o.top, Top::Unknown | Top::Gone) {
            return Ok(());
        }
        if now >= o.push_at && o.client.saved.outbox()?.is_some() {
            return self.push();
        }
        self.sort()?;
        let o = self.open.as_mut().expect("it is open");
        let all = now >= o.compare_at;
        if now >= o.push_at && (all || !o.marks.is_empty()) {
            return self.compare(all, &role);
        }
        if o.check_due() {
            return self.check();
        }
        // Until everything was compared once, a download could be of something that is here already.
        let due = o.later.values().any(|l| l.1 <= now_ms());
        if o.compared && now >= o.apply_at && (o.apply || due) {
            return self.apply();
        }
        if o.compared && now >= o.wanted_at {
            return self.heal(&role);
        }
        if o.compared && (!o.tend.is_empty() || o.tend_later.values().any(|l| l.1 <= now)) {
            return self.tend();
        }
        if now >= o.tidy_at {
            o.tidy_at = now + Duration::from_secs(86_400);
            o.client.saved.tidy()?;
            clean_kept(&o.wire.disk);
        }
        self.settle()
    }

    /// Runs one step of the loop as one transaction.
    fn within<T>(&mut self, f: impl FnOnce(&mut Open, &mut Line) -> Result<T>) -> Result<(T, Option<Fail>)> {
        let o = self.open.as_mut().expect("the folder is open");
        let mut line = Line { net: &self.net, folder: &self.folder.folder_id, fail: None };
        o.client.saved.begin()?;
        match f(o, &mut line) {
            Ok(t) => {
                o.client.saved.commit()?;
                Ok((t, line.fail))
            }
            Err(e) => {
                o.client.saved.rollback();
                Err(e)
            }
        }
    }

    /// Where the directory is that this stands for. `all` says whether the server has told everything.
    fn find_top(&self, saved: &Sql, all: bool) -> Result<Top> {
        let Some(t) = &self.folder.top else { return Ok(Top::All) };
        Ok(match saved.server_path(&t.id)? {
            Some(p) => Top::At(p),
            None if all || saved.remote(&t.id)?.is_some_and(|r| r.deleted) => Top::Gone,
            None => Top::Unknown,
        })
    }

    /// Follows the directory on the server that this stands for, and notices when it is deleted there.
    fn follow_top(&mut self) -> Result<()> {
        let o = self.open.as_ref().expect("it is open");
        let new = self.find_top(&o.client.saved, o.informed)?;
        let (was, is) = (matches!(o.top, Top::Gone), matches!(new, Top::Gone));
        if was != is {
            self.log(if is {
                "it was deleted on the server, so nothing is synced"
            } else {
                "it is on the server again"
            });
        }
        if let (Top::At(p), Some(t)) = (&new, &mut self.folder.top)
            && t.path != *p
        {
            t.path.clone_from(p);
            let (key, top) = (self.folder.key(), self.folder.top.clone());
            self.shared.save(|c| {
                c.folders.iter_mut().filter(|f| f.key() == key).for_each(|f| f.top.clone_from(&top));
            })?;
        }
        let o = self.open.as_mut().expect("it is open");
        o.top = new;
        if !o.is_there() {
            // It goes on when the directory is there again. Until then there is nothing to compare with.
            (o.check_run, o.check_wanted) = (None, false);
        }
        Ok(())
    }

    fn pull(&mut self) -> Result<()> {
        let (end, fail) = self.within(|o, line| {
            let before = o.client.saved.position()?.cursor;
            let end = o.client.pull(line, 5)?;
            if o.client.saved.position()?.cursor != before {
                // They may wait for something else now.
                o.waiting.clear();
                o.later.retain(|_, l| l.0 > 0);
                o.still_damaged()?;
                o.apply = true;
            }
            Ok(end)
        })?;
        let every = if self.shared.streaming.load(Ordering::Relaxed) { 5 * MINUTE } else { MINUTE };
        let o = self.open.as_mut().expect("it is open");
        o.pull = !end && fail.is_none();
        o.informed |= end && fail.is_none();
        o.pull_at = Instant::now() + every;
        match fail {
            Some(f) if f.code() == "cursor_invalid" => {
                self.log("the server does not know our position, so everything is compared again");
                let o = self.open.as_mut().expect("it is open");
                o.client.saved.begin()?;
                o.client.saved.reset()?;
                o.client.saved.commit()?;
                (o.pull, o.compared, o.compare_at) = (true, false, Instant::now());
                o.informed = false;
                o.tend.clear();
                o.later.clear();
            }
            Some(f) => {
                o.pull_at = Instant::now() + Duration::from_secs(15);
                self.trouble_with(&f);
            }
            None => self.ask_about_held(),
        }
        self.follow_top()
    }

    /// Finds out what the server wants to know about changes that it holds back. When it has its answer,
    /// they are sent again, and it does with them what the answer was.
    fn ask_about_held(&mut self) {
        let o = self.open.as_mut().expect("it is open");
        if o.held.is_empty() {
            return;
        }
        let device = self.shared.device();
        let Ok(v) = self.net.call("GET", "/api/v1/holds", &Value::Null) else { return };
        let ours = |i: &&Value| {
            i["folder_id"] == self.folder.folder_id.as_str() && i["device_id"].as_str() == device.as_deref()
        };
        let before = o.questions.len();
        o.questions = v["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(ours)
            .map(|i| Question {
                hold_id: i["hold_id"].as_str().unwrap_or("").into(),
                kind: i["kind"].as_str().unwrap_or("").into(),
                files: i["files"].as_u64().unwrap_or(0) as usize,
                paths: i["paths"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|p| Some(p.as_str()?.trim_start_matches('/').to_string()))
                    .collect(),
            })
            .collect();
        if o.questions.is_empty() || o.questions.len() < before {
            o.held.clear();
            o.compare_at = Instant::now();
        }
    }

    /// Sends good copies of files that the server's disk damaged (docs/storage.md §6).
    fn heal(&mut self, role: &str) -> Result<()> {
        let o = self.open.as_mut().expect("it is open");
        o.wanted_at = Instant::now() + 60 * MINUTE;
        if role == "viewer" {
            return Ok(());
        }
        #[derive(serde::Deserialize)]
        struct Wanted {
            contents: HashSet<Hash>,
        }
        let mut line = Line { net: &self.net, folder: &self.folder.folder_id, fail: None };
        let path = format!("/api/v1/folders/{}/wanted", self.folder.folder_id);
        let Some(Wanted { mut contents }) = line.ask("GET", &path, Bytes::new()) else {
            if let Some(f) = line.fail {
                self.trouble_with(&f);
            }
            return Ok(());
        };
        if contents.is_empty() {
            return Ok(());
        }
        let many = contents.len();
        let mut sent = Vec::new();
        for b in o.client.saved.having(&contents)? {
            let (Some(h), Some(path)) = (b.content, o.client.saved.base_path(Some(&b.id))?) else { continue };
            // Reading a file that is online only would ask the server for the very thing it lacks.
            let good = matches!(o.wire.disk.stat(&path), Ok(Some(m)) if !m.cloud.online && m.stat.unchanged(&b.stat));
            if good
                && let Some(c) = o.client.saved.content(&h)?
                && contents.remove(&h)
            {
                // What was sent before is of no use, or the server would not ask.
                if o.wire.offer(&c, &path) {
                    o.wire.forget_upload(&h);
                    o.wire.offer(&c, &path);
                }
                sent.push(path);
            }
        }
        if !sent.is_empty() {
            // The server names only so many at a time.
            o.wanted_at = Instant::now() + 5 * MINUTE;
        }
        self.log(format_args!(
            "files that the server's disk damaged: {many}, of which a good copy is here: {}",
            sent.len()
        ));
        for p in sent.iter().take(20) {
            self.log(format_args!("sending a good copy of {p}"));
        }
        Ok(())
    }

    fn trouble_with(&self, f: &Fail) {
        if matches!(f.code(), "not_found" | "forbidden") {
            self.shared.access_changed();
        } else if !f.is_connection() {
            self.log(f);
        }
    }

    fn push(&mut self) -> Result<()> {
        // One at a time of all that are the same folder to the server.
        let common = self.common.clone();
        let mut common = lock(&common);
        let o = self.open.as_ref().expect("it is open");
        if let Some(mut b) = o.client.saved.outbox()?
            && !o.sent_before
        {
            if b.batch.batch <= common.batch {
                // Another one was faster. The server would take this number for an old one.
                b.batch.batch = common.batch + 1;
                self.within(|o, _| {
                    let at = o.client.saved.position()?;
                    o.client.saved.set_position(&Position { batch: b.batch.batch, ..at })?;
                    o.client.saved.set_outbox(Some(&b))
                })?;
            }
            common.batch = b.batch.batch;
            self.open.as_mut().expect("it is open").sent_before = true;
        }
        let sent = self.open.as_ref().expect("it is open").client.saved.outbox()?;
        let (done, fail) = self.within(|o, line| o.client.push(line))?;
        let o = self.open.as_mut().expect("it is open");
        // Whatever is left of it from here on was sent, and what comes next was not.
        o.sent_before = o.client.saved.outbox()?.is_some();
        let now = Instant::now();
        if let Some(Pushed { refused, missing, held }) = done {
            o.strikes = 0;
            o.most = (o.most * 2).min(MOST);
            for h in &missing {
                o.wire.forget_upload(h);
            }
            let again: HashSet<&str> = refused.iter().map(|i| i.path.as_str()).collect();
            for op in sent.iter().flat_map(|s| &s.batch.ops) {
                let path = sent.as_ref().and_then(|s| Some(s.seen.get(op.entry_id())?.path.as_str()));
                // It got through this time.
                if !again.contains(path.unwrap_or("")) {
                    o.refused.remove(path.unwrap_or(""));
                }
            }
            for i in refused {
                let n = o.refused.get(&i.path).map_or(0, |r| r.0);
                o.refused.insert(i.path.clone(), (n + 1, now_ms() + backoff(n), i));
            }
            o.held.extend(held.iter().cloned());
            let held: HashSet<EntryId> = held.into_iter().collect();
            for op in sent.iter().flat_map(|s| &s.batch.ops).filter(|op| !held.contains(op.entry_id())) {
                let path = sent.as_ref().and_then(|s| Some(s.seen.get(op.entry_id())?.path.as_str()));
                if let (Some(p), false) = (path, o.refused.contains_key(path.unwrap_or(""))) {
                    if let Some(d) = op.data().filter(|d| !missing.contains(&d.content_hash)) {
                        o.wire.forget_upload(&d.content_hash);
                        o.wire.disk.forget(p);
                        o.client.saved.forget_read(p)?;
                    }
                    let what = match op {
                        Op::Create { .. } | Op::Modify { .. } => "sent",
                        Op::Move { .. } => "moved",
                        Op::Delete { .. } => "deleted",
                    };
                    if !matches!(op, Op::Create { data: None, .. }) {
                        self.shared.news.add(&self.folder, what, p);
                    }
                }
            }
            // The answer is in the server's news, and nothing is applied before that.
            (o.pull, o.apply, o.recount) = (true, true, true);
            return Ok(());
        }
        let Some(f) = fail else { return Ok(()) };
        match f.code() {
            // Already dealt with, or sent under a number that was used before. What is new is found again.
            "batch_stale" | "batch_reused" => {
                if sent.is_some_and(|s| s.batch.batch >= common.batch) {
                    // The server knows a higher number than this computer, whose clock may have been set back.
                    common.batch += 3_600_000;
                }
                o.client.discard()?;
                o.sent_before = false;
                (o.pull, o.compare_at) = (true, now);
            }
            "internal" | "invalid_request" | "too_large" => {
                o.strikes += 1;
                o.push_at = now + Duration::from_secs(5);
                if o.strikes >= 3 {
                    o.strikes = 0;
                    let batch = sent.map(|s| (s.batch.ops, s.seen)).unwrap_or_default();
                    if let ([op], seen) = (&batch.0[..], &batch.1) {
                        // This is the one at fault. The rest can go on.
                        let path = seen.get(op.entry_id()).map_or("", |s| &s.path).to_string();
                        let n = o.refused.get(&path).map_or(0, |r| r.0);
                        let i = Issue::new("server_refused", &path, &f);
                        o.refused.insert(path, (n + 1, now_ms() + backoff(n), i));
                        o.most = MOST;
                    } else {
                        o.most = (batch.0.len() / 2).max(1);
                    }
                    o.client.discard()?;
                    o.sent_before = false;
                    o.compare_at = now;
                }
                self.trouble_with(&f);
            }
            _ => {
                o.push_at = now + Duration::from_secs(15);
                self.trouble_with(&f);
            }
        }
        Ok(())
    }

    /// Turns news that has settled into directories to look at.
    fn sort(&mut self) -> Result<()> {
        let o = self.open.as_mut().expect("it is open");
        let now = Instant::now();
        if o.touched.due().is_some_and(|t| t <= now) {
            let m = o.touched.sort(&o.client.fs, &o.client.saved)?;
            o.marks.merge(m);
        }
        for (p, _) in o.locked.iter().filter(|(_, l)| l.1 <= now) {
            let parent = nearest(&o.client.saved, split(p).0)?.0;
            o.marks.dirs.insert(parent);
        }
        if !o.sent.is_empty() && now >= o.sent_at {
            for p in std::mem::take(&mut o.sent) {
                let parent = nearest(&o.client.saved, split(&p).0)?.0;
                o.marks.dirs.insert(parent);
            }
        }
        Ok(())
    }

    /// Looks at the disk and sends what can be sent.
    fn compare(&mut self, whole: bool, role: &str) -> Result<()> {
        let started = Instant::now();
        let viewer = role == "viewer";
        let reads = |o: &Open| o.wire.disk.reads.load(Ordering::Relaxed);
        let ((found, dirs, read), _) = self.within(|o, _| {
            let mut marks = std::mem::take(&mut o.marks);
            if whole {
                marks.merge(Marks::everything());
            }
            // Issues of these directories are found again if they are still there.
            let mut dirs = Vec::new();
            for d in &marks.dirs {
                dirs.extend(o.client.saved.base_path(d.as_deref())?);
            }
            let (now, before) = (now_ms(), reads(o));
            let opt = Options::new(now);
            let found = if viewer {
                o.client.revert(&marks, &opt)?
            } else {
                let (wire, refused, held) = (o.wire.clone(), &o.refused, &o.held);
                let damaged = &o.check.damaged;
                let stuck = |op: &Op, path: &str| {
                    // What a held file is called may change meanwhile, but not what is in it or that it is there.
                    let mass = matches!(op, Op::Modify { .. } | Op::Delete { .. });
                    // Nobody has said yet whether this is a change or damage.
                    let odd = matches!(op, Op::Modify { data, .. }
                        if damaged.iter().any(|d| d.id == *op.entry_id() && d.is == data.content_hash));
                    odd || (mass && held.contains(op.entry_id()))
                        || refused.get(path).is_some_and(|r| r.1 > now)
                };
                let upload = |_: &Arc<Disk>, c: &_, path: &str| wire.offer(c, path);
                o.client.prepare(&marks, &opt, o.most, stuck, upload)?
            };
            Ok((found, dirs, reads(o) - before))
        })?;
        let o = self.open.as_mut().expect("it is open");
        let (now, took) = (Instant::now(), started.elapsed());
        if whole {
            o.found.clear();
        }
        o.found.retain(|p, _| !dirs.iter().any(|d| d == split(p).0));
        for i in &found.issues {
            if i.issue == "name_skipped" {
                // Nobody looks into it any more.
                let inside = format!("{}/", i.path);
                o.found.retain(|p, _| !p.starts_with(&inside));
            }
        }
        o.found.extend(found.issues.into_iter().map(|i| (i.path.clone(), i)));

        let found_locked = o.found.values().filter(|i| i.issue == "file_busy").map(|i| i.path.clone());
        let mut locked = HashMap::new();
        for p in found_locked.take(1000) {
            let next = match o.locked.get(&p) {
                Some(l) if l.1 > now => *l,
                before => {
                    let n = before.map_or(0, |l| l.0 + 1);
                    (n, now + Duration::from_secs(15 << n.min(5)))
                }
            };
            locked.insert(p, next);
        }
        o.locked = locked;

        o.tend.extend(found.tend.into_iter().map(|id| (id, false)));
        if let Some(d) = &o.demand {
            found.incomplete.into_iter().for_each(|p| d.fill(p, 0));
        }
        for p in found.stale {
            if !o.informed {
                // The server may still tell.
                o.compare_at = o.compare_at.min(now + MINUTE);
            } else if let Err(e) = o.wire.disk.remove(&p) {
                o.found.insert(p.clone(), Issue::from_io(&p, &e));
            }
        }

        o.still_damaged()?;
        let t = now_ms();
        if whole {
            // What was asked for the folder as a whole was asked for everything in it.
            if o.demand.is_some() && matches!(o.wire.disk.stat(""), Ok(Some(m)) if m.cloud.free) {
                let _ = o.wire.disk.free("");
            }
            o.restless.retain(|p, _| found.unsettled.contains(p));
        }
        for p in found.unsettled {
            // Large files are read elsewhere, which tells when it is done.
            if o.wire.disk.is_queued(&p) {
                continue;
            }
            let since = *o.restless.entry(p.clone()).or_insert(t);
            if t - since > 600_000 {
                let i = Issue::new("file_busy", &p, "The file has been changing for more than 10 minutes");
                o.found.insert(p.clone(), i);
            }
            o.touched.again(p);
        }
        let sending = o.client.saved.outbox()?.is_some();
        if sending || read > 0 {
            // There is progress, so go on at once.
            o.marks.merge(found.again);
        } else if !found.again.is_empty() && !whole {
            o.compare_at = o.compare_at.min(now + 5 * MINUTE);
        }
        if whole {
            let unfinished = !o.marks.is_empty();
            let every = if o.watcher.is_some() { 60 * MINUTE } else { 10 * MINUTE };
            o.compare_at = now + every.max(took * 20);
            // Files that are being read may turn out to be ones that would otherwise be downloaded.
            o.compared |= !unfinished;
        } else if o.marks.is_empty() {
            o.compared = true;
        }
        o.sent_at = now + (took * 4).max(Duration::from_millis(500));
        o.apply = true;
        if sending { self.push() } else { Ok(()) }
    }

    fn apply(&mut self) -> Result<()> {
        let started = Instant::now();
        let now = now_ms();
        let mut cut = false;
        let (applied, _) = self.within(|o, _| {
            let mut used = Vec::new();
            let mut trouble = None;
            let (wire, waiting, later) = (o.wire.clone(), &o.waiting, &o.later);
            let skip = |id: &str| waiting.contains_key(id) || later.get(id).is_some_and(|l| l.1 > now);
            let mut a = o.client.apply(now, skip, |disk, w| {
                if cut || started.elapsed() > Duration::from_secs(5) {
                    // Show what is done so far, and look at the news.
                    cut = true;
                    return Get::Later;
                }
                if disk.on_demand() && w.old.is_none() && w.to.is_none() {
                    // Its folder comes first. Then it can be online only, instead of a download.
                    return Get::Later;
                }
                match online(disk, w) {
                    Ok(Some(path)) => return Get::Here(Source::Take(path)),
                    Ok(None) => {}
                    Err(e) => trouble = Some(e),
                }
                if wire.has(w.hash) {
                    used.push(*w.hash);
                    return Get::Here(Source::Take(w.part.clone()));
                }
                Get::Missing
            })?;
            for h in used {
                if !matches!(o.wire.disk.stat(&part(&h)), Ok(Some(_))) {
                    o.wire.forget_download(&h);
                }
            }
            // A file that is here but was not compared yet may be the very one.
            let mut ask = Vec::new();
            for (id, h) in std::mem::take(&mut a.wanted) {
                let Some(r) = o.client.saved.remote(&id)? else { continue };
                let dir = o.client.saved.base_path(r.parent.as_deref())?;
                let path = join(dir.as_deref().unwrap_or(""), &r.name);
                let base = o.client.saved.base(&id)?;
                let here = dir.is_some() && base.is_none() && matches!(o.wire.disk.stat(&path), Ok(Some(_)));
                if here {
                    a.look.dirs.insert(r.parent);
                    let i = Issue::new("file_busy", &path, "Waiting until the file that is here was read");
                    o.later.insert(id, (0, now + 30_000, i));
                } else if let Some(c) = o.client.saved.content(&h)? {
                    let old = match base.and_then(|b| b.content) {
                        Some(b) => o.client.saved.content(&b)?.zip(o.client.saved.base_path(Some(&id))?),
                        None => None,
                    };
                    o.waiting.insert(id, h);
                    ask.push((c, path, old.map(|(content, path)| Old { path, content })));
                }
            }
            Ok((a, ask, trouble))
        })?;
        let (mut a, ask, trouble) = applied;
        self.open.as_ref().expect("it is open").client.clear(std::mem::take(&mut a.old));
        if let Some(e) = trouble {
            self.log(format_args!("downloading files, because they cannot be online only: {e}"));
        }
        let o = self.open.as_mut().expect("it is open");
        for (c, path, old) in ask {
            if o.wire.has(&c.hash) {
                o.waiting.retain(|_, h| *h != c.hash);
            } else {
                o.wire.ask(c, &path, old);
            }
        }
        let still: HashSet<Hash> = o.waiting.values().copied().collect();
        for h in o.wire.keep_downloads(&still) {
            // A newer version took its place. Of a file that changes often, the leftovers would fill the disk.
            if !o.client.saved.on_server(&h)? {
                let _ = o.wire.disk.remove(&join(STAGING, &format!("{h}.tmp")));
            }
        }
        let failed: HashSet<&EntryId> = a.failed.iter().map(|f| &f.0).collect();
        o.later.retain(|id, l| l.1 > now || failed.contains(id));
        for (id, i) in a.failed {
            let n = o.later.get(&id).map_or(0, |l| l.0);
            o.later.insert(id, (n + 1, now + backoff(n), i));
        }
        for (what, path) in &a.news {
            self.shared.news.add(&self.folder, what, path);
        }
        o.marks.merge(a.look);
        o.tend.extend(a.settled);
        // One round can make room for the next.
        o.apply = a.done > 0 || cut;
        let took = started.elapsed();
        let calm = o.wire.progress() == Progress::default();
        o.apply_at = Instant::now() + if calm { took / 2 } else { (took * 4).max(Duration::from_secs(1)) };
        if a.done > 0 {
            o.recount = true;
            o.count = o.client.saved.count()?;
        }
        Ok(())
    }

    /// Begins a check-up, or goes on with one that was interrupted.
    fn check(&mut self) -> Result<()> {
        let o = self.open.as_mut().expect("it is open");
        let new = checkup::Report { by_hand: std::mem::take(&mut o.check_wanted), ..Default::default() };
        let job = checkup::Job {
            shared: self.shared.clone(),
            net: self.net.clone(),
            disk: o.wire.disk.clone(),
            folder: self.folder.folder_id.clone(),
            state: self.shared.state_file(&self.folder.key()),
            top: self.folder.top.as_ref().map(|t| t.id.clone()),
            tell: self.tell.clone(),
            total: o.client.saved.count()?.1,
            due: o.check.next,
            report: o.check.now.clone().unwrap_or(new),
        };
        o.check_run = Some(job.start()?);
        Ok(())
    }

    /// Does what follows from the news of a check-up.
    fn checked(&mut self, news: checkup::News) -> Result<()> {
        use checkup::News::*;
        let mut say = None;
        self.within(|o, _| {
            let position = o.client.saved.position()?;
            let mut fixed = 0;
            match news {
                At(r) => {
                    let fixed = o.check.now.take().map_or(0, |n| n.fixed);
                    o.check.now = Some(checkup::Report { fixed, ..r });
                }
                Stopped(r) => {
                    let fixed = o.check.now.take().map_or(0, |n| n.fixed);
                    o.check.now = Some(checkup::Report { fixed, ..r });
                    o.check_run = None;
                    o.check_at = Instant::now() + 10 * MINUTE;
                }
                Outdated(mut all) => {
                    // The news of the server may have brought some of it meanwhile.
                    let mut odd = Vec::new();
                    for c in all.drain(..) {
                        let same = o.client.saved.rev(&c.entry_id)?.is_some_and(|rev| rev > c.rev);
                        if !same {
                            odd.push(c);
                        }
                    }
                    fixed = odd.len();
                    // It is as if the server had told it just now.
                    let page = ChangePage { changes: odd, cursor: position.cursor, has_more: false };
                    o.client.pull(&mut Told(Some(page)), 1)?;
                }
                Astray(ids) => {
                    // While a batch is out, or its result was not heard yet, all kinds of things look wrong.
                    if o.client.saved.outbox()?.is_none() && seq(&position.cursor) >= position.need {
                        for id in ids {
                            if checkup::is_astray(&o.client.saved, &id)? {
                                o.client.saved.add_pending(&id)?;
                                fixed += 1;
                            }
                        }
                    }
                }
                Damaged(d) => {
                    say = Some(format!("the disk may have damaged {}", d.path));
                    o.check.damaged.retain(|x| x.id != d.id);
                    o.hold_on_to(&d)?;
                    o.check.damaged.push(d);
                    o.still_damaged()?;
                }
                Done(r) => {
                    let fixed = o.check.now.take().map_or(0, |n| n.fixed);
                    o.still_damaged()?;
                    say = Some(format!(
                        "checked: {} files are right, {} are online only, {} were changing, {} seem damaged, {fixed} things put right",
                        r.files, r.online, r.waiting, o.check.damaged.len()
                    ));
                    o.check.end(checkup::Report { fixed, ..r });
                    o.check_run = None;
                }
            }
            if fixed > 0 {
                o.check.now.get_or_insert_default().fixed += fixed as u64;
                say = Some(format!("a check-up put {fixed} things right that this computer had wrong"));
                o.apply = true;
            }
            o.client.saved.set_checkup(&serde_json::to_string(&o.check)?)
        })?;
        if let Some(s) = say {
            self.log(s);
        }
        Ok(())
    }

    /// Tells the system about items that are as the server has them, for a moment at a time.
    fn tend(&mut self) -> Result<()> {
        let started = Instant::now();
        self.within(|o, _| {
            let due: Vec<EntryId> =
                o.tend_later.iter().filter(|l| l.1.1 <= started).map(|l| l.0.clone()).collect();
            o.tend.extend(due.into_iter().map(|id| (id, false)));
            while started.elapsed() < Duration::from_secs(1)
                && let Some((id, new)) = o.tend.pop_front()
            {
                // The mark would say that the server has this.
                if o.check.damaged.iter().any(|d| d.id == id) {
                    o.tend_later.remove(&id);
                    continue;
                }
                match o.client.tend(&id, new)? {
                    Tended::Busy => {
                        let n = o.tend_later.get(&id).map_or(0, |l| l.0);
                        let wait = Duration::from_secs(30 << n.min(7));
                        o.tend_later.insert(id, (n + 1, started + wait));
                        continue;
                    }
                    Tended::Fill(path, size) => {
                        if let Some(d) = &o.demand {
                            d.fill(path, size);
                        }
                    }
                    Tended::Done => {}
                }
                o.tend_later.remove(&id);
            }
            Ok(())
        })?;
        Ok(())
    }

    /// Notes when there is nothing left to do.
    fn settle(&mut self) -> Result<()> {
        let viewer = self.role().is_some_and(|r| r == "viewer");
        let o = self.open.as_mut().expect("it is open");
        if std::mem::take(&mut o.recount) {
            // Somebody who may only read cannot settle them.
            o.conflicts = Arc::new(if viewer { vec![] } else { o.pairs()? });
        }
        if o.quiet()? {
            if o.synced_at.is_none() {
                o.count = o.client.saved.count()?;
                o.wire.disk.forget_all();
            }
            o.synced_at = Some(now_ms());
        }
        Ok(())
    }

    fn show(&mut self) {
        let mut v = View::default();
        let role = self.role();
        if let Some(o) = &self.open {
            v.issues = o.issues();
            v.conflicts = o.conflicts.clone();
            v.questions = o.questions.clone();
            v.moving = o.wire.moving(5);
            if let Some(path) = o.wire.disk.reading() {
                v.reading_now = path;
            }
            v.progress = o.wire.progress();
            v.reading = o.wire.disk.queued() as u64;
            if let Some(d) = &o.demand {
                let (n, bytes) = d.filling();
                v.progress.down += n;
                v.progress.down_bytes += bytes;
            }
            (v.files, v.bytes) = o.count;
            if let Top::At(p) = &o.top {
                v.top = Some(p.clone());
            }
            v.synced_at = o.synced_at;
            v.check = o.check_view();
            v.on_demand = o.demand.is_some();
        }
        (v.state, v.reason) = if self.shared.paused() {
            ("paused", String::new())
        } else if self.open.is_none() && !self.trouble.0.is_empty() {
            v.cause = self.trouble.0;
            ("stopped", self.trouble.1.clone())
        } else if !self.shared.online.load(Ordering::Relaxed) {
            ("offline", String::new())
        } else if self.open.as_ref().is_some_and(|o| matches!(o.top, Top::Gone)) && role.is_some() {
            v.cause = "gone";
            ("stopped", "The folder was deleted on the server. What is here stays here".into())
        } else if role.is_none() {
            v.cause = "no_access";
            ("stopped", "Your key has no access to this folder any more. The files stay here".into())
        } else {
            match self.open.as_ref().map(|o| o.quiet()) {
                Some(Ok(true)) => ("ok", String::new()),
                None => ("starting", String::new()),
                _ => ("syncing", String::new()),
            }
        };
        *lock(&self.view) = v;
    }

    fn fix(&mut self, f: Fix) -> std::result::Result<(), String> {
        let o = self.open.as_mut().expect("the folder is open");
        match f {
            Fix::Settle { copy, keep } => {
                let all = o.pairs().map_err(|e| e.to_string())?;
                let some: Vec<Pair> =
                    all.into_iter().filter(|p| copy.as_ref().is_none_or(|c| *c == p.copy_id)).collect();
                if some.is_empty() {
                    return Err("This was settled already".into());
                }
                for p in &some {
                    o.settle_pair(p, keep)?;
                }
                o.conflicts = Arc::new(o.pairs().map_err(|e| e.to_string())?);
            }
            Fix::Mend { path, theirs } => self.mend(path.as_deref(), theirs)?,
            Fix::Rename { path, name } => {
                let name = name.trim().to_string();
                if !trove_core::name::valid(&name) || !trove_core::name::windows_ok(&name) {
                    return Err("This name cannot be used on every kind of computer. Leave out < > : \" / \\ | ? * and a dot at the end".into());
                }
                let away = o.later.iter().find(|(_, l)| l.2.issue == "name_unsupported" && l.2.path == path);
                if let Some((id, _)) = away {
                    let id = id.clone();
                    let at = format!("/api/v1/folders/{}/entries/{id}", self.folder.folder_id);
                    self.net.call("PATCH", &at, &json!({ "name": name })).map_err(|f| f.to_string())?;
                    o.later.remove(&id);
                    o.pull = true;
                } else {
                    let to = join(split(&path).0, &name);
                    o.client.fs.rename(&path, &to).map_err(|e| words(&e, &name))?;
                    o.found.remove(&path);
                    o.touched.add(to);
                    o.touched.add(path);
                }
            }
        }
        Ok(())
    }

    fn mend(&mut self, path: Option<&str>, theirs: bool) -> std::result::Result<(), String> {
        if !theirs && self.role().is_some_and(|r| r == "viewer") {
            return Err("You may only look at this folder, so the file cannot be sent".into());
        }
        let mend = |o: &mut Open| -> Result<Vec<Damaged>> {
            o.still_damaged()?;
            let (some, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut o.check.damaged)
                .into_iter()
                .partition(|d| path.is_none_or(|p| p == d.path));
            o.check.damaged = rest;
            for d in some.iter().filter(|_| theirs) {
                // From now on it counts as what it is: another version than the server's, which is older. So the
                // server's takes its place as every update does, and this one is kept for 30 days.
                o.count_as_it_is(d)?;
                o.later.remove(&d.id);
            }
            o.client.saved.set_checkup(&serde_json::to_string(&o.check)?)?;
            Ok(some)
        };
        let some = self.within(|o, _| mend(o)).map_err(|e| e.to_string())?.0;
        let o = self.open.as_mut().expect("the folder is open");
        if some.is_empty() {
            return Err("This was settled already".into());
        }
        o.apply = true;
        let mut failed = None;
        for d in some.into_iter().filter(|_| !theirs) {
            // With a new time it is a change like any other. The mark goes first, because it says that the
            // server has this.
            let (fs, dir) = (&o.wire.disk, split(&d.path).0);
            fs.unmark(&d.path);
            match fs.prepare(&d.path, now_ms(), dir, Some(&d.path)) {
                Ok(()) => drop(o.touched.add(d.path)),
                Err(e) => {
                    failed = Some(words(&e, split(&d.path).1));
                    o.check.damaged.push(d);
                }
            }
        }
        let Some(why) = failed else { return o.still_damaged().map_err(|e| e.to_string()) };
        // What could not be sent has to be known after a restart too.
        let save = |o: &mut Open| -> Result<()> {
            o.still_damaged()?;
            o.client.saved.set_checkup(&serde_json::to_string(&o.check)?)
        };
        self.within(|o, _| save(o)).map_err(|e| e.to_string())?;
        Err(why)
    }

    /// Tells the server how it goes, so that it can be seen there too.
    fn report(&mut self) {
        let now = Instant::now();
        if now < self.report_at || !self.shared.online.load(Ordering::Relaxed) || self.role().is_none() {
            return;
        }
        let v = lock(&self.view).clone();
        let state = match v.state {
            "ok" | "paused" | "stopped" => v.state,
            _ => "syncing",
        };
        let cursor =
            self.open.as_ref().and_then(|o| o.client.saved.position().ok()).unwrap_or_default().cursor;
        // The server shows paths from the top of its folder.
        let top = self.folder.top.as_ref().map_or_else(String::new, |t| format!("/{}", t.path));
        let issues: Vec<Value> = v
            .issues
            .iter()
            .map(|i| json!({"issue": i.issue, "path": format!("{top}/{}", i.path), "detail": i.detail}))
            .chain(v.conflicts.iter().map(|p| {
                let name = split(&p.path).1;
                json!({"issue": "conflict", "path": format!("{top}/{}", p.copy_path), "detail": format!("There are two versions of {name}")})
            }))
            .take(200)
            .collect();
        let mut status = json!({
            "cursor": cursor, "state": state, "issues": issues,
            "pending": {"count": v.progress.up + v.progress.down, "bytes": v.progress.up_bytes + v.progress.down_bytes},
        });
        if !v.reason.is_empty() {
            status["reason"] = v.reason.into();
        }
        self.report_at = now + Duration::from_secs(10);
        if let Some(t) = v.synced_at {
            status["synced_at"] = t.into();
        }
        let mut status = {
            let mut c = lock(&self.common);
            c.reports.insert(self.folder.key(), status);
            c.status()
        };
        let synced = status.as_object_mut().and_then(|s| s.remove("synced_at")).and_then(|t| t.as_i64());
        if status == self.reported && now < self.reported_at + 60 * MINUTE {
            return;
        }
        let mut body = status.clone();
        if let Some(t) = synced {
            body["synced_at"] = time::format(t).into();
        }
        let path = format!("/api/v1/folders/{}/status", self.folder.folder_id);
        match self.net.call("PUT", &path, &body) {
            Ok(_) => (self.reported, self.reported_at) = (status, now),
            Err(_) => self.report_at = now + MINUTE,
        }
    }
}

/// What went wrong with a file that somebody wanted to rename.
fn words(e: &std::io::Error, name: &str) -> String {
    use std::io::ErrorKind::*;
    match e.kind() {
        AlreadyExists => format!("There is a {name} already. Choose another name"),
        NotFound => "The file is not there any more".into(),
        _ => format!(
            "This computer did not allow it. If the file is open in a program, close it and try again ({e})"
        ),
    }
}

/// News that did not come from the server just now.
struct Told(Option<ChangePage>);
impl Api for Told {
    fn list_changes(&mut self, _: &str) -> Option<ChangePage> {
        self.0.take()
    }
    fn submit(&mut self, _: &Batch) -> Option<BatchResponse> {
        None
    }
}

impl Open {
    /// Whether the server has what this stands for, as far as is known.
    fn is_there(&self) -> bool {
        matches!(self.top, Top::All | Top::At(_))
    }
    fn check_due(&self) -> bool {
        self.is_there()
            && self.compared
            && self.informed
            && !self.pull
            && self.marks.is_empty()
            && self.check_run.is_none()
            && Instant::now() >= self.check_at
            && self.compare_at > Instant::now()
            && (self.check_wanted || self.check.now.is_some() || now_ms() >= self.check.next)
    }
    fn check_view(&self) -> checkup::View {
        let done = self.check.now.as_ref().map_or(0, |n| n.done);
        let run = self.check_run.as_ref();
        checkup::View {
            running: if self.check_wanted { Some((0, 0)) } else { run.map(|r| (done.min(r.total), r.total)) },
            by_hand: self.check_wanted || run.is_some_and(|r| r.by_hand),
            last: self.check.last.clone(),
        }
    }
    /// Takes the mark off a damaged file. Otherwise Windows could free its space before anybody has chosen, and
    /// what is here would be gone.
    fn hold_on_to(&mut self, d: &Damaged) -> Result<()> {
        let Some(b) = self.client.saved.base(&d.id)? else { return Ok(()) };
        let fs = self.client.fs.clone();
        if !untouched(&fs, &d.path, &b.stat) {
            return Ok(());
        }
        fs.unmark(&d.path);
        // That may count as a change to the file, and is none.
        if let Some(stat) = now_at(&fs, d) {
            self.client.saved.put_base(Base { stat, ..b })?;
        }
        Ok(())
    }
    /// From now on, a damaged file counts as what it is: another version than the server's.
    fn count_as_it_is(&mut self, d: &Damaged) -> Result<()> {
        if let Some(b) = self.client.saved.base(&d.id)? {
            let stat = now_at(&self.client.fs, d).unwrap_or_else(|| b.stat.clone());
            self.client.saved.put_base(Base { content: Some(d.is), stat, ..b })?;
            self.client.saved.add_pending(&d.id)?;
        }
        Ok(())
    }

    /// Forgets damaged files that were changed, freed or replaced since, and sees that the others stay.
    fn still_damaged(&mut self) -> Result<()> {
        // While the directory that this stands for is deleted on the server, all in it seems to be too.
        if let Some(t) = self.client.saved.top()
            && self.client.saved.server_path(t)?.is_none()
        {
            return Ok(());
        }
        let fs = self.client.fs.clone();
        let mut left = Vec::new();
        for d in std::mem::take(&mut self.check.damaged) {
            let saved = &self.client.saved;
            let Some(b) = saved.base(&d.id)?.filter(|b| b.content == Some(d.content)) else { continue };
            if !saved.remote(&d.id)?.is_some_and(|r| !r.deleted && r.content == b.content) {
                // The server's newer version comes anyway, and the one that is here is kept for 30 days.
                if now_at(&fs, &d).is_some() {
                    self.count_as_it_is(&d)?;
                }
                continue;
            }
            let Some(path) = saved.base_path(Some(&d.id))? else { continue };
            let there = match fs.stat(&path) {
                Ok(m) => m,
                Err(_) => {
                    left.push(d);
                    continue;
                }
            };
            if there
                .is_some_and(|m| !m.cloud.online && (m.stat.size, m.stat.mtime_ns) == (d.size, d.mtime_ns))
            {
                left.push(Damaged { path, ..d });
            }
        }
        fs.spare(left.iter().map(|d| d.path.clone()).collect());
        self.check.damaged = left;
        Ok(())
    }

    /// The conflicts that are not settled yet: a copy, and beside it the file it is a copy of.
    fn pairs(&self) -> Result<Vec<Pair>> {
        let saved = &self.client.saved;
        let mut out = Vec::new();
        for c in saved.conflicts()? {
            let Some(name) = trove_core::name::conflict_of(&c.name) else { continue };
            let parent = c.parent.as_deref();
            let is_dir = c.kind == Kind::Dir;
            // The name of a copy may be cut short, and then does not say what the original is called.
            let cut =
                if trove_core::name::maybe_cut(&c.name) { saved.base_children(parent)? } else { vec![] };
            let long = cut.into_iter().find(|b| trove_core::name::is_conflict_of(&c.name, &b.name, is_dir));
            let original = match long {
                Some(b) => Some(b),
                None => saved.base_child(parent, &trove_core::name::key(&name))?,
            };
            let Some(b) = original.filter(|b| b.id != c.id) else { continue };
            let Some(dir) = saved.base_path(c.parent.as_deref())? else { continue };
            let (path, copy_path) = (join(&dir, &b.name), join(&dir, &c.name));
            // One may be gone from the disk before the server has heard of it.
            let here = |p: &str| matches!(self.client.fs.stat(p), Ok(Some(_)));
            if !here(&path) || !here(&copy_path) {
                continue;
            }
            let about = |b: &Base| (b.stat.mtime_ns / 1_000_000, b.stat.size);
            out.push(Pair {
                path,
                copy_path,
                current: about(&b),
                copy: about(&c),
                files: b.kind == Kind::File && c.kind == Kind::File,
                copy_id: c.id,
            });
        }
        Ok(out)
    }

    fn settle_pair(&mut self, p: &Pair, keep: Keep) -> std::result::Result<(), String> {
        let fs = self.client.fs.clone();
        let (dir, name) = split(&p.path);
        let fail = |e: std::io::Error| words(&e, name);
        if keep == Keep::Both {
            let names = fs.names(dir).map_err(fail)?;
            let taken: HashSet<String> = names.iter().map(|n| trove_core::name::key(n)).collect();
            let free = (2..)
                .map(|n| trove_core::name::numbered(name, n, !p.files))
                .find(|n| !taken.contains(&trove_core::name::key(n)))
                .expect("there is always another number");
            let to = join(dir, &free);
            fs.rename(&p.copy_path, &to).map_err(fail)?;
            self.touched.add(p.copy_path.clone());
            self.touched.add(to);
            return Ok(());
        }
        if !p.files {
            return Err("One of them is a folder, so both have to stay".into());
        }
        // The one that goes has to be on the server as it is, because that is where it can be got back from.
        let goes = if keep == Keep::Copy { &p.path } else { &p.copy_path };
        let safe = || -> Result<bool> {
            let saved = &self.client.saved;
            let parent = nearest(saved, dir)?;
            let b = saved.base_child(parent.0.as_deref(), &trove_core::name::key(split(goes).1))?;
            let Some(b) = b else { return Ok(false) };
            let same = saved.remote(&b.id)?.is_some_and(|r| r.matches(&b));
            Ok(same && untouched(&fs, goes, &b.stat))
        };
        if !safe().map_err(|e| e.to_string())? {
            return Err(
                "One of the two is still changing. Try again when Trove has finished syncing it".into()
            );
        }
        if keep == Keep::Current {
            fs.remove(goes).map_err(fail)?;
        } else {
            // Aside first, so that nothing is lost if the second step fails.
            let _ = fs.mkdir(KEPT);
            let aside = format!("{KEPT}/{}-{}-{name}", now_ms(), p.copy_id);
            fs.rename(&p.path, &aside).map_err(fail)?;
            if let Err(e) = fs.rename(&p.copy_path, &p.path) {
                let _ = fs.rename(&aside, &p.path);
                return Err(fail(e));
            }
            let _ = fs.remove(&aside);
        }
        self.touched.add(p.path.clone());
        self.touched.add(p.copy_path.clone());
        Ok(())
    }

    fn quiet(&self) -> Result<bool> {
        Ok(self.compared
            && !self.pull
            && self.marks.is_empty()
            && self.sent.is_empty()
            && self.touched.is_empty()
            && self.tend.is_empty()
            && self.demand.as_ref().is_none_or(|d| d.filling().0 == 0)
            && self.wire.disk.queued() == 0
            && self.wire.progress() == Progress::default()
            && self.client.saved.outbox()?.is_none()
            && self.client.saved.pending()?.iter().all(|id| self.later.get(id).is_some_and(|l| l.0 > 0)))
    }
    fn issues(&self) -> Vec<Issue> {
        let mut all: Vec<Issue> = self.found.values().cloned().collect();
        all.extend(self.later.values().filter(|l| l.0 > 0).map(|l| l.2.clone()));
        all.extend(self.refused.values().map(|r| r.2.clone()));
        all.extend(self.wire.issues());
        all.extend(self.demand.iter().flat_map(Demand::issues));
        let why = "What is in it changed although no program saved it";
        all.extend(self.check.damaged.iter().map(|d| Issue::new("damaged", &d.path, why)));
        all.sort_by(|a, b| a.path.cmp(&b.path));
        all.dedup_by(|a, b| a.path == b.path && a.issue == b.issue);
        all
    }
}

/// How a damaged file is now, if it still is the one that was read.
fn now_at(disk: &Disk, d: &Damaged) -> Option<trove_engine::fs::Stat> {
    let m = disk.stat(&d.path).ok()??;
    (!m.cloud.online && (m.stat.size, m.stat.mtime_ns) == (d.size, d.mtime_ns)).then_some(m.stat)
}

/// In an on-demand folder, puts a file into staging that is online only, if that will do. Files that are
/// here stay here when a new version comes, and so do the ones that the user wants here.
fn online(disk: &Disk, w: &Want) -> std::io::Result<Option<String>> {
    let Some(size) = w.size.filter(|s| *s > 0 && disk.on_demand()) else { return Ok(None) };
    let there = match (w.old, &w.to) {
        (Some(f), _) => disk.stat(&f.path)?.is_some_and(|m| !m.cloud.online || m.cloud.keep),
        // It may be the very one, and was not compared yet.
        (None, Some(to)) => disk.stat(to)?.is_some(),
        (None, None) => return Ok(None),
    };
    if there {
        return Ok(None);
    }
    let path = join(STAGING, &format!("new-{}", w.entry.id));
    if disk.stat(&path)?.is_some() {
        if disk.stands_for(&path)?.is_some_and(|(_, h)| h == *w.hash) {
            return Ok(Some(path));
        }
        disk.remove(&path)?;
    }
    disk.make_online(&path, size, w.entry.mtime, w.hash)?;
    Ok(Some(path))
}

/// Files that were set aside go after 30 days. Their name starts with when that was.
fn clean_kept(disk: &Disk) {
    for n in disk.names(KEPT).unwrap_or_default() {
        let at = n.split('-').next().and_then(|t| t.parse::<i64>().ok()).unwrap_or(0);
        if now_ms() - at > 30 * 86_400_000 {
            let _ = disk.remove(&join(KEPT, &n));
        }
    }
}
