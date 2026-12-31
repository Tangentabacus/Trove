//! The check-up of a folder (docs/client.md §13): reads every file that is on this computer, and compares it
//! and the list of files with what the server has.
//!
//! It runs beside the folder's loop and changes nothing itself. What it finds goes to the loop, which looks
//! again before it does anything about it.

use crate::{
    disk::Disk,
    engine::Shared,
    folder::Msg,
    net::{Fail, Net},
    store::Sql,
    system,
};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::Sender,
    },
    time::{Duration, Instant},
};
use trove_core::{
    hash::{Content, Hash},
    id::EntryId,
    proto::{Change, ChangePage},
    time::now_ms,
};
use trove_engine::{
    Result,
    client::{Store, seq},
    fs::{Fs, Stat},
    state::State,
};

const DAY: i64 = 86_400_000;
/// How often it happens by itself.
const EVERY: i64 = 7 * DAY;
/// Nobody has used the computer for this long.
const IDLE: Duration = Duration::from_secs(180);

/// What one check-up found.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Report {
    pub by_hand: bool,
    /// In ms. 0 until it is done.
    pub ended: i64,
    /// Files that were read, and are as the server has them.
    pub files: u64,
    pub bytes: u64,
    /// Files that are online only, so that there is nothing to read.
    pub online: u64,
    /// Files that were changing, on their way or in use. Those are looked after anyway.
    pub waiting: u64,
    /// Files that differ although nobody changed them.
    pub damaged: u64,
    /// Things that this computer had wrong about the server, and that were put right.
    pub fixed: u64,
    /// How far it has come: bytes, and the entry it was at.
    pub done: u64,
    pub at: EntryId,
}

/// A file whose content is another one than it should be, while nothing says that it was changed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Damaged {
    pub id: EntryId,
    pub path: String,
    /// What it should be, and what it is.
    pub content: Hash,
    pub is: Hash,
    pub size: u64,
    pub mtime_ns: i64,
}

/// What a folder remembers about its check-ups.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Notes {
    /// When the next one is due, in ms.
    pub next: i64,
    pub last: Option<Report>,
    /// One that did not get to its end yet.
    pub now: Option<Report>,
    pub damaged: Vec<Damaged>,
}

impl Notes {
    /// From what was saved. In a folder that was never checked, the first time is tomorrow.
    pub fn read(text: Option<String>) -> Notes {
        let mut n: Notes = text.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        // The clock may have been wrong.
        if n.next == 0 && n.last.is_none() || n.next > now_ms() + EVERY {
            n.next = now_ms() + DAY;
        }
        n
    }
    pub fn end(&mut self, mut r: Report) {
        r.ended = now_ms();
        r.damaged = self.damaged.len() as u64;
        self.next = r.ended + EVERY;
        (self.last, self.now) = (Some(r), None);
    }
}

/// What the window shows of it.
#[derive(Clone, Debug, Default)]
pub struct View {
    /// How many bytes of how many are done, while one runs or is about to.
    pub running: Option<(u64, u64)>,
    pub by_hand: bool,
    pub last: Option<Report>,
}

pub enum News {
    /// How far it is.
    At(Report),
    /// Entries that the server has otherwise than this computer believes.
    Outdated(Vec<Change>),
    /// Entries that seem to be neither in place nor waiting to be put there.
    Astray(Vec<EntryId>),
    Damaged(Damaged),
    /// It has to go on later from there.
    Stopped(Report),
    Done(Report),
}

/// A check-up at work, until this is dropped.
pub struct Run {
    pub number: u64,
    pub by_hand: bool,
    pub total: u64,
    stop: Arc<AtomicBool>,
}
impl Drop for Run {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

pub struct Job {
    pub shared: Arc<Shared>,
    pub net: Arc<Net>,
    pub disk: Arc<Disk>,
    pub folder: String,
    pub state: PathBuf,
    pub tell: Sender<Msg>,
    /// All bytes of the folder.
    pub total: u64,
    /// When it was due.
    pub due: i64,
    pub report: Report,
}

impl Job {
    pub fn start(self) -> io::Result<Run> {
        static NUMBER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let stop = Arc::new(AtomicBool::new(false));
        let number = NUMBER.fetch_add(1, Ordering::Relaxed);
        let run = Run { number, by_hand: self.report.by_hand, total: self.total, stop: stop.clone() };
        let mut w = Work { job: self, number, stop, rested: Instant::now() };
        std::thread::Builder::new().name("check".into()).spawn(move || {
            if let Err(e) = w.run()
                && !w.stopped()
            {
                w.job.shared.log(format_args!("a check-up did not get to its end: {e}"));
                let r = std::mem::take(&mut w.job.report);
                w.say(News::Stopped(r));
            }
        })?;
        Ok(run)
    }
}

struct Work {
    job: Job,
    number: u64,
    stop: Arc<AtomicBool>,
    rested: Instant,
}

/// How reading a file went.
enum Read {
    Good,
    Differs(Hash),
    /// It is changing or in use.
    Later,
    Online,
}

impl Work {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
    fn say(&self, n: News) {
        let _ = self.job.tell.send(Msg::Checked(self.number, n));
    }

    /// Waits until this is in nobody's way. One that somebody asked for never is. Fails if it has to stop.
    fn rest(&mut self) -> io::Result<()> {
        let worked = self.rested.elapsed().min(Duration::from_secs(1));
        let shared = &self.job.shared;
        let calm = || {
            let late = now_ms() > self.job.due + EVERY;
            let idle = shared.everyone || late || system::idle_for().is_none_or(|t| t >= IDLE);
            idle && !shared.paused() && !shared.pool.busy() && system::on_mains()
        };
        if !self.job.report.by_hand {
            std::thread::sleep(worked);
            while !self.stopped() && !calm() {
                std::thread::sleep(Duration::from_millis(500));
            }
        }
        self.rested = Instant::now();
        if self.stopped() { Err(io::ErrorKind::ConnectionAborted.into()) } else { Ok(()) }
    }

    fn run(&mut self) -> Result<()> {
        let saved = Sql::open_to_read(&self.job.state)?;
        if self.job.report.at.is_empty() {
            self.compare_lists(&saved)?;
        }
        self.read_files(&saved)?;
        let r = std::mem::take(&mut self.job.report);
        self.say(News::Done(r));
        Ok(())
    }

    /// Asks the server for everything it has, and compares that with what this computer believes. Then
    /// compares what it believes with what it did.
    fn compare_lists(&mut self, saved: &Sql) -> Result<()> {
        // What came later than this may not have been heard yet.
        let heard = seq(&saved.position()?.cursor);
        let mut cursor = "0".to_string();
        loop {
            self.rest()?;
            let path = format!("/api/v1/folders/{}/changes?since={cursor}&limit=1000", self.job.folder);
            let page: ChangePage = match self.job.net.send("GET", &path, &[], Bytes::new()) {
                Ok(b) => serde_json::from_slice(&b)?,
                Err(f) if matches!(f.code(), "not_found" | "forbidden") => return Err(f.to_string().into()),
                Err(f) => {
                    self.wait_for_server(&f)?;
                    continue;
                }
            };
            let mut odd = Vec::new();
            for c in page.changes.into_iter().filter(|c| c.rev <= heard) {
                let same = match (saved.rev(&c.entry_id)?, saved.remote(&c.entry_id)?) {
                    // What this computer has may be newer than the page.
                    (Some(rev), Some(r)) => {
                        rev > c.rev || rev == c.rev && r.deleted == c.deleted && r.content == c.content_hash
                    }
                    _ => false,
                };
                if !same {
                    odd.push(c);
                }
            }
            if !odd.is_empty() {
                self.say(News::Outdated(odd));
            }
            cursor = page.cursor;
            if !page.has_more {
                break;
            }
        }
        let (mut at, mut astray) = (String::new(), Vec::new());
        loop {
            self.rest()?;
            let ids = saved.remote_after(&at, 1000)?;
            let Some(last) = ids.last() else { break };
            at.clone_from(last);
            for id in ids {
                if is_astray(saved, &id)? {
                    astray.push(id);
                }
            }
        }
        if !astray.is_empty() {
            self.say(News::Astray(astray));
        }
        Ok(())
    }

    fn wait_for_server(&self, f: &Fail) -> Result<()> {
        if !f.is_connection() {
            self.job.shared.log(format_args!("a check-up waits: {f}"));
        }
        for _ in 0..150 {
            std::thread::sleep(Duration::from_millis(200));
            if self.stopped() {
                return Err("it was stopped".into());
            }
        }
        Ok(())
    }

    fn read_files(&mut self, saved: &Sql) -> Result<()> {
        let mut told = Instant::now();
        loop {
            let files = saved.files_after(&self.job.report.at, 200)?;
            if files.is_empty() {
                return Ok(());
            }
            for b in files {
                self.rest()?;
                self.job.report.at.clone_from(&b.id);
                let Some(want) = b.content else { continue };
                // It may be a while since the list was made.
                let now = saved.base(&b.id)?.filter(|n| n.content == Some(want));
                let same = saved.remote(&b.id)?.is_some_and(|r| r.matches(&b));
                let path = saved.base_path(Some(&b.id))?;
                let size = b.stat.size;
                let r = match (now, path) {
                    (Some(b), Some(path)) if same => {
                        let mut r = self.read(&path, &b.stat, &want);
                        if matches!(r, Ok(Read::Differs(_))) {
                            // The memory or the cable can be at fault as well as the disk.
                            r = self.read(&path, &b.stat, &want);
                        }
                        if let Ok(Read::Differs(is)) = r {
                            let mtime_ns = b.stat.mtime_ns;
                            self.say(News::Damaged(Damaged {
                                id: b.id,
                                path,
                                content: want,
                                is,
                                size,
                                mtime_ns,
                            }));
                        } else if matches!(r, Err(_) | Ok(Read::Later)) {
                            // The loop finds out what became of it, or says why it cannot be read.
                            let _ = self.job.tell.send(Msg::At(path));
                        }
                        r.unwrap_or(Read::Later)
                    }
                    _ => Read::Later,
                };
                if self.stopped() {
                    return Err("it was stopped".into());
                }
                let report = &mut self.job.report;
                match r {
                    Read::Good => (report.files, report.bytes) = (report.files + 1, report.bytes + size),
                    Read::Online => report.online += 1,
                    Read::Later => report.waiting += 1,
                    Read::Differs(_) => {}
                }
                report.done += size;
                if told.elapsed() > Duration::from_secs(1) {
                    told = Instant::now();
                    self.say(News::At(self.job.report.clone()));
                }
            }
        }
    }

    fn read(&mut self, path: &str, stat: &Stat, want: &Hash) -> io::Result<Read> {
        let disk = self.job.disk.clone();
        let as_it_was = || disk.stat(path).map(|m| m.filter(|m| m.stat.unchanged(stat)));
        match as_it_was()? {
            None => return Ok(Read::Later),
            // Reading it would download it.
            Some(m) if m.cloud.online => return Ok(Read::Online),
            Some(_) => {}
        }
        let f = disk.real.open_unnoticed(path)?;
        let c = Content::read(Calm { f, work: self, read: 0 })?;
        // While it was read, somebody may have changed it, or freed its space.
        Ok(match as_it_was()? {
            _ if c.hash == *want => Read::Good,
            Some(m) if !m.cloud.online && c.size == stat.size => Read::Differs(c.hash),
            _ => Read::Later,
        })
    }
}

/// Whether an entry is not as the server has it, although nothing is going to change that.
pub fn is_astray(saved: &Sql, id: &str) -> Result<bool> {
    let Some(r) = saved.remote(id)? else { return Ok(false) };
    let b = saved.base(id)?;
    let right = match &b {
        Some(b) => r.matches(b),
        None => r.deleted,
    };
    Ok(!right && !(b.is_none() && saved.hidden(id)?) && !saved.is_pending(id)?)
}

/// A file that is read without getting in the way.
struct Calm<'a> {
    f: fs::File,
    work: &'a mut Work,
    read: usize,
}
impl io::Read for Calm<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.read >= 16 << 20 {
            self.read = 0;
            self.work.rest()?;
        }
        let n = self.f.read(buf)?;
        self.read += n;
        Ok(n)
    }
}
