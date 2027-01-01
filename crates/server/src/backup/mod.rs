//! The nightly copy of all files to a second place (docs/storage.md §8).
//!
//! The copy is made of ordinary files under their own names. What is replaced or deleted moves aside for a
//! while. A small database, `places.db`, says which content is where, and a copy of it goes along.
//!
//! If somebody chose a password for it, everything is encrypted on its way there (`seal`).

pub mod api;
pub mod place;
pub mod read;
pub mod restore;
pub mod s3;
pub mod seal;

use restore::job;

use crate::{
    app::{App, lock},
    config::DAY,
    db::{meta, set_meta},
    error::{ApiError, Result},
    event::{Actor, Event},
    index::hash_col,
    library::nap,
    problems::Problem,
    shelf,
};
use place::{Place, Store, Target, Verified, failed, stored};
use rusqlite::{Connection, OptionalExtension, functions::FunctionFlags, params};
use seal::{Held, Lock};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    fs,
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};
use trove_core::{hash::Hash, name, time};

pub const KEEP_DAYS: i64 = 90;

/// What was chosen, in `meta` as `backup`. The secret is kept apart, because the database is copied too.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Plan {
    pub backup_id: String,
    pub target: Target,
    /// How long replaced and deleted files stay in the backup.
    pub keep_days: i64,
    pub since: i64,
    #[serde(default)]
    pub encrypted: bool,
}

/// How it went, in `meta` as `backup_report`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Report {
    pub finished_at: Option<i64>,
    pub tried_at: Option<i64>,
    /// Why the last try did not get to the end.
    pub error: Option<String>,
    pub files: u64,
    pub bytes: u64,
    pub copied: u64,
    /// Files that could not be read or stored this time.
    pub left_out: u64,
    pub examples: Vec<String>,
    pub check: Option<Check>,
    /// An encrypted backup has an ordinary one beside it, from before.
    pub open_copy: bool,
}

/// The last test that the backup can be restored.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Check {
    pub at: i64,
    /// Files read back from the backup and compared.
    pub files: u64,
    pub bytes: u64,
    pub damaged: u64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Progress {
    /// `copying`, `checking` or `restoring`.
    pub doing: &'static str,
    pub files: u64,
    pub total_files: u64,
    pub bytes: u64,
    pub total_bytes: u64,
}

/// What the backup thread and the rest of the server tell each other.
#[derive(Default)]
pub struct Desk {
    pub asked: AtomicBool,
    /// The plan has changed, so what is running is of no use any more.
    pub cancel: AtomicBool,
    pub progress: Mutex<Option<Progress>>,
    /// `TROVE_BACKUP`: a directory for backups that is not a disk of its own.
    pub extra: Mutex<Option<PathBuf>>,
}

pub fn plan(c: &Connection) -> Result<Option<Plan>> {
    Ok(meta(c, "backup")?.and_then(|v| serde_json::from_str(&v).ok()))
}
pub fn report(c: &Connection) -> Result<Report> {
    Ok(meta(c, "backup_report")?.and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default())
}
fn set_report(c: &Connection, r: &Report) -> Result<()> {
    set_meta(c, "backup_report", &serde_json::to_string(r)?)
}

fn secret_path(data: &Path) -> PathBuf {
    data.join("backup-login")
}
pub fn secret(data: &Path) -> String {
    fs::read_to_string(secret_path(data)).unwrap_or_default()
}
pub fn set_secret(data: &Path, secret: &str) -> io::Result<()> {
    write_private(data, "backup-login", secret)
}
fn write_private(data: &Path, name: &str, text: &str) -> io::Result<()> {
    let tmp = data.join(format!("{name}.tmp"));
    let _ = fs::remove_file(&tmp);
    let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    fs::rename(tmp, data.join(name))
}

/// The key of the encrypted backup. It is not in the database, for the same reason as the secret.
pub fn held(data: &Path) -> Option<Held> {
    serde_json::from_str(&fs::read_to_string(data.join("backup-key")).ok()?).ok()
}
pub fn set_held(data: &Path, held: &Held) -> io::Result<()> {
    write_private(data, "backup-key", &serde_json::to_string(held).map_err(io::Error::other)?)
}
fn held_for(data: &Path, backup_id: &str) -> io::Result<Held> {
    held(data).filter(|h| h.backup_id == backup_id).ok_or_else(|| {
        failed("The key of the encrypted backup is not on this server any more. Choose Change on the Backup page and type its password")
    })
}

/// What is wrong with the backup, for the overview page and the alerts.
pub fn problems(_: &App, c: &Connection, now: i64) -> Result<Vec<Problem>> {
    let mut out = Vec::new();
    let mut say = |kind, serious, wait, title, text: String, detail| {
        out.push(Problem { kind, about: String::new(), serious, wait, title, text, detail });
    };
    if let Some(e) = job(c)?.and_then(|j| j.error) {
        let text = "Trove cannot bring the files back from the backup at the moment. It goes on trying. The Backup page says why.";
        say("restore_stopped", true, 10, "Restore has stopped", text.into(), Some(e));
        return Ok(out);
    }
    let Some(p) = plan(c)? else { return Ok(out) };
    let r = report(c)?;
    if let Some(d) = r.check.as_ref().map(|c| c.damaged).filter(|d| *d > 0) {
        let they = if d == 1 { "file in the backup was" } else { "files in the backup were" };
        let text = format!(
            "{d} {they} damaged. The next backup copies them again. The backup disk may be failing, so check it."
        );
        say("backup_damaged", true, 0, "Damaged backup", text, None);
    }
    let days = (now - r.finished_at.unwrap_or(p.since)) / DAY;
    if days >= 3 {
        let text = format!("There has been no complete backup for {days} days. The Backup page says why.");
        say("backup_old", true, 0, "No backup", text, r.error);
    } else if let Some(e) = r.error {
        // Tried again every hour.
        let text = "The last backup did not finish. Trove tries again every hour. The Backup page says why.";
        say("backup_failed", false, 180, "Backup failed", text.into(), Some(e));
    }
    Ok(out)
}

/// A sentence that ends like one.
fn sentence(e: &io::Error) -> String {
    let e = e.to_string();
    format!("{}.", e.trim_end_matches('.'))
}

pub const MARK: &str = "backup.json";
const README: &str =
    "This is a backup made by Trove. Every file is an ordinary file that any program can open.

Files    everything as it was when the last backup ran
Older    files that were replaced or deleted since, by the date of the backup that moved them there
Server   what Trove needs to bring the whole server back: users, computers, folders and settings

To get one file back, copy it from here. To bring everything back, install Trove on any machine, make this
backup available to it, and choose \"Bring a server back\" on its first page.

Keep this as safe as the server itself. Whoever has it can read every file.
";
const README_SEALED: &str =
    "This is an encrypted backup made by Trove. It opens only with Trove and with its password.
Nobody can open it without the password, the makers of Trove included.

To bring everything back, install Trove on any machine, make this backup available to it, and choose
\"Bring a server back\" on its first page. It asks for the password.

To get single files, run this on a machine with Trove. It asks for the password too:
trove-server read-backup --from THIS-DIRECTORY --to ANOTHER-DIRECTORY PART-OF-A-NAME

Do not delete or change backup.json. Without the key in it, the password opens nothing. The file
backup-copy.json is a copy of it.
";

/// What `backup.json` says.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Mark {
    pub backup_id: String,
    pub server_id: String,
    pub server_name: String,
    #[serde(default)]
    pub finished_at: Option<String>,
    #[serde(default)]
    pub files: u64,
    #[serde(default)]
    pub bytes: u64,
    /// Only in an encrypted backup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock: Option<Lock>,
}

/// Without the lock an encrypted backup is lost, so there are two.
const MARK_COPY: &str = "backup-copy.json";

pub fn mark(place: &Place) -> io::Result<Option<Mark>> {
    let read = |at: &str| -> io::Result<Option<Option<Mark>>> {
        let Some(r) = place.get(at)? else { return Ok(None) };
        let mut text = Vec::new();
        io::Read::read_to_end(&mut io::Read::take(r, 1 << 20), &mut text)?;
        Ok(Some(serde_json::from_slice(&text).ok().filter(|m: &Mark| !place.encrypted || m.lock.is_some())))
    };
    let mut m = read(MARK)?;
    if place.encrypted && !matches!(m, Some(Some(_))) {
        // Also when it is gone. The place must not be taken for an empty one, because a new key would then
        // replace the only one that opens these files.
        m = read(MARK_COPY)?.or(m);
    }
    let Some(m) = m else { return Ok(None) };
    m.map(Some).ok_or_else(|| failed("The file backup.json in the backup is damaged"))
}
fn put_mark(place: &Place, m: &Mark) -> io::Result<()> {
    let text = serde_json::to_string_pretty(m).map_err(io::Error::other)?;
    let put = |at| place.put(at, text.len() as u64, time::now_ms(), &mut text.as_bytes());
    if place.encrypted {
        put(MARK_COPY)?;
    }
    put(MARK)
}

/// The databases of a run, in `/data/backup`.
fn work(app: &App) -> PathBuf {
    app.data.join("backup")
}
const PLACES: &str = "Server/places.db";

pub fn functions(c: &Connection) -> Result<()> {
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    c.create_scalar_function("name_key", 1, flags, |x| Ok(name::key(&x.get::<String>(0)?)))?;
    c.create_scalar_function("stored", 1, flags, |x| Ok(stored(&x.get::<String>(0)?)))?;
    Ok(())
}

/// Opens `places.db`: what is in the backup, and where.
fn open_places(path: &Path) -> Result<Connection> {
    let c = Connection::open(path)?;
    c.execute_batch(
        "PRAGMA journal_mode=DELETE; PRAGMA synchronous=NORMAL; PRAGMA temp_store=MEMORY;
         CREATE TABLE IF NOT EXISTS info (name TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
         -- `path` is the folder's name and the path in it. A file that nobody knows has `//` in front.
         CREATE TABLE IF NOT EXISTS file (path TEXT PRIMARY KEY, spot TEXT NOT NULL, at TEXT NOT NULL,
           hash BLOB NOT NULL, size INTEGER NOT NULL, read_at INTEGER NOT NULL) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS file_spot ON file (spot);
         CREATE INDEX IF NOT EXISTS file_hash ON file (hash);
         CREATE INDEX IF NOT EXISTS file_read ON file (read_at);
         -- Where files went, or were about to go, since the last run that got to its end.
         CREATE TABLE IF NOT EXISTS moved (hash BLOB NOT NULL, at TEXT NOT NULL, PRIMARY KEY (hash, at)) WITHOUT ROWID;
         -- What is in `Older`. Backups from before 0.7 lack the files that they moved there.
         CREATE TABLE IF NOT EXISTS older (at TEXT PRIMARY KEY, hash BLOB NOT NULL) WITHOUT ROWID;",
    )?;
    functions(&c)?;
    Ok(c)
}

/// Fetches a small file of the backup.
fn fetch(place: &Place, at: &str, to: &Path) -> io::Result<bool> {
    let Some(mut r) = place.get(at)? else { return Ok(false) };
    let mut f = fs::File::create(to)?;
    io::copy(&mut r, &mut f)?;
    f.sync_all()?;
    Ok(true)
}

/// One file to be copied.
struct Todo {
    path: String,
    at: String,
    hash: Hash,
    size: u64,
    mtime: i64,
    folder: String,
}

fn todo(r: &rusqlite::Row) -> rusqlite::Result<Todo> {
    Ok(Todo {
        path: r.get(0)?,
        at: r.get(1)?,
        hash: hash_col(r, 2)?.unwrap_or(Hash([0; 32])),
        size: r.get::<_, i64>(3)? as u64,
        mtime: r.get(4)?,
        folder: r.get(5)?,
    })
}

enum Fault {
    /// This file cannot be read here at the moment.
    Source(String),
    Place(io::Error),
}

struct Run<'a> {
    app: &'a Arc<App>,
    place: Place,
    plan: Plan,
    c: Connection,
    /// The name of this run, for the directory in `Older`.
    name: String,
    copied: u64,
    refused: u64,
    why: Vec<(String, String)>,
}

fn e2io(e: ApiError) -> io::Error {
    failed(e.message)
}

type Io<T> = io::Result<T>;
fn sql<T>(r: rusqlite::Result<T>) -> Io<T> {
    r.map_err(|e| failed(format!("The list of the backup cannot be used: {e}")))
}

impl App {
    fn halt(&self) -> Io<()> {
        if self.stopping.load(Ordering::Relaxed) || self.backup.cancel.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(())
    }
    pub fn progress(&self, f: impl FnOnce(&mut Progress)) {
        f(lock(&self.backup.progress).get_or_insert_default());
    }
}

/// Runs `f` on every item, several at a time.
pub fn spread<'a, T: Sync, R: Send>(items: &'a [T], workers: usize, f: impl Fn(&'a T) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let out = Mutex::new(Vec::with_capacity(items.len()));
    std::thread::scope(|s| {
        for _ in 0..workers.min(items.len()) {
            s.spawn(|| {
                while let Some(x) = items.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let r = f(x);
                    lock(&out).push(r);
                }
            });
        }
    });
    out.into_inner().unwrap_or_else(|e| e.into_inner())
}

/// Files copied at a time. Each needs a buffer, and a disk that spins does worse with many.
pub fn workers(app: &App, place: &Place) -> usize {
    match place.store {
        Store::S3(_) => (app.machine.memory / (128 << 20)).clamp(1, 8) as usize,
        Store::Dir(_) => 2.min(app.machine.hashers().max(1)),
    }
}

/// Files of the snapshot that are not in the backup under their path with their content.
const LACKING: &str =
    "SELECT w.path, w.at, w.hash, w.size, w.mtime, w.folder FROM p.want w LEFT JOIN file f USING (path)
    WHERE f.path IS NULL AND NOT EXISTS (SELECT 1 FROM p.skip s WHERE s.path=w.path)";
/// Those that take nobody's place.
const NEW: &str = "AND NOT EXISTS (SELECT 1 FROM file g WHERE g.spot=w.spot) AND NOT EXISTS (SELECT 1 FROM p.move m WHERE m.dest=w.path)
    AND NOT EXISTS (SELECT 1 FROM p.late l WHERE l.path=w.path)";

impl Run<'_> {
    /// Everything from start to end. What was done remains done when it stops in between.
    fn go(&mut self) -> Io<Report> {
        let dir = work(self.app);
        self.app.progress(|p| *p = Progress { doing: "copying", ..Progress::default() });
        // The list is made from the snapshot that goes into the backup, so the two belong together.
        crate::status::snapshot(self.app, Actor::none()).map_err(e2io)?;
        let snap = dir.join("trove.copy.db");
        let _ = fs::remove_file(&snap);
        fs::hard_link(dir.join("trove.db"), &snap)
            .or_else(|_| fs::copy(dir.join("trove.db"), &snap).map(drop))?;
        self.want(&snap)?;
        self.compare()?;
        self.expire()?;
        self.sort_out()?;
        let (files, bytes): (u64, u64) = sql(self.c.query_row(
            "SELECT count(*), ifnull(sum(size),0) FROM p.want w WHERE NOT EXISTS (SELECT 1 FROM p.move m WHERE m.dest=w.path)
             AND NOT EXISTS (SELECT 1 FROM file f WHERE f.path=w.path AND f.hash=w.hash AND f.at=w.at)",
            [],
            |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
        ))?;
        self.app.progress(|p| (p.total_files, p.total_bytes) = (files, bytes));
        self.copy(NEW)?;
        self.keep_unreadable()?;
        self.make_room()?;
        self.copy("")?;
        // Some were being changed, or had to wait for others to go.
        if sql(self.c.execute("DELETE FROM p.skip", []))? > 0 {
            self.why.clear();
            nap(self.app, Duration::from_secs(5));
            self.copy("")?;
        }

        // The list comes first. It also has what the last snapshot needs, so wherever this breaks off,
        // the snapshot that is there finds its files.
        self.send_places()?;
        self.place.put_file("Server/trove.db", &snap)?;
        for f in ["cert.pem", "key.pem"] {
            let from = self.app.data.join("tls").join(f);
            if from.exists() {
                self.place.put_file(&format!("Server/tls/{f}"), &from)?;
            }
        }
        if sql(self.c.execute("DELETE FROM moved", []))? > 0 {
            self.send_places()?;
        }
        let readme = if self.place.encrypted { README_SEALED } else { README };
        self.place.put("README.txt", readme.len() as u64, time::now_ms(), &mut readme.as_bytes())?;
        let (files, bytes) =
            sql(self.c.query_row("SELECT count(*), ifnull(sum(size),0) FROM file", [], |r| {
                Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64))
            }))?;
        let now = time::now_ms();
        put_mark(&self.place, &self.mark(Some(time::format(now)), files, bytes)?)?;
        let left_out =
            sql(self.c.query_row("SELECT count(*) FROM p.skip", [], |r| r.get::<_, i64>(0)))? as u64;
        Ok(Report {
            finished_at: Some(now),
            files,
            bytes,
            copied: self.copied,
            left_out,
            open_copy: self.place.encrypted && self.open_copy(),
            examples: self.why.iter().take(20).map(|(p, w)| format!("/{p}: {w}")).collect(),
            ..Report::default()
        })
    }

    /// Whether what is encrypted here can still be read by anybody next to it.
    fn open_copy(&self) -> bool {
        Place::open(&self.plan.target, &secret(&self.app.data), false)
            .and_then(|p| Ok(p.get(MARK)?.is_some()))
            .unwrap_or(false)
    }

    fn mark(&self, finished_at: Option<String>, files: u64, bytes: u64) -> Io<Mark> {
        // Read now, because the password may have been changed since the run began.
        let lock = match self.place.encrypted {
            true => Some(held_for(&self.app.data, &self.plan.backup_id)?.lock),
            false => None,
        };
        Ok(Mark {
            lock,
            backup_id: self.plan.backup_id.clone(),
            server_id: server_id(self.app).map_err(e2io)?,
            server_name: self.app.config().server_name.clone(),
            finished_at,
            files,
            bytes,
        })
    }

    /// Lists what the snapshot says should be in the backup.
    fn want(&mut self, snap: &Path) -> Io<()> {
        let p = work(self.app).join("plan.db");
        let _ = fs::remove_file(&p);
        let c = &self.c;
        let text = |p: &Path| p.display().to_string();
        sql(c.execute("ATTACH ?1 AS p", [text(&p)]))?;
        sql(c.execute("ATTACH ?1 AS s", [text(snap)]))?;
        sql(c.execute_batch(
            "PRAGMA p.synchronous=OFF; PRAGMA p.journal_mode=OFF;
             CREATE TABLE p.dir (id TEXT PRIMARY KEY, path TEXT NOT NULL) WITHOUT ROWID;
             CREATE TABLE p.want (path TEXT PRIMARY KEY, spot TEXT NOT NULL, at TEXT NOT NULL, hash BLOB NOT NULL,
               size INTEGER NOT NULL, mtime INTEGER NOT NULL, folder TEXT NOT NULL) WITHOUT ROWID;
             CREATE TABLE p.skip (path TEXT PRIMARY KEY) WITHOUT ROWID;
             CREATE TABLE p.gone (path TEXT PRIMARY KEY, at TEXT NOT NULL, hash BLOB NOT NULL, size INTEGER NOT NULL) WITHOUT ROWID;
             CREATE TABLE p.move (path TEXT PRIMARY KEY, dest TEXT NOT NULL UNIQUE) WITHOUT ROWID;",
        ))?;
        for (id, top) in tops(c, "s").map_err(e2io)? {
            list_dirs(c, "p.dir", "s", &id, &top).map_err(e2io)?;
            sql(c.execute(
                "INSERT INTO p.want SELECT path, name_key(stored(path)), stored(path), hash, size, mtime, ?1 FROM
                   (SELECT CASE WHEN e.parent_id IS NULL THEN ?2 ELSE d.path END || '/' || e.name AS path,
                      e.content_hash AS hash, ifnull(e.size,0) AS size, ifnull(e.mtime,0) AS mtime
                    FROM s.entry e LEFT JOIN p.dir d ON d.id=e.parent_id
                    WHERE e.folder_id=?1 AND e.type='file' AND e.deleted_at IS NULL AND (e.parent_id IS NULL OR d.id IS NOT NULL))",
                params![id, top],
            ))?;
            self.app.halt()?;
        }
        sql(c.execute_batch("CREATE INDEX p.want_hash ON want (hash); DROP TABLE p.dir;"))
    }

    /// Compares the list of what is in the backup with what is really there.
    fn compare(&mut self) -> Io<()> {
        sql(self.c.execute_batch(
            "CREATE TABLE p.seen (at TEXT PRIMARY KEY, size INTEGER NOT NULL) WITHOUT ROWID;",
        ))?;
        let c = &self.c;
        self.place.list("Files", &mut |some| {
            self.app.halt()?;
            sql(c.execute_batch("BEGIN"))?;
            for (at, size) in some {
                sql(sql(c.prepare_cached("INSERT OR REPLACE INTO p.seen VALUES (?1,?2)"))?
                    .execute(params![at, size as i64]))?;
            }
            sql(c.execute_batch("COMMIT"))
        })?;
        sql(c.execute_batch(
            "DELETE FROM file WHERE NOT EXISTS (SELECT 1 FROM p.seen s WHERE s.at=file.at AND s.size=file.size);
             CREATE INDEX IF NOT EXISTS file_at ON file (at);
             INSERT OR REPLACE INTO file SELECT '//' || at, name_key(at), at, zeroblob(32), size, 0 FROM p.seen s
               WHERE NOT EXISTS (SELECT 1 FROM file f WHERE f.at=s.at);
             DROP TABLE p.seen;",
        ))
    }

    /// Removes files that were replaced or deleted long ago.
    fn expire(&mut self) -> Io<()> {
        let limit = older_name(time::now_ms() - self.plan.keep_days * DAY);
        for n in self.place.names("Older")? {
            if n < limit && is_older_name(&n) {
                self.app.halt()?;
                self.remove_older(&n)?;
            }
        }
        Ok(())
    }

    /// Finds what has to leave its place, and what of that only moved.
    fn sort_out(&mut self) -> Io<()> {
        self.find_late()?;
        sql(self.c.execute_batch(
            "INSERT INTO p.gone SELECT f.path, f.at, f.hash, f.size FROM file f LEFT JOIN p.want w USING (path)
               WHERE w.path IS NULL OR w.hash<>f.hash OR w.at<>f.at;
             INSERT OR IGNORE INTO p.move SELECT g.path, w.path FROM p.gone g JOIN p.want w ON w.hash=g.hash
               WHERE NOT EXISTS (SELECT 1 FROM file f WHERE f.spot=w.spot)
               AND NOT EXISTS (SELECT 1 FROM p.late l WHERE l.path=w.path);",
        ))
    }

    /// Finds files that can only come once others have left: a directory of theirs is still a file in the
    /// backup, or the other way round.
    fn find_late(&mut self) -> Io<()> {
        let c = &self.c;
        // What is before the last `/`.
        let up = |s: &str| {
            format!("substr(rtrim({s}, replace({s},'/','')), 1, length(rtrim({s}, replace({s},'/','')))-1)")
        };
        sql(c.execute_batch(
            "CREATE TABLE p.late (path TEXT PRIMARY KEY) WITHOUT ROWID; CREATE INDEX p.want_spot ON want (spot);",
        ))?;
        for (dirs, files) in [("was", "file"), ("will", "p.want")] {
            sql(c.execute_batch(&format!(
                "CREATE TABLE p.{dirs} (spot TEXT PRIMARY KEY) WITHOUT ROWID;
                 INSERT OR IGNORE INTO p.{dirs} WITH RECURSIVE d(s) AS (SELECT {} FROM {files} UNION SELECT {} FROM d WHERE instr(s,'/'))
                   SELECT s FROM d WHERE s<>'';",
                up("spot"),
                up("s"),
            )))?;
        }
        // `0` comes right after `/`.
        sql(c.execute_batch(
            "INSERT OR IGNORE INTO p.late SELECT w.path FROM p.want w JOIN p.was USING (spot);
             INSERT OR IGNORE INTO p.late SELECT w.path FROM file f JOIN p.will USING (spot)
               JOIN p.want w ON w.spot>f.spot||'/' AND w.spot<f.spot||'0';
             DROP TABLE p.was; DROP TABLE p.will;",
        ))
    }

    /// The last good copy of a file stays where it is while the new content cannot be read.
    fn keep_unreadable(&mut self) -> Io<()> {
        let changed: Vec<Todo> = {
            let mut q = sql(self.c.prepare(
                "SELECT w.path, w.at, w.hash, w.size, w.mtime, w.folder FROM p.gone g JOIN p.want w USING (path) WHERE w.at=g.at",
            ))?;
            sql(sql(q.query_map([], todo))?.collect::<rusqlite::Result<_>>())?
        };
        for t in changed {
            if let Err(why) = source(self.app, &t).map(drop) {
                sql(self.c.execute("DELETE FROM p.gone WHERE path=?1", [&t.path]))?;
                sql(self.c.execute("DELETE FROM p.move WHERE path=?1", [&t.path]))?;
                self.skip(&t, why)?;
            }
        }
        Ok(())
    }

    fn older(&self, at: &str) -> String {
        format!("Older/{}/{}", self.name, at.strip_prefix("Files/").unwrap_or(at))
    }

    fn send_places(&self) -> Io<()> {
        let tmp = work(self.app).join("places.send.db");
        let _ = fs::remove_file(&tmp);
        sql(self.c.execute("VACUUM INTO ?1", [tmp.display().to_string()]))?;
        self.place.put_file(PLACES, &tmp)?;
        fs::remove_file(tmp)
    }

    /// Moves files whose place is needed or that are not wanted any more.
    fn make_room(&mut self) -> Io<()> {
        type Move = (String, String, i64, Vec<u8>, Option<(String, String)>, String);
        let place = &self.place;
        let all: Vec<Move> = {
            let mut q = sql(self.c.prepare(
                "SELECT g.path, g.at, g.size, g.hash, w.path, w.at FROM p.gone g LEFT JOIN p.move m ON m.path=g.path
                 LEFT JOIN p.want w ON w.path=m.dest ORDER BY w.path IS NULL",
            ))?;
            let rows = q.query_map([], |r| {
                let to = r.get::<_, Option<String>>(4)?.zip(r.get::<_, Option<String>>(5)?);
                let at: String = r.get(1)?;
                let dest = to.as_ref().map_or_else(|| self.older(&at), |t| t.1.clone());
                Ok((r.get(0)?, at, r.get(2)?, r.get(3)?, to, dest))
            });
            sql(sql(rows)?.collect::<rusqlite::Result<_>>())?
        };
        if all.is_empty() {
            return Ok(());
        }
        // Said before it is done. If this run breaks off, the last snapshot can still be restored.
        sql(self.c.execute_batch("BEGIN"))?;
        for m in &all {
            sql(sql(self.c.prepare_cached("INSERT OR IGNORE INTO moved VALUES (?1,?2)"))?
                .execute(params![m.3, m.5]))?;
            if m.4.is_none() && m.3 != [0; 32] {
                sql(sql(self.c.prepare_cached("INSERT OR REPLACE INTO older VALUES (?1,?2)"))?
                    .execute(params![m.5, m.3]))?;
            }
        }
        sql(self.c.execute_batch("COMMIT"))?;
        self.send_places()?;
        for some in all.chunks(200) {
            self.app.halt()?;
            let done =
                spread(some, workers(self.app, &self.place), |m| (m, place.rename(&m.1, &m.5, m.2 as u64)));
            let mut fault = None;
            sql(self.c.execute_batch("BEGIN"))?;
            for (m, r) in done {
                match (r, &m.4) {
                    (Ok(true), Some((path, at))) => {
                        sql(self.c.execute(
                            "UPDATE OR REPLACE file SET path=?2, at=?3, spot=name_key(?3) WHERE path=?1",
                            params![m.0, path, at],
                        ))?;
                    }
                    (Ok(_), _) => drop(sql(self.c.execute("DELETE FROM file WHERE path=?1", [&m.0]))?),
                    (Err(e), _) => fault = Some(e),
                }
            }
            sql(self.c.execute_batch("COMMIT"))?;
            if let Some(e) = fault {
                return Err(e);
            }
        }
        Ok(())
    }

    /// Copies what is lacking.
    fn copy(&mut self, which: &str) -> Io<()> {
        loop {
            self.app.halt()?;
            let some: Vec<Todo> = {
                let mut q = sql(self.c.prepare_cached(&format!("{LACKING} {which} LIMIT 200")))?;
                sql(sql(q.query_map([], todo))?.collect::<rusqlite::Result<_>>())?
            };
            if some.is_empty() {
                return Ok(());
            }
            let (app, place) = (self.app, &self.place);
            let done = spread(&some, workers(self.app, &self.place), |t| (t, one(app, place, t)));
            let now = time::now_ms();
            let mut fault = None;
            sql(self.c.execute_batch("BEGIN"))?;
            for (t, r) in done {
                match r {
                    Ok(()) => {
                        self.copied += 1;
                        sql(sql(self.c.prepare_cached(
                            "INSERT OR REPLACE INTO file VALUES (?1,name_key(?2),?2,?3,?4,?5)",
                        ))?
                        .execute(params![
                            t.path,
                            t.at,
                            t.hash.as_bytes(),
                            t.size as i64,
                            now
                        ]))?;
                    }
                    Err(Fault::Source(why)) => self.skip(t, why)?,
                    Err(Fault::Place(e)) if self.app.halt().is_err() || is_full(&e) => fault = Some(e),
                    Err(Fault::Place(e)) => {
                        // One name that this place does not take must not stop the others.
                        self.refused += 1;
                        self.skip(t, sentence(&e))?;
                        fault = Some(e);
                    }
                }
            }
            sql(self.c.execute_batch("COMMIT"))?;
            let Some(e) = fault else { continue };
            self.app.halt()?;
            if is_full(&e) {
                self.drop_oldest()?;
            } else if self.refused > 100 || !self.still_there() {
                return Err(e);
            }
        }
    }

    fn skip(&mut self, t: &Todo, why: String) -> Io<()> {
        sql(self.c.execute("INSERT OR IGNORE INTO p.skip VALUES (?1)", [&t.path]))?;
        if self.why.len() < 20 {
            self.why.push((t.path.clone(), why));
        }
        Ok(())
    }

    fn still_there(&self) -> bool {
        matches!(mark(&self.place), Ok(Some(m)) if m.backup_id == self.plan.backup_id)
    }

    /// Makes space on a full disk at the cost of the oldest replaced and deleted files.
    fn drop_oldest(&self) -> Io<()> {
        let mut all: Vec<String> =
            self.place.names("Older")?.into_iter().filter(|n| is_older_name(n) && *n != self.name).collect();
        all.sort();
        let Some(n) = all.first() else {
            return Err(failed("The backup disk is full. It has to be at least as large as all your files"));
        };
        self.remove_older(n)
    }

    /// Removes what one backup had moved to `Older`.
    fn remove_older(&self, n: &str) -> Io<()> {
        self.place.remove_all(&format!("Older/{n}"))?;
        // `0` comes right after `/`.
        sql(self.c.execute(
            "DELETE FROM older WHERE at>?1 AND at<?2",
            [format!("Older/{n}/"), format!("Older/{n}0")],
        ))
        .map(drop)
    }
}

/// Opens the file here that has the content.
fn source(app: &App, t: &Todo) -> std::result::Result<fs::File, String> {
    let real = app.disk(&t.folder).map_err(|e| e.message)?;
    let found = app.db.read(|c| shelf::locate(&*real, c, &t.folder, &t.hash)).map_err(|e| e.message)?;
    let from = found.ok_or("It is being changed at the moment.")?;
    real.open_file(&from.path).map_err(|e| sentence(&e))
}

fn one(app: &App, place: &Place, t: &Todo) -> std::result::Result<(), Fault> {
    app.halt().map_err(Fault::Place)?;
    let mut from = Verified::new(source(app, t).map_err(Fault::Source)?, t.hash);
    let done = place.put(&t.at, t.size, t.mtime, &mut from);
    if done.is_ok() {
        app.progress(|p| (p.files, p.bytes) = (p.files + 1, p.bytes + t.size));
    }
    done.map_err(|e| if from.bad { Fault::Source(sentence(&e)) } else { Fault::Place(e) })
}

fn is_full(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded)
}

/// `2026-12-30 031903`: sorts by time, and any disk can store it.
fn older_name(ms: i64) -> String {
    time::format(ms)[..19].replace('T', " ").replace(':', "")
}
fn is_older_name(n: &str) -> bool {
    n.len() == 17
        && n.bytes().enumerate().all(|(i, b)| match i {
            4 | 7 => b == b'-',
            10 => b == b' ',
            _ => b.is_ascii_digit(),
        })
}

pub fn server_id(app: &App) -> Result<String> {
    Ok(app.db.read(|c| meta(c, "server_id"))?.unwrap_or_default())
}

/// The folders of a database with the directory that each has in the backup.
fn tops(c: &Connection, db: &str) -> Result<Vec<(String, String)>> {
    let mut q = c.prepare(&format!(
        "SELECT folder_id, name FROM {db}.folder WHERE removed_at IS NULL ORDER BY created_at, folder_id"
    ))?;
    let rows: Vec<(String, String)> =
        q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    let mut used = std::collections::HashSet::new();
    Ok(rows
        .into_iter()
        .map(|(id, n)| {
            let n = n.replace(['/', '\\'], "-");
            let mut top = n.clone();
            let mut i = 2;
            while matches!(top.as_str(), "." | "..") || !used.insert(name::key(&top)) {
                top = format!("{n} ({i})");
                i += 1;
            }
            (id, top)
        })
        .collect())
}

/// Writes the live directories of a folder into a table, with their paths.
fn list_dirs(c: &Connection, table: &str, db: &str, folder: &str, top: &str) -> Result<()> {
    c.execute(
        &format!(
            "INSERT INTO {table} WITH RECURSIVE t(id, path) AS (
               SELECT entry_id, ?2 || name FROM {db}.entry WHERE folder_id=?1 AND parent_id IS NULL AND type='dir' AND deleted_at IS NULL
               UNION ALL
               SELECT e.entry_id, t.path || '/' || e.name FROM t JOIN {db}.entry e ON e.parent_id=t.id
                 WHERE e.type='dir' AND e.deleted_at IS NULL)
             SELECT id, path FROM t"
        ),
        params![folder, if top.is_empty() { String::new() } else { format!("{top}/") }],
    )?;
    Ok(())
}

/// Opens the place of a plan, if it is the one that was set up.
fn open(app: &App, plan: &Plan) -> io::Result<Place> {
    let mut place = Place::open(&plan.target, &secret(&app.data), plan.encrypted)?;
    match mark(&place)? {
        Some(m) if m.backup_id == plan.backup_id => {
            if plan.encrypted {
                place.unlock(held_for(&app.data, &plan.backup_id)?.seal()?);
            }
            Ok(place)
        }
        Some(_) => Err(failed(format!("There is another backup at {}", plan.target.words()))),
        // An empty directory is what is left where a disk is not mounted. Filling it would fill the wrong disk.
        None => Err(failed(format!(
            "The backup is not at {}. If the disk is new or was erased, set the backup up again",
            plan.target.words()
        ))),
    }
}

/// The list of what is in the backup: the one from last time, or the one in the backup itself.
fn places(app: &App, place: &Place, plan: &Plan) -> Result<Connection> {
    let path = work(app).join("places.db");
    crate::db::private_dir(&work(app))?;
    let known = |c: &Connection| -> Result<bool> {
        let id: Option<String> =
            c.query_row("SELECT value FROM info WHERE name='backup_id'", [], |r| r.get(0)).optional()?;
        Ok(id.as_ref() == Some(&plan.backup_id))
    };
    if path.exists()
        && let Ok(c) = open_places(&path)
        && known(&c).unwrap_or(false)
    {
        return Ok(c);
    }
    let _ = fs::remove_file(&path);
    let _ = fs::remove_file(path.with_extension("db-journal"));
    if fetch(place, PLACES, &path)?
        && let Ok(c) = open_places(&path)
        && known(&c).unwrap_or(false)
    {
        return Ok(c);
    }
    let _ = fs::remove_file(&path);
    let c = open_places(&path)?;
    c.execute("INSERT INTO info VALUES ('backup_id', ?1)", [&plan.backup_id])?;
    Ok(c)
}

/// Makes a backup now.
fn back_up(app: &Arc<App>, plan: &Plan) -> io::Result<(Report, Place)> {
    let place = open(app, plan)?;
    let c = places(app, &place, plan).map_err(e2io)?;
    let stored = place.stored();
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    sql(c.create_scalar_function("stored", 1, flags, move |x| Ok(stored(&x.get::<String>(0)?))))?;
    let name = older_name(time::now_ms());
    let mut run = Run { app, place, plan: plan.clone(), c, name, copied: 0, refused: 0, why: vec![] };
    let done = run.go();
    let Run { place, c, .. } = run;
    drop(c);
    for f in ["plan.db", "trove.copy.db", "places.send.db"] {
        let _ = fs::remove_file(work(app).join(f));
    }
    done.map(|r| (r, place))
}

/// Reads part of the backup back, the way a restore would: the database, and the files that were read the
/// longest ago. On a disk every file gets its turn in `scrub_interval_days`.
fn check(app: &Arc<App>, plan: &Plan, place: &Place) -> io::Result<Check> {
    let c = places(app, place, plan).map_err(e2io)?;
    if plan.encrypted && mark(place)?.and_then(|m| m.lock) != Some(held_for(&app.data, &plan.backup_id)?.lock)
    {
        return Err(failed("The key in backup.json is not the one that was written there"));
    }
    let kit = restore::Kit::fetch(place, &work(app).join("check"))?;
    let total: i64 = sql(c.query_row("SELECT ifnull(sum(size),0) FROM file", [], |r| r.get(0)))?;
    let budget = if plan.target.is_cloud() {
        // Reading back is what cloud storage charges for.
        500 << 20
    } else {
        total / app.config().scrub_interval_days.max(1) + (100 << 20)
    };
    kit.complete()?;
    let some: Vec<(String, Hash, i64, String)> = {
        let mut q = sql(
            c.prepare("SELECT path, hash, size, at FROM file WHERE size<=?1 ORDER BY read_at LIMIT 100000")
        )?;
        let limit = if plan.target.is_cloud() { budget } else { i64::MAX };
        let mut rows = sql(q.query([limit]))?;
        let (mut out, mut sum) = (Vec::new(), 0);
        while let Some(r) = sql(rows.next())? {
            sum += sql(r.get::<_, i64>(2))?;
            if sum > budget && !out.is_empty() {
                break;
            }
            out.push((
                sql(r.get(0))?,
                sql(hash_col(r, 1))?.unwrap_or(Hash([0; 32])),
                sql(r.get(2))?,
                sql(r.get(3))?,
            ));
        }
        out
    };
    app.progress(|p| {
        let bytes = some.iter().map(|s| s.2 as u64).sum();
        *p = Progress {
            doing: "checking",
            total_files: some.len() as u64,
            total_bytes: bytes,
            ..Progress::default()
        }
    });
    let (damaged, bytes, files) = (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
    for some in some.chunks(200) {
        app.halt()?;
        let done = spread(some, workers(app, place), |s| {
            app.halt()?;
            let good = restore::read_back(place, &s.3, &s.1, &mut io::sink())?;
            app.progress(|p| (p.files, p.bytes) = (p.files + 1, p.bytes + s.2 as u64));
            Ok((&s.0, good, s.2 as u64))
        });
        sql(c.execute_batch("BEGIN"))?;
        for d in done.into_iter().collect::<io::Result<Vec<_>>>()? {
            files.fetch_add(1, Ordering::Relaxed);
            bytes.fetch_add(d.2, Ordering::Relaxed);
            if d.1 {
                sql(c.execute("UPDATE file SET read_at=?2 WHERE path=?1", params![d.0, time::now_ms()]))?;
            } else {
                // Not on the list any more, so the next backup copies it again.
                damaged.fetch_add(1, Ordering::Relaxed);
                sql(c.execute("DELETE FROM file WHERE path=?1", [d.0]))?;
            }
        }
        sql(c.execute_batch("COMMIT"))?;
    }
    Ok(Check {
        at: time::now_ms(),
        files: files.into_inner(),
        bytes: bytes.into_inner(),
        damaged: damaged.into_inner(),
    })
}

fn count(n: u64) -> String {
    format!("{n} file{}", if n == 1 { "" } else { "s" })
}

/// One backup and its check, with what is written down about them.
fn round(app: &Arc<App>, plan: &Plan) -> Result<()> {
    let old = app.db.read(report)?;
    let started = time::now_ms();
    let words = plan.target.words();
    let (mut new, place) = match back_up(app, plan) {
        Ok((r, place)) => (Report { tried_at: Some(started), check: old.check.clone(), ..r }, place),
        Err(_) if app.halt().is_err() => return Ok(()),
        Err(e) => {
            let new = Report { tried_at: Some(started), error: Some(sentence(&e)), ..old.clone() };
            app.db.write(Actor::none(), |tx| {
                set_report(tx.c, &new)?;
                // It is tried again every hour, and said again only when something changes.
                if new.error == old.error {
                    return Ok(());
                }
                let msg = format!("The backup to {words} did not finish: {}", sentence(&e));
                tx.event(
                    Event::new("server.backup", msg)
                        .result("failed")
                        .data(json!({"target": words, "detail": e.to_string()})),
                )
            })?;
            return Ok(());
        }
    };
    app.db.write(Actor::none(), |tx| {
        set_report(tx.c, &new)?;
        let left = if new.left_out == 0 { String::new() } else { format!(". {} could not be copied yet", count(new.left_out)) };
        let msg = format!("Backed up to {words}: {} copied, {} there now{left}", count(new.copied), count(new.files));
        tx.event(Event::new("server.backup", msg).data(json!({
            "target": words, "copied": new.copied, "files": new.files, "bytes": new.bytes, "left_out": new.left_out,
            "ms": time::now_ms() - started,
        })))
    })?;
    let every = if plan.target.is_cloud() { 7 * DAY } else { DAY / 2 };
    if new.check.as_ref().is_some_and(|c| c.damaged == 0 && started - c.at < every) {
        return Ok(());
    }
    let done = check(app, plan, &place);
    if app.halt().is_err() {
        return Ok(());
    }
    app.db.write(Actor::none(), |tx| {
        let e = match &done {
            Ok(c) => {
                new.check = Some(c.clone());
                let msg = if c.damaged == 0 {
                    format!(
                        "Read the database and {} back from the backup, and all of it was good",
                        count(c.files)
                    )
                } else {
                    format!("{} of {} read back from the backup were damaged", c.damaged, count(c.files))
                };
                Event::new("server.backup_checked", msg)
                    .result(if c.damaged == 0 { "ok" } else { "failed" })
                    .data(json!({"files": c.files, "bytes": c.bytes, "damaged": c.damaged}))
            }
            Err(e) => {
                new.error = Some(format!("It could not be read back: {}", sentence(e)));
                Event::new(
                    "server.backup_checked",
                    format!("The backup could not be read back: {}", sentence(e)),
                )
                .result("failed")
                .data(json!({"detail": e.to_string()}))
            }
        };
        set_report(tx.c, &new)?;
        tx.event(e)
    })?;
    Ok(())
}

/// Whether it is time. Nightly means once a day, in the small hours where the clock allows it.
fn due(plan: &Plan, r: &Report, now: i64) -> bool {
    let since = |t: Option<i64>| t.map_or(i64::MAX, |t| now - t);
    if r.error.is_some() || since(r.finished_at) > DAY + 6 * 3_600_000 {
        return since(r.tried_at.filter(|t| *t >= plan.since)) > 3_600_000;
    }
    since(r.finished_at) > DAY / 2 && now / 3_600_000 % 24 == 3
}

/// The thread that makes backups, and brings files back after a restore.
pub fn run(app: &Arc<App>) {
    while !app.stopping.load(Ordering::Relaxed) {
        nap(app, Duration::from_millis(1000));
        if app.open_setup() || app.stopping.load(Ordering::Relaxed) {
            continue;
        }
        app.backup.cancel.store(false, Ordering::Relaxed);
        let step = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
            let (plan, report, job) = app.db.read(|c| Ok((plan(c)?, report(c)?, job(c)?)))?;
            if let Some(job) = job {
                // Nothing is backed up before everything is back.
                return restore::bring_back(app, &job);
            }
            let Some(plan) = plan else { return Ok(()) };
            let asked = app.backup.asked.swap(false, Ordering::Relaxed);
            if asked || due(&plan, &report, time::now_ms()) { round(app, &plan) } else { Ok(()) }
        }));
        *lock(&app.backup.progress) = None;
        let e = match step {
            Ok(Ok(())) => continue,
            Ok(Err(e)) => e,
            Err(_) => ApiError::new(crate::error::Code::Internal, "A check inside the backup failed"),
        };
        app.internal(&Actor::none(), &e);
        nap(app, Duration::from_secs(600));
    }
}
