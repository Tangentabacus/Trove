//! The threads that keep each folder's directory in step with the index (docs/storage.md §2 to §6).
//!
//! Every folder has one worker, so that a slow or missing disk holds up nothing but its own folder.

use crate::{
    app::{App, Hint, lock},
    db::Tx,
    error::{ApiError, Code, Result},
    event::{Actor, Event},
    index::{self, Folder},
    shelf::{Shelf, part, version_path},
};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::{self, Read, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use trove_core::{
    hash::{BLOCK_SIZE, Hash, block_hash, content_hash},
    id::EntryId,
    time::now_ms,
};
use trove_engine::{
    Issue,
    fs::{Fs, STAGING, Stat, VERSIONS, join},
    realfs::RealFs,
    scan::{Diff, Marks, Options},
    state::State,
    touched::Touched,
};

pub enum Msg {
    /// Entries whose committed state changed.
    Changed(Vec<EntryId>),
    /// Something happened at this path on disk.
    Touched(String),
    /// Events were lost, or there is another reason to compare everything.
    Compare,
    Watching(Option<RecommendedWatcher>),
    /// A file was read from start to end: entry, how it looked, and whether it was intact.
    Checked(EntryId, Stat, bool),
    /// A file in `.trove` that is not needed any more.
    Remove(String),
    /// An upload finished, which may be a good copy of something damaged.
    Arrived,
    Named(Folder),
    Stop,
}

#[derive(Default, Clone)]
pub struct Health {
    pub missing: bool,
    /// Still reading files for the first time.
    pub indexing: bool,
    pub issues: Vec<Issue>,
    pub events: Option<bool>,
    pub compared_at: Option<i64>,
}

pub struct FolderHandle {
    pub id: String,
    pub directory: PathBuf,
    /// `None` while the directory is not there, or not looked at yet.
    fs: RwLock<Option<Arc<RealFs>>>,
    tx: Mutex<mpsc::Sender<Msg>>,
    state: Mutex<Health>,
}

impl FolderHandle {
    pub fn send(&self, m: Msg) {
        let _ = lock(&self.tx).send(m);
    }
    pub fn state(&self) -> Health {
        lock(&self.state).clone()
    }
    pub fn fs(&self) -> Result<Arc<RealFs>> {
        self.fs.read().unwrap_or_else(|e| e.into_inner()).clone().ok_or_else(|| {
            ApiError::of(Code::FolderMissing)
                .hint("If this lasts, check that the disk is mounted on the server.")
        })
    }
    fn set_fs(&self, f: Option<Arc<RealFs>>) {
        *self.fs.write().unwrap_or_else(|e| e.into_inner()) = f;
    }
}

impl App {
    /// The files of a folder, for reading and for receiving uploads.
    pub fn disk(&self, folder: &str) -> Result<Arc<RealFs>> {
        self.handle(folder).ok_or_else(|| ApiError::of(Code::FolderMissing))?.fs()
    }
}

/// Starts and stops workers so that they match the folders there are.
pub fn refresh(app: &Arc<App>) {
    let rows = app.db.read(|c| {
        let mut q = c.prepare("SELECT folder_id, name, directory FROM folder WHERE removed_at IS NULL")?;
        let rows =
            q.query_map([], |r| Ok(Folder { id: r.get(0)?, name: r.get(1)?, directory: r.get(2)? }))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    });
    let Ok(rows) = rows else { return };
    let mut all = app.folders.write().unwrap_or_else(|e| e.into_inner());
    let live: HashSet<&str> = rows.iter().map(|f| f.id.as_str()).collect();
    all.retain(|id, h| {
        let keep = live.contains(id.as_str());
        if !keep {
            h.send(Msg::Stop);
        }
        keep
    });
    for f in rows {
        if let Some(h) = all.get(&f.id) {
            h.send(Msg::Named(f));
            continue;
        }
        let (tx, rx) = mpsc::channel();
        let h = Arc::new(FolderHandle {
            id: f.id.clone(),
            directory: PathBuf::from(&f.directory),
            fs: RwLock::new(None),
            tx: Mutex::new(tx),
            state: Mutex::new(Health { indexing: true, ..Health::default() }),
        });
        all.insert(f.id.clone(), h.clone());
        let its = app.clone();
        let made = std::thread::Builder::new().name("folder".into()).stack_size(1 << 21).spawn(move || {
            let mut w = Worker::new(its, h, f);
            w.run(&rx);
        });
        match made {
            Ok(t) => {
                let mut all = lock(&app.workers);
                all.retain(|t| !t.is_finished());
                all.push(t);
            }
            Err(e) => eprintln!("error: cannot start a folder's worker: {e}"),
        }
    }
}

pub const ROOT: &str = ".trove/root";

/// Makes a directory into the home of a folder. Files in it are left as they are.
pub fn prepare(dir: &Path, id: &str) -> io::Result<()> {
    fs::create_dir_all(dir.join(STAGING))?;
    fs::create_dir_all(dir.join(VERSIONS))?;
    let tmp = dir.join(".trove/root.tmp");
    let mut f = fs::File::create(&tmp)?;
    writeln!(f, "{id}")?;
    f.sync_all()?;
    fs::rename(tmp, dir.join(ROOT))?;
    for d in [dir.join(".trove"), dir.to_path_buf()] {
        // Not every file system can flush a directory.
        let _ = fs::File::open(d).and_then(|d| d.sync_all());
    }
    Ok(())
}

/// The folder that a directory says it belongs to.
pub fn owner(dir: &Path) -> Option<String> {
    Some(fs::read_to_string(dir.join(ROOT)).ok()?.trim().to_string())
}

const QUIET: Duration = Duration::from_secs(2);

struct Worker {
    app: Arc<App>,
    h: Arc<FolderHandle>,
    folder: Folder,
    shelf: Option<Shelf<Arc<RealFs>>>,
    place: (u64, u64),
    marks: Marks,
    touched: Touched,
    watcher: Option<RecommendedWatcher>,
    sees: Option<Arc<AtomicBool>>,
    compare_at: Instant,
    compare_took: Duration,
    look_at: Instant,
    keep_at: Instant,
    thin_at: Instant,
    low_at: Option<i64>,
    apply: bool,
    stop: bool,
}

impl Worker {
    fn new(app: Arc<App>, h: Arc<FolderHandle>, folder: Folder) -> Worker {
        let now = Instant::now();
        Worker {
            app,
            h,
            folder,
            shelf: None,
            place: (0, 0),
            marks: Marks::default(),
            touched: Touched::default(),
            watcher: None,
            sees: None,
            compare_at: now,
            compare_took: Duration::ZERO,
            look_at: now,
            keep_at: now,
            thin_at: now,
            low_at: None,
            apply: false,
            stop: false,
        }
    }

    fn run(&mut self, rx: &mpsc::Receiver<Msg>) {
        while !self.stop {
            let wait = self.next().saturating_duration_since(Instant::now());
            match rx.recv_timeout(wait) {
                Ok(m) => self.hear(m),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
            // Take in everything there is before doing anything about it.
            while let Ok(m) = rx.try_recv() {
                self.hear(m);
            }
            if self.app.stopping.load(Ordering::Relaxed) {
                return;
            }
            let step = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.step()));
            let failed = match step {
                Ok(Ok(())) => continue,
                Ok(Err(e)) => e.message,
                Err(_) => "a check inside the program failed".into(),
            };
            // Start this folder over from what is on disk. The others are not affected.
            let e = ApiError::new(Code::Internal, format!("Folder {}: {failed}", self.folder.name));
            self.app.internal(&Actor::none(), &e);
            self.close();
            self.look_at = Instant::now() + Duration::from_secs(30);
        }
        self.finish();
    }

    /// When there is something to do next.
    fn next(&self) -> Instant {
        let mut t = self.look_at;
        if self.shelf.is_some() {
            t = t.min(self.keep_at).min(self.compare_at);
            if self.apply || !self.marks.is_empty() {
                t = Instant::now();
            }
            if let Some(due) = self.touched.due() {
                t = t.min(due);
            }
            if let Some(due) = self.shelf.as_ref().and_then(Shelf::next_retry) {
                t = t.min(Instant::now() + Duration::from_millis((due - now_ms()).max(1000) as u64));
            }
        }
        t
    }

    fn hear(&mut self, m: Msg) {
        match m {
            Msg::Changed(ids) => {
                if let Some(s) = &mut self.shelf {
                    s.pending.extend(ids);
                    self.apply = true;
                }
            }
            Msg::Touched(path) => {
                if !self.touched.add(path) {
                    self.compare_at = Instant::now() + QUIET;
                }
            }
            Msg::Compare => self.compare_at = self.compare_at.min(Instant::now() + QUIET),
            Msg::Watching(w) => self.watcher = w,
            Msg::Checked(id, stat, intact) => {
                if let Err(e) = self.checked(&id, &stat, intact) {
                    self.app.internal(&Actor::none(), &e);
                }
            }
            Msg::Remove(path) => {
                if let Some(s) = &self.shelf {
                    let _ = s.fs.remove(&path);
                }
            }
            Msg::Arrived => self.apply = true,
            Msg::Named(f) => {
                if let Some(s) = &mut self.shelf {
                    s.folder = f.clone();
                }
                self.folder = f;
            }
            Msg::Stop => self.stop = true,
        }
    }

    fn close(&mut self) {
        self.shelf = None;
        self.watcher = None;
        self.sees = None;
        self.touched.clear();
        self.h.set_fs(None);
    }

    /// Whether the directory is there and is the one that was opened.
    fn look(&mut self) -> Result<bool> {
        self.look_at = Instant::now() + Duration::from_secs(60);
        let dir = &self.h.directory.clone();
        let place = fs::metadata(dir).map(|m| (m.dev(), m.ino())).unwrap_or((0, 0));
        let ours = place != (0, 0) && owner(dir).as_deref() == Some(&self.folder.id);
        if ours && self.shelf.is_some() && place == self.place {
            return Ok(true);
        }
        let was_missing = lock(&self.h.state).missing;
        self.close();
        if !ours {
            if !was_missing {
                lock(&self.h.state).missing = true;
                let msg = format!("{} has stopped, because {} is not there", self.folder.name, dir.display());
                self.say(Event::new("folder.missing", msg).result("failed").data(json!({"directory": dir})))?;
            }
            // A disk that is back should not have to wait long.
            self.look_at = Instant::now() + Duration::from_secs(10);
            return Ok(false);
        }
        let real = Arc::new(RealFs::open(dir)?);
        real.set_readers(self.app.machine.readers(dir));
        let mut shelf = Shelf::new(real.clone(), self.folder.clone());
        shelf.recover(&self.app.db, now_ms())?;
        self.apply = true;
        self.shelf = Some(shelf);
        self.place = place;
        self.h.set_fs(Some(real));
        if was_missing {
            lock(&self.h.state).missing = false;
            let msg = format!("{} is back", self.folder.name);
            self.say(Event::new("folder.found", msg).data(json!({"directory": dir})))?;
        }
        self.watch();
        // The comparison starts once events are coming in, so that nothing falls between the two.
        self.compare_at = Instant::now() + Duration::from_secs(3600);
        Ok(true)
    }

    fn say(&self, e: Event) -> Result<()> {
        let e = e.folder(&self.folder.id, &self.folder.name);
        self.app.db.write(Actor::none(), |tx| tx.event(e))?;
        Ok(())
    }

    /// Asks the system for file events. Doing so visits every directory, so it happens on the side.
    fn watch(&mut self) {
        let sees = Arc::new(AtomicBool::new(false));
        self.sees = Some(sees.clone());
        let (h, dir) = (self.h.clone(), self.h.directory.clone());
        std::thread::spawn(move || {
            let (root, to) = (dir.clone(), h.clone());
            let hear = move |e: notify::Result<notify::Event>| match e {
                Ok(e) if e.need_rescan() => to.send(Msg::Compare),
                Ok(e) if matches!(e.kind, EventKind::Access(_)) => {}
                Ok(e) => {
                    for p in &e.paths {
                        let Some(p) = p.strip_prefix(&root).ok().and_then(Path::to_str) else { continue };
                        if p == ".trove/probe" {
                            sees.store(true, Ordering::Relaxed);
                        } else if !p.is_empty() && p != ".trove" && !p.starts_with(".trove/") {
                            to.send(Msg::Touched(p.into()));
                        }
                    }
                }
                Err(_) => to.send(Msg::Compare),
            };
            let config = notify::Config::default().with_follow_symlinks(false);
            let w = RecommendedWatcher::new(hear, config)
                .and_then(|mut w| w.watch(&dir, RecursiveMode::Recursive).map(|()| w));
            if w.is_ok() {
                let _ = fs::write(dir.join(".trove/probe"), "");
                std::thread::sleep(Duration::from_millis(1500));
                let _ = fs::remove_file(dir.join(".trove/probe"));
            }
            if let Err(e) = &w {
                eprintln!(
                    "note: no file events for {}: {e}. It is compared every 10 minutes instead.",
                    dir.display()
                );
            }
            h.send(Msg::Watching(w.ok()));
            h.send(Msg::Compare);
        });
    }

    fn step(&mut self) -> Result<()> {
        if self.stop {
            return Ok(());
        }
        let now = Instant::now();
        let work = self.apply || !self.marks.is_empty() || !self.touched.is_empty() || now >= self.compare_at;
        if (now >= self.look_at || (self.shelf.is_some() && work)) && !self.look()? {
            return Ok(());
        }
        if self.shelf.is_none() {
            return Ok(());
        }
        // Between any two pieces of work, news from devices goes first.
        if self.apply || self.shelf.as_ref().and_then(Shelf::next_retry).is_some_and(|t| t <= now_ms()) {
            self.apply = false;
            return self.write_out();
        }
        self.sort_touched()?;
        let now = Instant::now();
        let whole = now >= self.compare_at;
        if whole || !self.marks.is_empty() {
            return self.compare(whole);
        }
        if now >= self.keep_at {
            self.keep_at = now + Duration::from_secs(60);
            return self.keep();
        }
        Ok(())
    }

    /// Turns paths that have gone quiet into directories to look at.
    fn sort_touched(&mut self) -> Result<()> {
        if self.touched.due().is_none_or(|t| t > Instant::now()) {
            return Ok(());
        }
        let Some(shelf) = &self.shelf else { return Ok(()) };
        let c = self.app.db.reader();
        let st = crate::libstate::LibState { c: &c, folder: &self.folder.id };
        self.marks.merge(self.touched.sort(&*shelf.fs, &st)?);
        Ok(())
    }

    /// Finds what changed on disk and commits it.
    fn compare(&mut self, whole: bool) -> Result<()> {
        let started = Instant::now();
        let mut marks = std::mem::take(&mut self.marks);
        if whole {
            marks.merge(Marks::everything());
        }
        let Some(shelf) = &mut self.shelf else { return Ok(()) };
        let done = shelf.scan(&self.app.db, &marks, &Options::new(now_ms()))?;
        let took = started.elapsed();
        let more = !done.again.is_empty();
        if done.again.all {
            self.compare_at = Instant::now();
        }
        // Directories to look at again. Files that are still being written wait until they are quiet.
        if done.changed {
            self.marks.merge(Marks { all: false, dirs: done.again.dirs });
        }
        let now = Instant::now();
        for p in done.unsettled {
            self.touched.again(p);
        }
        if marks.all && !done.again.all {
            self.compare_took = took;
            let sees =
                self.watcher.is_some() && self.sees.as_ref().is_some_and(|s| s.load(Ordering::Relaxed));
            let every = if done.changed && more {
                Duration::from_secs(60)
            } else if sees {
                Duration::from_secs(3600)
            } else {
                Duration::from_secs(600)
            };
            self.compare_at = now + every.max(took * 20);
            let mut s = lock(&self.h.state);
            s.events = Some(sees);
            s.compared_at = Some(now_ms());
        }
        if let Some(shelf) = &self.shelf {
            let mut s = lock(&self.h.state);
            s.issues = shelf.issues.iter().cloned().collect();
            s.indexing = more && done.changed && (s.indexing || marks.all);
        }
        if done.changed {
            self.apply = true;
        }
        if done.damaged > 0 {
            let _ = self.app.hints.send(Hint::Wanted(self.folder.id.clone()));
        }
        for fx in done.fx {
            self.app.after(fx);
        }
        Ok(())
    }

    /// Brings the disk to the state of the index.
    fn write_out(&mut self) -> Result<()> {
        // In rounds, because one can make room for the next. It stops when a round does nothing.
        for _ in 0..50 {
            let Some(shelf) = &mut self.shelf else { return Ok(()) };
            let (any, look, fx) = shelf.apply(&self.app.db, now_ms())?;
            lock(&self.h.state).issues = shelf.issues.iter().cloned().collect();
            self.marks.merge(look);
            for fx in fx {
                self.app.after(fx);
            }
            if !any {
                return Ok(());
            }
            if self.app.stopping.load(Ordering::Relaxed) {
                break;
            }
        }
        self.apply = true;
        Ok(())
    }

    fn checked(&mut self, id: &str, stat: &Stat, intact: bool) -> Result<()> {
        let Some(shelf) = &self.shelf else { return Ok(()) };
        let base =
            self.app.db.read(|c| Ok(crate::libstate::LibState { c, folder: &self.folder.id }.base(id)?))?;
        // Only if nobody has touched it since.
        if !base.is_some_and(|b| b.stat.unchanged(stat)) {
            return Ok(());
        }
        let mut d = Diff::default();
        if intact { &mut d.verified } else { &mut d.damaged }.push(id.into());
        let (_, fx) = self.app.db.write(Actor::none(), |tx| shelf.note(tx, &d))?;
        self.app.after(fx);
        if !intact {
            let _ = self.app.hints.send(Hint::Wanted(self.folder.id.clone()));
            // Another file here may have the same bytes.
            self.apply = true;
        }
        Ok(())
    }

    /// Removes versions that have a newer one close by, so that a file that is saved all day long does not fill
    /// the disk.
    fn thin(&self, now: i64, tight: bool) -> Result<()> {
        let rows: Vec<Old> = self.app.db.read(|c| {
            let mut q = c.prepare_cached(
                "SELECT v.version_id, v.entry_id, c.at, v.superseded_at, v.placed,
                 EXISTS (SELECT 1 FROM change n JOIN admin_change USING (seq) WHERE n.key_id<>v.key_id
                  AND n.seq=(SELECT min(seq) FROM change WHERE entry_id=v.entry_id
                  AND seq>v.seq AND kind IN ('create','modify','restore'))) FROM version v
                 JOIN entry e USING (entry_id) JOIN change c ON c.seq=v.seq
                 WHERE e.folder_id=?1 ORDER BY v.entry_id, v.seq DESC, v.superseded_at DESC",
            )?;
            let rows = q.query_map([&self.folder.id], |r| {
                Ok(Old {
                    id: r.get(0)?,
                    entry: r.get(1)?,
                    saved: r.get(2)?,
                    superseded: r.get(3)?,
                    placed: r.get(4)?,
                    before_admin: r.get(5)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })?;
        for some in crowded(&rows, now, tight).chunks(500) {
            self.destroy(some, "thinned")?;
        }
        Ok(())
    }

    /// Regular upkeep: what has outlived its time, and what has to go because space is short.
    fn keep(&mut self) -> Result<()> {
        let Some(shelf) = &self.shelf else { return Ok(()) };
        let real = shelf.fs.clone();
        let config = self.app.config();
        let now = now_ms();
        let f = &self.folder;
        self.drop_versions(
            "retention",
            "superseded_at<?2",
            now - config.retention_days * crate::config::DAY,
            i64::MAX,
        )?;
        if Instant::now() >= self.thin_at {
            self.thin(now, false)?;
            self.thin_at = Instant::now() + Duration::from_secs(3600);
        }

        // Uploads that nobody came back for, unless something still has to be made from them.
        let old: Vec<Hash> = self.app.db.read(|c| {
            let mut q = c.prepare_cached(
                "SELECT content_hash FROM upload u WHERE folder_id=?1 AND touched_at<?2 AND NOT EXISTS
                 (SELECT 1 FROM entry e WHERE e.folder_id=?1 AND e.content_hash=u.content_hash AND e.deleted_at IS NULL)
                 AND NOT EXISTS (SELECT 1 FROM version v WHERE v.content_hash=u.content_hash AND v.placed=0) LIMIT 1000",
            )?;
            let rows = q.query_map(params![f.id, now - 7 * crate::config::DAY], |r| index::hash_col(r, 0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?.into_iter().flatten().collect())
        })?;
        for h in old {
            self.app.db.write(Actor::none(), |tx| {
                tx.c.execute(
                    "DELETE FROM upload WHERE folder_id=?1 AND content_hash=?2",
                    params![f.id, h.as_bytes()],
                )?;
                Ok(())
            })?;
            let _ = real.remove(&part(&h));
        }

        let (mut free, total) = real.free_bytes()?;
        let want = config.min_free(total);
        if free < want {
            // One file that is saved often must not push out the only old versions of all the others.
            self.thin(now, true)?;
            free = real.free_bytes()?.0;
        }
        if free < want {
            self.drop_versions("space", "?2>=0", 0, (want - free) as i64)?;
            free = real.free_bytes()?.0;
        }
        if free < want {
            if self.low_at.is_none_or(|t| now - t >= crate::config::DAY) {
                self.low_at = Some(now);
                let msg = format!("The disk of {} is nearly full, so uploads to it are refused", f.name);
                self.say(
                    Event::new("server.disk_low", msg).result("failed").data(json!({"free_bytes": free})),
                )?;
            }
        } else {
            self.low_at = None;
        }
        Ok(())
    }

    /// Removes the oldest versions that match, at least `bytes` of them where there are that many.
    fn drop_versions(&self, cause: &str, which: &str, arg: i64, bytes: i64) -> Result<()> {
        let mut left = bytes;
        while left > 0 {
            let rows: Vec<(String, i64)> = self.app.db.read(|c| {
                let mut q = c.prepare_cached(&format!(
                    "SELECT v.version_id, k.size FROM version v JOIN entry e USING (entry_id)
                     JOIN content k ON k.content_hash=v.content_hash
                     WHERE e.folder_id=?1 AND v.placed=1 AND {which} ORDER BY v.superseded_at LIMIT 500"
                ))?;
                Ok(q.query_map(params![self.folder.id, arg], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<rusqlite::Result<_>>()?)
            })?;
            let mut take = Vec::new();
            for (id, size) in rows {
                if left <= 0 {
                    break;
                }
                left = left.saturating_sub(size);
                take.push(id);
            }
            if take.is_empty() {
                return Ok(());
            }
            self.destroy(&take, cause)?;
            if cause == "retention" && take.len() < 500 {
                return Ok(());
            }
        }
        Ok(())
    }

    fn destroy(&self, versions: &[String], cause: &str) -> Result<()> {
        let (_, fx) = self.app.db.write(Actor::none(), |tx| purge(tx, &self.folder, versions, cause))?;
        if let Some(s) = &self.shelf {
            for (_, v) in &fx.purged {
                let _ = s.fs.remove(&version_path(v));
            }
        }
        Ok(())
    }

    /// The folder is not synced any more: finish what was promised and forget the rest.
    fn finish(&mut self) {
        if self.shelf.is_some() {
            let _ = self.write_out();
        }
        self.close();
        let _ = self.app.db.write(Actor::none(), |tx| {
            for t in ["library", "block", "upload"] {
                tx.c.execute(&format!("DELETE FROM {t} WHERE folder_id=?1"), [&self.folder.id])?;
            }
            Ok(())
        });
    }
}

/// An old version, as far as thinning needs to know it.
struct Old {
    id: String,
    entry: String,
    saved: i64,
    superseded: i64,
    placed: bool,
    /// The next content is from an admin, and this one is not. It stays for its full time, so that people can
    /// always go back to what they had themselves.
    before_admin: bool,
}

/// How far apart old versions have to be, by how long ago they stopped being current. `tight` is for a disk that
/// is nearly full.
fn spacing(age: i64, tight: bool) -> Option<i64> {
    const HOUR: i64 = 3_600_000;
    match age {
        _ if age < if tight { HOUR } else { crate::config::DAY } => None,
        _ if age < 7 * crate::config::DAY => Some(HOUR),
        _ => Some(crate::config::DAY),
    }
}

/// The versions that go because a newer one was saved in the same period. The newest one of each file always
/// stays, which for a deleted file is what brings it back. `rows` has the versions of a file together, newest
/// first.
///
/// Periods go by when a version was saved and not by when it was replaced. Otherwise a file that was good for
/// a week and then ruined by two quick saves would keep only the ruined one.
fn crowded(rows: &[Old], now: i64, tight: bool) -> Vec<String> {
    rows.windows(2)
        .filter(|w| {
            let (newer, v) = (&w[0], &w[1]);
            newer.entry == v.entry
                && v.placed
                && !v.before_admin
                && spacing(now - v.superseded, tight)
                    .is_some_and(|s| newer.saved.div_euclid(s) == v.saved.div_euclid(s))
        })
        .map(|w| w[1].id.clone())
        .collect()
}

/// Deletes versions, with one event for each file they belong to. The caller removes the files in `fx.purged`.
pub fn purge(tx: &mut Tx, folder: &Folder, versions: &[String], cause: &str) -> Result<(u64, i64)> {
    let mut by_entry: BTreeMap<String, (u64, i64)> = BTreeMap::new();
    for v in versions {
        let row: Option<(String, i64)> =
            tx.c.prepare_cached(
                "SELECT entry_id, size FROM version JOIN content USING (content_hash) WHERE version_id=?1",
            )?
            .query_row([v], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let Some((entry, size)) = row else { continue };
        tx.c.prepare_cached("DELETE FROM version WHERE version_id=?1")?.execute([v])?;
        let sum = by_entry.entry(entry).or_default();
        *sum = (sum.0 + 1, sum.1 + size);
        tx.fx.purged.push((folder.id.clone(), v.clone()));
    }
    let mut total = (0, 0);
    for (id, (n, bytes)) in by_entry {
        total = (total.0 + n, total.1 + bytes);
        let Some(e) = index::entry(tx.c, &id)? else { continue };
        let path = index::path(tx.c, e.parent.as_deref(), &e.name)?;
        let why = match cause {
            "retention" => "after its time in the trash was over",
            "space" => "because the disk was nearly full",
            "thinned" => "because newer ones from about the same time are kept",
            _ => "on request",
        };
        let what = if n == 1 { "an old version".into() } else { format!("{n} old versions") };
        let msg = match tx.who.key_label.as_deref() {
            Some(k) => format!("{k} removed {what} of {path} in {} for good", folder.name),
            None => format!("Removed {what} of {path} in {} {why}", folder.name),
        };
        let mut ev = Event::new("file.purged", msg).folder(&folder.id, &folder.name).data(json!({
            "entry_type": "file", "cause": cause, "versions": n, "bytes": bytes
        }));
        (ev.entry_id, ev.path) = (Some(id), Some(path));
        tx.event(ev)?;
    }
    Ok(total)
}

/// Reads every library file once in `scrub_interval_days`, and gives way to everything else.
pub fn verify(app: &Arc<App>) {
    let mut since: Option<(i64, u64, u64)> = None;
    while !app.stopping.load(Ordering::Relaxed) {
        let cutoff = now_ms() - app.config().scrub_interval_days * crate::config::DAY;
        let (mut any, mut skipped) = (false, false);
        for h in app.handles() {
            let Ok(real) = h.fs() else { continue };
            for (id, path, stat, hash) in oldest(app, &h.id, cutoff).unwrap_or_default() {
                any = true;
                let s = since.get_or_insert((now_ms(), 0, 0));
                // A file that changed in the meantime is the business of the ordinary comparison.
                match intact(app, &real, &path, &stat, &hash) {
                    Some(ok) => {
                        (s.1, s.2) = (s.1 + 1, s.2 + u64::from(!ok));
                        h.send(Msg::Checked(id, stat, ok));
                    }
                    None => skipped = true,
                }
                if app.stopping.load(Ordering::Relaxed) {
                    return;
                }
            }
        }
        if any {
            // Let the workers write down what was found before asking again.
            nap(app, if skipped { Duration::from_secs(60) } else { Duration::from_millis(300) });
            continue;
        }
        if let Some((at, files, damaged)) = since.take() {
            app.last_scrub.store(now_ms(), Ordering::Relaxed);
            let data = json!({"files": files, "damaged": damaged, "ms": now_ms() - at});
            let msg = format!("Checked {files} file{}, {damaged} damaged", if files == 1 { "" } else { "s" });
            app.log_event(&Actor::none(), Event::new("server.scrub", msg).data(data));
        }
        nap(app, Duration::from_secs(600));
    }
}

/// Sleeps, but not past the end of the server.
pub fn nap(app: &App, time: Duration) {
    let end = Instant::now() + time;
    while Instant::now() < end && !app.stopping.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(500).min(time));
    }
}

type ToCheck = (EntryId, String, Stat, Hash);

/// The files that were read the longest ago.
fn oldest(app: &App, folder: &str, cutoff: i64) -> Result<Vec<ToCheck>> {
    app.db.read(|c| {
        let mut q = c.prepare_cached(
            "SELECT entry_id FROM library WHERE folder_id=?1 AND type='file' AND damaged=0 AND verified_at<?2
             ORDER BY verified_at LIMIT 200",
        )?;
        let ids: Vec<String> =
            q.query_map(params![folder, cutoff], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        let st = crate::libstate::LibState { c, folder };
        let mut out = Vec::new();
        for id in ids {
            if let (Some(b), Some(path)) = (st.base(&id)?, st.base_path(Some(&id))?)
                && let Some(h) = b.content
            {
                out.push((id, path, b.stat, h));
            }
        }
        Ok(out)
    })
}

/// Reads a file. `None` if it is not the one that was recorded.
fn intact(app: &App, real: &RealFs, path: &str, stat: &Stat, hash: &Hash) -> Option<bool> {
    let same = || matches!(real.stat(path), Ok(Some(m)) if m.stat.unchanged(stat));
    if !same() {
        return None;
    }
    let mut f = real.open_file(path).ok()?;
    let mut buf = vec![0; BLOCK_SIZE];
    let (mut size, mut blocks) = (0u64, Vec::new());
    loop {
        // Everybody else first.
        while app.busy.load(Ordering::Relaxed) > 0 && !app.stopping.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(200));
        }
        if app.stopping.load(Ordering::Relaxed) {
            return None;
        }
        let started = Instant::now();
        let mut n = 0;
        while n < buf.len() {
            match f.read(&mut buf[n..]) {
                Ok(0) => break,
                Ok(k) => n += k,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                // The disk cannot read what it was given, which is damage too.
                Err(_) => return same().then_some(false),
            }
        }
        if n > 0 {
            blocks.push(block_hash(&buf[..n]));
            size += n as u64;
        }
        if n < buf.len() {
            break;
        }
        // At most half of the disk's time.
        std::thread::sleep(started.elapsed().min(Duration::from_millis(200)));
    }
    #[cfg(target_os = "linux")]
    let _ = rustix::fs::fadvise(&f, 0, None, rustix::fs::Advice::DontNeed);
    let ok = content_hash(size, &blocks) == *hash;
    same().then_some(ok)
}

/// Upkeep for everything that is not one folder's own business.
pub fn maintain(app: &Arc<App>) {
    let mut last_day = 0;
    let mut minutes = 0u64;
    while !app.stopping.load(Ordering::Relaxed) {
        nap(app, Duration::from_secs(if minutes == 0 { 5 } else { 60 }));
        if app.stopping.load(Ordering::Relaxed) {
            return;
        }
        minutes += 1;
        if app.open_setup() {
            app.recheck_setup();
            continue;
        }
        let mut results = vec![silent_devices(app)];
        if last_day == 0 {
            last_day = app
                .db
                .read(|c| crate::db::meta(c, "snapshot_at"))
                .ok()
                .flatten()
                .and_then(|t| t.parse().ok())
                .unwrap_or(0);
        }
        // Nightly means once a day, in the small hours where the clock allows it.
        let (now, hour) = (now_ms(), now_ms() / 3_600_000 % 24);
        if now - last_day > crate::config::DAY + 6 * 3_600_000
            || (now - last_day > crate::config::DAY / 2 && hour == 3)
        {
            last_day = now;
            results.push(crate::status::snapshot(app, Actor::none()).map(drop));
            results.push(prune(app));
            results.push(gather(app));
            results.push(strays(app));
        }
        for e in results.into_iter().filter_map(Result::err) {
            app.internal(&Actor::none(), &e);
        }
    }
}

fn silent_devices(app: &App) -> Result<()> {
    let days = app.config().silent_after_days;
    let limit = now_ms() - days * crate::config::DAY;
    type Row = (String, String, Option<i64>);
    let rows: Vec<Row> = app.db.read(|c| {
        let mut q = c.prepare_cached(
            "SELECT device_id, name, last_seen_at FROM device WHERE kind='sync' AND revoked_at IS NULL AND silent_at IS NULL
             AND last_seen_at<?1",
        )?;
        Ok(q.query_map([limit], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?)
    })?;
    for (id, name, seen) in rows {
        app.db.write(Actor::none(), |tx| {
            tx.c.execute("UPDATE device SET silent_at=?2 WHERE device_id=?1", params![id, tx.now])?;
            let mut pending = 0;
            let mut q = tx.c.prepare("SELECT status FROM device_folder WHERE device_id=?1")?;
            for s in q.query_map([&id], |r| r.get::<_, String>(0))? {
                let v: Value = serde_json::from_str(&s?).unwrap_or_default();
                pending += v["pending"]["count"].as_i64().unwrap_or(0);
            }
            drop(q);
            let msg = format!("{name} has not connected for {days} day{}", if days == 1 { "" } else { "s" });
            tx.event(Event::new("device.silent", msg).result("failed").data(json!({
                "target_device_id": id, "last_seen_at": crate::keys::at(seen), "pending": pending
            })))
        })?;
    }
    Ok(())
}

/// Old records with a limited life.
fn prune(app: &App) -> Result<()> {
    let now = now_ms();
    let config = app.config();
    let keep = config.event_retention_days.map(|d| now - d * crate::config::DAY);
    let requests = "DELETE FROM request_done WHERE (key_id, request_ulid) IN
        (SELECT key_id, request_ulid FROM request_done WHERE at<?1 LIMIT 5000)";
    let mut jobs = vec![(requests, now - 7 * crate::config::DAY)];
    if let Some(t) = keep {
        jobs.push(("DELETE FROM event WHERE id IN (SELECT id FROM event WHERE at<?1 LIMIT 5000)", t));
    }
    for (sql, before) in jobs {
        // In pieces, so that nobody waits long for the database.
        while app.db.write(Actor::none(), |tx| Ok(tx.c.execute(sql, [before])?))?.0 == 5000 {}
    }
    app.db.write(Actor::none(), |tx| {
        crate::meter::prune(tx)?;
        crate::guard::prune(tx)
    })?;
    app.tls.as_ref().map_or(Ok(false), |t| t.renew(&app.db, &app.cert_names()))?;
    Ok(())
}

const UNUSED: &str = "NOT EXISTS (SELECT 1 FROM library WHERE content_hash=k.content_hash)
    AND NOT EXISTS (SELECT 1 FROM upload u WHERE u.content_hash=k.content_hash)
    AND NOT EXISTS (SELECT 1 FROM version WHERE content_hash=k.content_hash)
    AND NOT EXISTS (SELECT 1 FROM entry WHERE content_hash=k.content_hash AND deleted_at IS NULL)";

/// Descriptions of contents that nothing refers to any more.
fn gather(app: &App) -> Result<()> {
    let unused: Vec<Hash> = app.db.read(|c| {
        let mut q = c.prepare(&format!("SELECT content_hash FROM content k WHERE {UNUSED}"))?;
        let rows = q.query_map([], |r| index::hash_col(r, 0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?.into_iter().flatten().collect())
    })?;
    for some in unused.chunks(500) {
        app.db.write(Actor::none(), |tx| {
            let mut still = tx.c.prepare(&format!(
                "SELECT EXISTS (SELECT 1 FROM content k WHERE content_hash=?1 AND {UNUSED})"
            ))?;
            for h in some {
                if still.query_row([h.as_bytes()], |r| r.get(0))? {
                    tx.c.prepare_cached("DELETE FROM block WHERE content_hash=?1")?
                        .execute([h.as_bytes()])?;
                    tx.c.prepare_cached("DELETE FROM content WHERE content_hash=?1")?
                        .execute([h.as_bytes()])?;
                }
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// Old versions of folders that are not synced any more, and files in `versions/` that nothing knows.
fn strays(app: &App) -> Result<()> {
    let limit = now_ms() - app.config().retention_days * crate::config::DAY;
    let rows: Vec<(String, String)> = app.db.read(|c| {
        let mut q = c.prepare(
            "SELECT v.version_id, f.directory FROM version v JOIN entry e USING (entry_id) JOIN folder f USING (folder_id)
             WHERE f.removed_at IS NOT NULL AND v.superseded_at<?1 AND f.removed_at<?1",
        )?;
        Ok(q.query_map([limit], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?)
    })?;
    for (v, dir) in rows {
        let Ok(real) = RealFs::open(Path::new(&dir)) else { continue };
        let _ = real.remove(&version_path(&v));
        app.db.write(Actor::none(), |tx| {
            Ok(tx.c.execute("DELETE FROM version WHERE version_id=?1", [&v])?)
        })?;
    }
    for h in app.handles() {
        let Ok(real) = h.fs() else { continue };
        for name in real.names(VERSIONS)? {
            let path = join(VERSIONS, &name);
            let known = |c: &Connection| -> Result<bool> {
                Ok(c.prepare_cached("SELECT EXISTS (SELECT 1 FROM version WHERE version_id=?1)")?
                    .query_row([&name], |r| r.get(0))?)
            };
            if app.db.read(known)? {
                continue;
            }
            // Its change time is when it was put there.
            if let Ok(Some(m)) = real.stat(&path)
                && m.stat.change_ns / 1_000_000 < limit
            {
                let _ = real.remove(&path);
            }
        }
    }
    Ok(())
}

impl App {
    pub fn cert_names(&self) -> Vec<String> {
        let c = self.config();
        let mut names = c.tls_names.clone();
        names.extend(crate::config::split_address(&c.address).map(|(h, _)| h.to_string()));
        names.push(crate::machine::address());
        names
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: i64 = 60_000;
    const DAY: i64 = crate::config::DAY;

    /// What is left of one file that was saved at these times, the last of which is current.
    fn left(saves: &[i64], now: i64, tight: bool) -> Vec<i64> {
        let old = |w: &[i64]| Old {
            id: w[0].to_string(),
            entry: "a".into(),
            saved: w[0],
            superseded: w[1],
            placed: true,
            before_admin: false,
        };
        let rows: Vec<Old> = saves.windows(2).map(old).rev().collect();
        let gone = crowded(&rows, now, tight);
        rows.iter().rev().filter(|v| !gone.contains(&v.id)).map(|v| v.saved).collect()
    }

    #[test]
    fn versions_thin_out_with_age() {
        let start = 1000 * DAY;
        // Saved every minute for a whole day.
        let saves: Vec<i64> = (0..=1440).map(|i| start + i * MINUTE).collect();
        let end = start + DAY;
        assert_eq!(left(&saves, end, false).len(), 1440);
        // All of the last hour, and one for each before.
        assert_eq!(left(&saves, end, true).len(), 60 + 23);
        assert_eq!(left(&saves, end + 2 * DAY, false).len(), 24);
        assert_eq!(left(&saves, end + 8 * DAY, false), [end - MINUTE]);
        // Step by step it comes to the same as at once.
        let mut some = saves.clone();
        for h in 0..=240 {
            some = left(&some, end + h * 60 * MINUTE, false);
            some.push(end);
        }
        assert_eq!(some, [end - MINUTE, end]);
    }

    #[test]
    fn a_good_version_outlives_a_bad_hour() {
        let bad = 1000 * DAY;
        let saves = [bad - 5 * DAY, bad, bad + MINUTE, bad + 2 * MINUTE];
        assert_eq!(left(&saves, bad + 20 * DAY, false), [bad - 5 * DAY, bad + MINUTE]);
        // Nothing goes within a day, or within an hour if space is short.
        assert_eq!(left(&saves, bad + 23 * 60 * MINUTE, false).len(), 3);
        assert_eq!(left(&saves, bad + 50 * MINUTE, true).len(), 3);
        // The only old version of a file stays, however close it is to the current one.
        assert_eq!(left(&[bad, bad + 1], bad + 20 * DAY, true), [bad]);
        // Files do not count for each other.
        let of = |entry: &str| Old {
            id: entry.into(),
            entry: entry.into(),
            saved: bad,
            superseded: bad + 1,
            placed: true,
            before_admin: false,
        };
        assert!(crowded(&[of("a"), of("b")], bad + 20 * DAY, false).is_empty());
    }
}
