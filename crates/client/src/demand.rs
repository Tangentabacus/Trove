//! What an on-demand folder needs besides the loop (docs/client.md §7): somebody who answers when a file
//! is opened, downloads files that have to be here, and frees space when the disk runs short.

use crate::{
    Result,
    cloud::{self, Read},
    config::Folder,
    disk::Disk,
    engine::Shared,
    folder::Msg,
    lock,
    net::{Broken, Fail, Net},
    store::Sql,
};
use bytes::Bytes;
use std::{
    collections::{HashMap, VecDeque},
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::Sender,
    },
    time::Duration,
};
use trove_core::{
    hash::{Content, Hash},
    time::now_ms,
};
use trove_engine::{Issue, state::State};

/// Serves files that are opened.
struct Counter {
    shared: Arc<Shared>,
    net: Arc<Net>,
    disk: Arc<Disk>,
    folder: String,
    state: PathBuf,
}

impl cloud::Source for Counter {
    fn content(&self, h: &Hash) -> Option<Content> {
        Sql::open_to_read(&self.state).ok()?.content(h).ok()?
    }
    fn read(&self, h: &Hash, start: u64, end: u64, each: &mut dyn FnMut(Bytes) -> Result<()>) -> Read {
        let path = format!("/api/v1/folders/{}/contents/{h}", self.folder);
        let range = format!("bytes={start}-{}", end - 1);
        match self.net.read("GET", &path, &[("range", &range)], Bytes::new(), each) {
            Ok(()) => Read::Done,
            Err(Broken::Local(_)) => Read::Stopped,
            Err(Broken::Net(f)) if matches!(f.code(), "not_found" | "gone") => Read::Gone,
            Err(Broken::Net(Fail::Offline(_))) if self.shared.online.load(Ordering::Relaxed) => Read::Broken,
            Err(Broken::Net(f)) if f.is_connection() => Read::Offline,
            Err(Broken::Net(f)) => {
                self.shared.log(format_args!("a file could not be opened: {f}"));
                Read::Broken
            }
        }
    }
    fn make_room(&self, bytes: u64) {
        self.disk.make_room(bytes + (1 << 30));
    }
    fn log(&self, what: &str) {
        self.shared.log(what);
    }
}

#[derive(Default)]
struct Fills {
    queue: VecDeque<(String, u64)>,
    now: HashMap<String, u64>,
    /// What did not work: how often, when to try again, its size, and why.
    failed: HashMap<String, (u32, i64, u64, Issue)>,
}

/// An on-demand folder at work, until this is dropped.
pub struct Demand {
    root: Option<cloud::Root>,
    fills: Arc<Mutex<Fills>>,
    stop: Arc<AtomicBool>,
    tidying: Arc<AtomicBool>,
    clearing: Arc<AtomicBool>,
    disk: Arc<Disk>,
}

/// Files that are downloaded as a whole at the same time.
const FILLERS: usize = 2;

impl Demand {
    pub fn start(
        shared: &Arc<Shared>,
        net: &Arc<Net>,
        disk: &Arc<Disk>,
        (dir, folder): (&Path, &Folder),
        tell: &Sender<Msg>,
    ) -> io::Result<Demand> {
        let counter = Counter {
            shared: shared.clone(),
            net: net.clone(),
            disk: disk.clone(),
            folder: folder.folder_id.clone(),
            state: shared.state_file(&folder.key()),
        };
        let root = cloud::attach(
            dir,
            &folder.key(),
            folder.short(),
            shared.settings().storage_sense,
            !shared.managed(),
            Arc::new(counter),
        )?;
        let d = Demand {
            root: Some(root),
            fills: Arc::default(),
            stop: Arc::default(),
            tidying: Arc::default(),
            clearing: Arc::default(),
            disk: disk.clone(),
        };
        for _ in 0..FILLERS {
            let (fills, stop, disk) = (d.fills.clone(), d.stop.clone(), disk.clone());
            let (shared, tell) = (shared.clone(), tell.clone());
            std::thread::Builder::new().name("fill".into()).spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let active = shared.online.load(Ordering::Relaxed) && !shared.paused();
                    if !(active && fill_one(&fills, &disk, &tell)) {
                        std::thread::sleep(Duration::from_millis(500));
                    }
                }
            })?;
        }
        Ok(d)
    }

    /// Downloads a file as a whole, because it was asked for or because it has to be read.
    pub fn fill(&self, path: String, size: u64) {
        let mut f = lock(&self.fills);
        let known =
            f.now.contains_key(&path) || f.failed.contains_key(&path) || f.queue.iter().any(|q| q.0 == path);
        if !known {
            f.queue.push_back((path, size));
        }
    }
    /// How many files that are, and how many bytes.
    pub fn filling(&self) -> (u64, u64) {
        let f = lock(&self.fills);
        let sizes = f.queue.iter().map(|q| q.1).chain(f.now.values().copied());
        sizes.fold((0, 0), |(n, all), s| (n + 1, all + s))
    }
    pub fn issues(&self) -> Vec<Issue> {
        lock(&self.fills).failed.values().map(|f| f.3.clone()).collect()
    }
    /// Starts again what is due.
    pub fn retry(&self, everything: bool) {
        let (mut f, now) = (lock(&self.fills), now_ms());
        let due: Vec<String> =
            f.failed.iter().filter(|(_, x)| everything || x.1 <= now).map(|(p, _)| p.clone()).collect();
        for p in due {
            let size = f.failed[&p].2;
            if !f.queue.iter().any(|q| q.0 == p) && !f.now.contains_key(&p) {
                f.queue.push_back((p, size));
            }
        }
    }

    /// Frees space if the disk is short of it. It looks at every file, so it does that on its own thread.
    pub fn keep_room(&self) {
        let Ok((free, total)) = self.disk.real.free_bytes() else { return };
        let low = (total / 10).min(20 << 30);
        if free >= low || self.tidying.swap(true, Ordering::Relaxed) {
            return;
        }
        let (disk, tidying) = (self.disk.clone(), self.tidying.clone());
        let began = std::thread::Builder::new().name("room".into()).spawn(move || {
            disk.make_room(low + low / 2);
            tidying.store(false, Ordering::Relaxed);
        });
        if began.is_err() {
            self.tidying.store(false, Ordering::Relaxed);
        }
    }

    /// Frees files that the server has and nobody used for so many days, on a thread of its own too.
    pub fn free_old(&self, days: u32, state: PathBuf, log: impl Fn(String) + Send + 'static) {
        if self.clearing.swap(true, Ordering::Relaxed) {
            return;
        }
        let (disk, stop, clearing) = (self.disk.clone(), self.stop.clone(), self.clearing.clone());
        let began = std::thread::Builder::new().name("clear".into()).spawn(move || {
            match Sql::open_to_read(&state) {
                Ok(saved) => {
                    let go = || !stop.load(Ordering::Relaxed);
                    let (files, bytes) = disk.free_old(i64::from(days) * 86_400_000, &saved, go);
                    if files > 0 {
                        log(format!("freed {bytes} bytes of {files} files that the server has"));
                    }
                }
                Err(e) => log(format!("no space could be freed: {e}")),
            }
            clearing.store(false, Ordering::Relaxed);
        });
        if began.is_err() {
            self.clearing.store(false, Ordering::Relaxed);
        }
    }
}

impl Drop for Demand {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        lock(&self.fills).queue.clear();
        // Whoever waits for data hears that there will be none.
        self.root = None;
    }
}

fn fill_one(fills: &Mutex<Fills>, disk: &Disk, tell: &Sender<Msg>) -> bool {
    let (path, size) = {
        let mut f = lock(fills);
        let Some((p, s)) = f.queue.pop_front() else { return false };
        f.now.insert(p.clone(), s);
        (p, s)
    };
    let done = disk.real.fill(&path);
    let mut f = lock(fills);
    f.now.remove(&path);
    match done {
        Ok(()) => drop(f.failed.remove(&path)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => drop(f.failed.remove(&path)),
        Err(e) => {
            let n = f.failed.get(&path).map_or(0, |x| x.0);
            let i = Issue::from_io(&path, &e);
            f.failed.insert(path.clone(), (n + 1, now_ms() + (60_000 << n.min(6)).min(3_600_000), size, i));
        }
    }
    drop(f);
    let _ = tell.send(Msg::Look(path));
    true
}
