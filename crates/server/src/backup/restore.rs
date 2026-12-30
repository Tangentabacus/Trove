//! Bringing a server back from its backup (docs/storage.md §8).
//!
//! First the database: it is put in place of the one there is, and the server starts again with it. Then the
//! files, folder by folder. A folder counts as missing until everything is there, so an unfinished restore
//! never looks like deletions.

use super::{
    Mark, Plan, functions, list_dirs, open_places,
    place::{Place, Verified, failed},
    tops,
};
use crate::{
    app::App,
    db::{Db, Tx, meta, set_meta},
    error::{ApiError, Result},
    event::{Actor, Event},
    index::hash_col,
    library,
    libstate::LibState,
    shelf::version_path,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
use trove_core::{hash::Hash, proto::Kind, time::now_ms};
use trove_engine::{
    fs::{Fs, STAGING, Stat, VERSIONS, join},
    realfs::RealFs,
    state::{Base, State},
};

fn sql<T>(r: rusqlite::Result<T>) -> io::Result<T> {
    r.map_err(|e| failed(format!("The database in the backup cannot be used: {e}")))
}

/// Copies one file of the backup, if it is the one that is meant.
pub fn read_back(place: &Place, at: &str, hash: &Hash, to: &mut dyn Write) -> io::Result<bool> {
    let from = match (place.get(at), place) {
        (Ok(Some(f)), _) => f,
        (Ok(None), _) => return Ok(false),
        // What a disk cannot read is lost. A storage that does not answer may do so later.
        (Err(_), Place::Dir(root)) if root.is_dir() => return Ok(false),
        (Err(e), _) => return Err(e),
    };
    let mut from = Verified::new(from, *hash);
    let mut buf = vec![0; 1 << 20];
    loop {
        match io::Read::read(&mut from, &mut buf) {
            Ok(0) => return Ok(true),
            Ok(n) => to.write_all(&buf[..n])?,
            Err(e) if e.kind() == io::ErrorKind::InvalidData => return Ok(false),
            Err(_) if matches!(place, Place::Dir(root) if root.is_dir()) => return Ok(false),
            Err(e) => return Err(e),
        }
    }
}

/// The two databases of a backup, fetched and found to be sound.
pub struct Kit {
    pub dir: PathBuf,
    /// The server's database, with the list of places attached as `b`.
    c: Connection,
}

impl Drop for Kit {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Kit {
    pub fn fetch(place: &Place, dir: &Path) -> io::Result<Kit> {
        let _ = fs::remove_dir_all(dir);
        fs::create_dir_all(dir)?;
        let (main, places) = (dir.join("trove.db"), dir.join("places.db"));
        let none = || failed("There is no finished backup there");
        if !(super::fetch(place, "Server/trove.db", &main)? && super::fetch(place, super::PLACES, &places)?) {
            return Err(none());
        }
        drop(open_places(&places).map_err(|e| failed(e.message))?);
        let c = sql(Connection::open(&main))?;
        let kit = Kit { dir: dir.into(), c };
        sql(kit.c.execute_batch("PRAGMA temp_store=MEMORY"))?;
        functions(&kit.c).map_err(|e| failed(e.message))?;
        sql(kit.c.execute("ATTACH ?1 AS b", [places.display().to_string()]))?;
        for db in ["main", "b"] {
            let ok: String = sql(kit.c.query_row(&format!("PRAGMA {db}.quick_check(1)"), [], |r| r.get(0)))?;
            if ok != "ok" {
                return Err(failed(format!("The database in the backup is damaged: {ok}")));
            }
        }
        Ok(kit)
    }

    /// Files of the server that the backup has nothing of. Only those that no backup could read so far.
    fn lacking(&self) -> io::Result<u64> {
        sql(self.c.query_row(
            "SELECT count(*) FROM entry e JOIN folder f USING (folder_id)
             WHERE f.removed_at IS NULL AND e.type='file' AND e.deleted_at IS NULL
             AND NOT EXISTS (SELECT 1 FROM b.file x WHERE x.hash=e.content_hash)",
            [],
            |r| Ok(r.get::<_, i64>(0)? as u64),
        ))
    }

    /// Fails if the backup knows of fewer files than its database.
    pub fn complete(&self) -> io::Result<()> {
        let all: i64 = sql(self.c.query_row(
            "SELECT count(*) FROM entry e JOIN folder f USING (folder_id)
             WHERE f.removed_at IS NULL AND e.type='file' AND e.deleted_at IS NULL",
            [],
            |r| r.get(0),
        ))?;
        if all > 0 && self.lacking()? == all as u64 {
            return Err(failed("The backup has the list of the files and none of the files themselves"));
        }
        Ok(())
    }

    /// The folders in it, with how much is in them.
    pub fn folders(&self) -> io::Result<Vec<(String, i64, i64)>> {
        let mut q = sql(self.c.prepare(
            "SELECT f.name, count(e.entry_id), ifnull(sum(e.size),0) FROM folder f
             LEFT JOIN entry e ON e.folder_id=f.folder_id AND e.type='file' AND e.deleted_at IS NULL
             WHERE f.removed_at IS NULL GROUP BY f.folder_id ORDER BY f.name",
        ))?;
        sql(sql(q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))))?.collect())
    }
}

/// What is left to do after the database was put in place, in `meta` as `restore`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Job {
    pub plan: Plan,
    /// Folders whose files are not there yet.
    pub folders: Vec<String>,
    #[serde(default)]
    pub tried_at: Option<i64>,
    #[serde(default)]
    pub error: Option<String>,
}

pub fn job(c: &Connection) -> Result<Option<Job>> {
    Ok(meta(c, "restore")?.and_then(|v| serde_json::from_str(&v).ok()))
}
fn set_job(c: &Connection, j: Option<&Job>) -> Result<()> {
    match j {
        Some(j) => set_meta(c, "restore", &serde_json::to_string(j)?),
        None => {
            c.execute("DELETE FROM meta WHERE name='restore'", [])?;
            Ok(())
        }
    }
}

fn waiting(data: &Path) -> PathBuf {
    data.join("restore")
}

/// Fetches what the next start needs. Nothing of the running server changes.
pub fn stage(data: &Path, place: &Place, mark: &Mark, plan: &Plan, secret: &str) -> io::Result<()> {
    let to = waiting(data);
    let kit = Kit::fetch(place, &data.join("backup/check"))?;
    let _ = fs::remove_dir_all(&to);
    fs::create_dir_all(to.join("tls"))?;
    let id: String = sql(kit.c.query_row("SELECT value FROM meta WHERE name='server_id'", [], |r| r.get(0)))?;
    if id != mark.server_id {
        return Err(failed("The parts of this backup do not belong together"));
    }
    sql(kit.c.execute_batch("DETACH b"))?;
    fs::rename(kit.dir.join("trove.db"), to.join("trove.db"))?;
    for f in ["cert.pem", "key.pem"] {
        super::fetch(place, &format!("Server/tls/{f}"), &to.join("tls").join(f))?;
    }
    fs::write(to.join("login"), secret)?;
    // Written last: only with it does the next start use the rest.
    let text = serde_json::to_string(plan).map_err(io::Error::other)?;
    let mut f = fs::File::create(to.join("ready.tmp"))?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    fs::rename(to.join("ready.tmp"), to.join("ready"))?;
    fs::File::open(&to)?.sync_all()
}

/// Puts a database in the place of the one that is there, which is kept.
pub fn swap(data: &Path, new: &Path) -> io::Result<()> {
    let to = data.join("trove.db");
    if to.exists() {
        // Kept, in case this was a mistake.
        let _ = fs::rename(&to, data.join("trove.db.before-restore"));
    }
    for tail in ["-wal", "-shm"] {
        let _ = fs::remove_file(data.join(format!("trove.db{tail}")));
        let _ = fs::remove_file(data.join(format!("trove.db.new{tail}")));
    }
    fs::rename(new, &to)
}

/// At the start of the server: uses what `stage` has fetched, if anything.
pub fn adopt(data: &Path) -> Result<()> {
    let from = waiting(data);
    let Ok(text) = fs::read_to_string(from.join("ready")) else {
        let _ = fs::remove_dir_all(&from);
        return Ok(());
    };
    let plan: Plan = serde_json::from_str(&text)?;
    // Every step can be repeated, if this is interrupted.
    if from.join("trove.db").exists() {
        swap(data, &from.join("trove.db"))?;
    }
    fs::create_dir_all(data.join("tls"))?;
    for f in ["cert.pem", "key.pem"] {
        if from.join("tls").join(f).exists() {
            fs::rename(from.join("tls").join(f), data.join("tls").join(f))?;
        }
    }
    super::set_secret(data, &fs::read_to_string(from.join("login"))?)?;
    let db = Db::open(&data.join("trove.db"), 1)?;
    db.write(Actor::none(), |tx| {
        let rows: Vec<(String, String, String)> =
            tx.c.prepare("SELECT folder_id, name, directory FROM folder WHERE removed_at IS NULL")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<_>>()?;
        let mut folders = Vec::new();
        for (id, name, dir) in rows {
            if library::owner(Path::new(&dir)).as_deref() == Some(&id) {
                continue;
            }
            // Another machine may not have the place where the folder used to be.
            if !Path::new(&dir).parent().is_some_and(writable) {
                let new = free_dir(tx.c, data, &name)?;
                tx.c.execute("UPDATE folder SET directory=?2 WHERE folder_id=?1", params![id, new])?;
            }
            folders.push(id);
        }
        let roots: Vec<PathBuf> = meta(tx.c, "library_roots")?
            .and_then(|v| serde_json::from_str::<Vec<PathBuf>>(&v).ok())
            .unwrap_or_default()
            .into_iter()
            .filter(|r| writable(r))
            .collect();
        set_meta(tx.c, "library_roots", &serde_json::to_string(&roots)?)?;
        set_meta(tx.c, "backup", &serde_json::to_string(&plan)?)?;
        set_job(tx.c, Some(&Job { plan: plan.clone(), folders, tried_at: None, error: None }))?;
        set_meta(tx.c, "restored_at", &now_ms().to_string())?;
        tx.event(
            Event::new(
                "server.restored",
                format!("The database was brought back from {}", plan.target.words()),
            )
            .data(json!({"target": plan.target.words()})),
        )
    })?;
    drop(db);
    fs::remove_dir_all(from)?;
    Ok(())
}

fn writable(dir: &Path) -> bool {
    let probe = dir.join(".trove-probe");
    let ok = dir.is_dir() && fs::write(&probe, "").is_ok();
    let _ = fs::remove_file(probe);
    ok
}

/// A directory in Trove's own place that no folder has.
fn free_dir(c: &Connection, data: &Path, name: &str) -> Result<String> {
    let base = trove_core::name::tidy(&name.replace('/', "-"));
    let own = fs::canonicalize(data)?.join("files");
    for n in 1.. {
        let dir = own.join(if n == 1 { base.clone() } else { format!("{base} {n}") });
        let text = dir.to_str().ok_or_else(|| ApiError::invalid("The data path is not valid Unicode"))?;
        let used: bool =
            c.query_row("SELECT EXISTS (SELECT 1 FROM folder WHERE directory=?1)", [text], |r| r.get(0))?;
        if !used && !dir.exists() {
            return Ok(text.into());
        }
    }
    unreachable!()
}

/// Copies the files of every folder that is waiting for them. Goes on where it stopped.
pub fn bring_back(app: &App, job: &Job) -> Result<()> {
    if job.error.is_some()
        && job.tried_at.is_some_and(|t| now_ms() - t < 60_000)
        && !app.backup.asked.swap(false, Ordering::Relaxed)
    {
        return Ok(());
    }
    let mut job = job.clone();
    while let Some(id) = job.folders.first().cloned() {
        match fill(app, &job.plan, &id) {
            Ok(()) => {
                job.folders.remove(0);
                job.error = None;
            }
            Err(_) if app.halt().is_err() => return Ok(()),
            Err(e) => {
                eprintln!("error: cannot bring files back: {}", e.message);
                job.error = Some(e.message);
                job.tried_at = Some(now_ms());
            }
        }
        app.db.write(Actor::none(), |tx| set_job(tx.c, Some(&job)))?;
        if job.error.is_some() {
            return Ok(());
        }
    }
    app.db.write(Actor::none(), |tx| set_job(tx.c, None))?;
    // The computers may have brought news in the meantime.
    app.backup.asked.store(true, Ordering::Relaxed);
    Ok(())
}

struct Want {
    id: String,
    path: String,
    parent: Option<String>,
    name: String,
    hash: Option<Hash>,
    size: u64,
    mtime: i64,
    /// Where the content is in the backup.
    at: Vec<String>,
    /// Where an earlier content of the same file is.
    old: Option<(String, Hash)>,
}

enum Back {
    There(Stat),
    /// Only an earlier content was to be had.
    Earlier,
    Lost,
}

fn fill(app: &App, plan: &Plan, id: &str) -> Result<()> {
    let folder = app.db.read(|c| crate::index::folder(c, id))?;
    let Some(folder) = folder else { return Ok(()) };
    let dir = PathBuf::from(&folder.directory);
    if library::owner(&dir).is_some() {
        return Ok(());
    }
    let place = super::open(app, plan)?;
    fs::create_dir_all(dir.join(STAGING))?;
    fs::create_dir_all(dir.join(VERSIONS))?;
    let real = RealFs::open(&dir)?;
    let list = app.data.join("backup/places.restore.db");
    if !super::fetch(&place, super::PLACES, &list)? {
        return Err(ApiError::new(crate::error::Code::Internal, "There is no finished backup there"));
    }
    let b = open_places(&list)?;
    let top =
        app.db.read(|c| tops(c, "main"))?.into_iter().find(|t| t.0 == id).map(|t| t.1).unwrap_or_default();

    // Nothing here is what the database remembers.
    app.db.write(Actor::none(), |tx| {
        for t in ["library", "block", "upload"] {
            tx.c.execute(&format!("DELETE FROM {t} WHERE folder_id=?1"), [id])?;
        }
        Ok(())
    })?;
    let (files, bytes) = app.db.read(|c| {
        Ok(c.query_row(
            "SELECT count(*), ifnull(sum(size),0) FROM entry WHERE folder_id=?1 AND type='file' AND deleted_at IS NULL",
            [id],
            |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
        )?)
    })?;
    app.progress(|p| {
        *p = super::Progress {
            doing: "restoring",
            total_files: files,
            total_bytes: bytes,
            ..Default::default()
        }
    });

    // The tree is listed beside the database, which goes on changing.
    let tree = Connection::open_in_memory()?;
    tree.execute_batch("CREATE TABLE dir (id TEXT PRIMARY KEY, path TEXT NOT NULL) WITHOUT ROWID")?;
    tree.execute("ATTACH ?1 AS live", [app.db.path.display().to_string()])?;
    tree.busy_timeout(std::time::Duration::from_secs(30))?;
    list_dirs(&tree, "dir", "live", id, "")?;

    let dirs: Vec<Want> = tree
        .prepare("SELECT d.id, d.path, e.parent_id, e.name FROM dir d JOIN live.entry e ON e.entry_id=d.id ORDER BY d.path")?
        .query_map([], |r| {
            Ok(Want { id: r.get(0)?, path: r.get(1)?, parent: r.get(2)?, name: r.get(3)?, hash: None, size: 0, mtime: 0, at: vec![], old: None })
        })?
        .collect::<rusqlite::Result<_>>()?;
    for some in dirs.chunks(500) {
        app.halt()?;
        let mut bases = Vec::new();
        for d in some {
            match real.mkdir(&d.path) {
                Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e.into()),
                _ => {}
            }
            if let Some(m) = real.stat(&d.path)? {
                bases.push(base(d, Stat { file_id: m.stat.file_id, ..Stat::default() }));
            }
        }
        put(app, id, bases)?;
    }

    let workers = super::workers(app, &place);
    let (mut last, mut lost, mut back, mut earlier) = (String::new(), Vec::new(), 0u64, 0u64);
    loop {
        app.halt()?;
        let some = files_after(&tree, &b, id, &top, &last)?;
        let Some(l) = some.last() else { break };
        last = l.id.clone();
        let done = super::spread(&some, workers, |w| (w, one(app, &place, &real, w)));
        let mut bases = Vec::new();
        for (w, r) in done {
            match r? {
                Back::There(stat) => {
                    back += 1;
                    bases.push(base(w, stat));
                }
                Back::Earlier => {
                    earlier += 1;
                    lost.push(w.id.clone());
                }
                Back::Lost => lost.push(w.id.clone()),
            }
        }
        put(app, id, bases)?;
    }
    drop(tree);
    let missing = lost.len() as u64 - earlier;
    app.db.write(Actor::none(), |tx| {
        forget(tx, id, &real, &lost)?;
        let n = |n: u64| format!("{n} file{}", if n == 1 { "" } else { "s" });
        let mut msg = format!("{} of {} came back from the backup", n(back + earlier), folder.name);
        if missing > 0 {
            msg += &format!(
                ". {} not in it, and come back from a computer that has them",
                if missing == 1 { "1 file was".into() } else { format!("{missing} files were") }
            );
        }
        let data = json!({"files": back, "earlier": earlier, "missing": missing, "directory": dir});
        tx.event(Event::new("server.restored", msg).folder(id, &folder.name).data(data))
    })?;
    let _ = fs::remove_file(&list);
    // From here on the folder counts as being there.
    library::prepare(&dir, id)?;
    Ok(())
}

fn base(w: &Want, stat: Stat) -> Base {
    Base {
        id: w.id.clone(),
        parent: w.parent.clone(),
        name: w.name.clone(),
        kind: if w.hash.is_some() { Kind::File } else { Kind::Dir },
        content: w.hash,
        stat,
    }
}

fn put(app: &App, folder: &str, bases: Vec<Base>) -> Result<()> {
    app.db.write(Actor::none(), |tx| {
        let mut st = LibState { c: tx.c, folder };
        for b in bases {
            st.put_base(b)?;
        }
        Ok(())
    })?;
    Ok(())
}

/// The next files of a folder, with where to find them in the backup.
fn files_after(tree: &Connection, b: &Connection, folder: &str, top: &str, last: &str) -> Result<Vec<Want>> {
    let mut out: Vec<Want> = tree
        .prepare_cached(
            "SELECT e.entry_id, CASE WHEN e.parent_id IS NULL THEN e.name ELSE d.path || '/' || e.name END, e.parent_id, e.name,
               e.content_hash, ifnull(e.size,0), ifnull(e.mtime,0)
             FROM live.entry e LEFT JOIN dir d ON d.id=e.parent_id
             WHERE e.folder_id=?1 AND e.entry_id>?2 AND e.type='file' AND e.deleted_at IS NULL
               AND (e.parent_id IS NULL OR d.id IS NOT NULL) ORDER BY e.entry_id LIMIT 200",
        )?
        .query_map([folder, last], |r| {
            Ok(Want {
                id: r.get(0)?,
                path: r.get(1)?,
                parent: r.get(2)?,
                name: r.get(3)?,
                hash: hash_col(r, 4)?,
                size: r.get::<_, i64>(5)? as u64,
                mtime: r.get(6)?,
                at: vec![],
                old: None,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut at = b.prepare_cached(
        "SELECT at FROM file WHERE hash=?1 UNION SELECT at FROM moved WHERE hash=?1 LIMIT 50",
    )?;
    let mut old = b.prepare_cached("SELECT at, hash FROM file WHERE path=?1")?;
    for w in &mut out {
        let hash = w.hash.unwrap_or(Hash([0; 32]));
        w.at = at.query_map([hash.as_bytes()], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        w.old = old
            .query_row([format!("{top}/{}", w.path)], |r| {
                Ok((r.get(0)?, hash_col(r, 1)?.unwrap_or(Hash([0; 32]))))
            })
            .optional()?;
    }
    Ok(out)
}

fn one(app: &App, place: &Place, real: &RealFs, w: &Want) -> Result<Back> {
    static N: AtomicU64 = AtomicU64::new(0);
    app.halt()?;
    let hash = w.hash.unwrap_or(Hash([0; 32]));
    let same = |m: &Stat| m.size == w.size && m.mtime_ns.div_euclid(1_000_000) == w.mtime;
    let done = |b: Back| {
        app.progress(|p| (p.files, p.bytes) = (p.files + 1, p.bytes + w.size));
        Ok(b)
    };
    if let Some(m) = real.stat(&w.path)? {
        // From a restore that was interrupted. Anything else stays, and is found when the folder starts.
        return done(if same(&m.stat) { Back::There(m.stat) } else { Back::Earlier });
    }
    let tmp = join(STAGING, &format!("restore-{}", N.fetch_add(1, Ordering::Relaxed)));
    let _ = real.remove(&tmp);
    let (up, _) = trove_engine::fs::split(&w.path);
    let bring = |at: &str, hash: &Hash, mtime: i64| -> Result<bool> {
        let mut f = real.open_write(&tmp)?;
        f.set_len(0)?;
        if !read_back(place, at, hash, &mut f)? {
            return Ok(false);
        }
        drop(f);
        real.prepare(&tmp, mtime, up, None)?;
        real.open_file(&tmp)?.sync_all()?;
        real.rename(&tmp, &w.path)?;
        Ok(true)
    };
    for at in &w.at {
        if bring(at, &hash, w.mtime)? {
            let m = real
                .stat(&w.path)?
                .ok_or_else(|| ApiError::invalid("A file that was just written is gone"))?;
            return done(Back::There(m.stat));
        }
    }
    // Better an earlier content than none. It counts as a file that somebody put there.
    if let Some((at, hash)) = w.old.as_ref().filter(|o| Some(o.1) != w.hash)
        && bring(at, hash, w.mtime - 1000)?
    {
        return done(Back::Earlier);
    }
    let _ = real.remove(&tmp);
    done(Back::Lost)
}

/// Makes the index forget files that did not come back, and starts every device over. A device that has such
/// a file then sends it, because the server has never heard of it. If the index kept the entry, the file
/// would in the end count as deleted, on the devices too.
fn forget(tx: &mut Tx, folder: &str, real: &RealFs, lost: &[String]) -> Result<()> {
    let versions: Vec<String> =
        tx.c.prepare("SELECT version_id FROM version v JOIN entry e USING (entry_id) WHERE e.folder_id=?1")?
            .query_map([folder], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
    for v in versions {
        if real.stat(&version_path(&v))?.is_none() {
            tx.c.prepare_cached("DELETE FROM version WHERE version_id=?1")?.execute([v])?;
        }
    }
    for id in lost {
        for t in ["version", "library", "share", "entry"] {
            tx.c.prepare_cached(&format!("DELETE FROM {t} WHERE entry_id=?1"))?.execute([id])?;
        }
    }
    tx.c.execute("UPDATE change SET tag=randomblob(4) WHERE folder_id=?1", [folder])?;
    Ok(())
}
