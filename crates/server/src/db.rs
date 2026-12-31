//! The database (docs/storage.md §7): one writer, several readers.

use crate::{
    error::Result,
    event::{Actor, Event},
    meter::Meter,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, functions::FunctionFlags, params};
use std::{
    cell::Cell,
    collections::{BTreeSet, HashSet},
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
    time::Instant,
};
use trove_core::{id, time::now_ms};

pub const SCHEMA: &str = include_str!("../../../docs/schema.sql");
pub const SCHEMA_VERSION: i64 = 1;
pub const SERVER_KEY: &str = "key_server";
pub const LIBRARY_DEVICE: &str = "dev_library";

pub struct Db {
    writer: Mutex<Connection>,
    readers: Vec<Mutex<Connection>>,
    pub path: PathBuf,
    pub meter: Meter,
}

/// What has to happen after a transaction commits.
#[derive(Default, Debug)]
pub struct Effects {
    /// Folders with news, for `stream_heads`.
    pub heads: BTreeSet<String>,
    /// Changed entries by folder, for the library.
    pub changed: Vec<(String, String)>,
    /// Versions whose files can go, by folder.
    pub purged: Vec<(String, String)>,
    pub revoked_devices: HashSet<String>,
    /// Keys whose folders or roles changed.
    pub access: HashSet<String>,
    /// Keys whose app settings changed.
    pub settings: HashSet<String>,
    /// Folders added, removed or renamed.
    pub folders: bool,
    pub config: bool,
    /// Where alerts go.
    pub alerts: bool,
}

/// A write transaction and who is behind it.
pub struct Tx<'a> {
    pub c: &'a Connection,
    pub now: i64,
    pub who: Actor,
    pub fx: Effects,
    /// Whether an event of its own was logged, so that `api.called` is not needed.
    pub logged: bool,
}

impl Tx<'_> {
    pub fn event(&mut self, e: Event) -> Result<()> {
        self.logged = true;
        e.insert(self.c, self.now, &self.who)
    }
}

fn setup(c: &Connection) -> Result<()> {
    c.busy_timeout(std::time::Duration::from_secs(30))?;
    c.execute_batch("PRAGMA foreign_keys=ON; PRAGMA temp_store=MEMORY;")?;
    c.set_prepared_statement_cache_capacity(200);
    c.create_scalar_function(
        "name_key",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |x| Ok(trove_core::name::key(&x.get::<String>(0)?)),
    )?;
    Ok(())
}

pub fn create(c: &Connection, now: i64) -> Result<()> {
    c.execute_batch(SCHEMA)?;
    c.execute(
        "INSERT INTO meta VALUES ('schema_version', ?1), ('server_id', ?2)",
        params![SCHEMA_VERSION.to_string(), id::new("srv_", now)],
    )?;
    c.execute(
        "INSERT INTO key (key_id, label, created_at) VALUES (?1, 'Server', ?2)",
        params![SERVER_KEY, now],
    )?;
    c.execute(
        "INSERT INTO device (device_id, key_id, kind, name, created_at) VALUES (?1, ?2, 'library', 'Server disk', ?3)",
        params![LIBRARY_DEVICE, SERVER_KEY, now],
    )?;
    Ok(())
}

/// A connection for reading, until it is dropped.
pub struct Reader<'a> {
    c: MutexGuard<'a, Connection>,
    _once: Once,
}
impl std::ops::Deref for Reader<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        &self.c
    }
}

thread_local!(static HOLDS: Cell<bool> = const { Cell::new(false) });

/// A thread that holds one connection must not wait for another. Enough of them at the same time would wait
/// for each other for ever. That is rare enough to pass every test, so tests look for the cause instead.
struct Once;
impl Once {
    fn new() -> Once {
        if cfg!(debug_assertions) {
            assert!(!HOLDS.replace(true), "this thread already holds a database connection");
        }
        Once
    }
}
impl Drop for Once {
    fn drop(&mut self) {
        HOLDS.set(false);
    }
}

/// Lets nobody but Trove's own user read a file or directory: the database holds the list of all files, and the
/// password of the mail account that sends alerts. Some network shares have no permissions, so this may fail.
pub fn private(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(m) = std::fs::metadata(path) {
        let mode = if m.is_dir() { 0o700 } else { 0o600 };
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
    }
}

/// Makes a directory that only Trove's own user can look into.
pub fn private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    private(path);
    Ok(())
}

impl Db {
    pub fn open(path: &Path, readers: usize) -> Result<Db> {
        let w = Connection::open(path)?;
        // Before the first write, because SQLite gives its other files the same permissions.
        for tail in ["", "-wal", "-shm", ".before-restore"] {
            private(Path::new(&format!("{}{tail}", path.display())));
        }
        w.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;")?;
        setup(&w)?;
        let has: Option<String> =
            w.query_row("SELECT name FROM sqlite_master WHERE name='meta'", [], |r| r.get(0)).optional()?;
        if has.is_none() {
            w.execute_batch("BEGIN IMMEDIATE")?;
            create(&w, now_ms())?;
            w.execute_batch("COMMIT")?;
        }
        let v: i64 = meta(&w, "schema_version")?.and_then(|v| v.parse().ok()).unwrap_or(0);
        if v > SCHEMA_VERSION {
            return Err(crate::error::ApiError::new(
                crate::error::Code::Internal,
                format!(
                    "This database was written by a newer Trove (version {v} of the format). Update the server."
                ),
            ));
        }
        // Tables that came later.
        for t in SCHEMA.split("CREATE TABLE IF NOT EXISTS ").skip(1) {
            let (t, _) = t.split_once(") WITHOUT").expect("later tables are WITHOUT ROWID");
            w.execute_batch(&format!("CREATE TABLE IF NOT EXISTS {t}) WITHOUT ROWID;"))?;
        }
        let mut pool = Vec::new();
        for _ in 0..readers.max(1) {
            let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
            let r = Connection::open_with_flags(path, flags)?;
            setup(&r)?;
            pool.push(Mutex::new(r));
        }
        Ok(Db { writer: Mutex::new(w), readers: pool, path: path.into(), meter: Meter::default() })
    }

    /// Sets the page cache of every connection, in KiB.
    pub fn tune(&self, kib: i64) -> Result<()> {
        for c in std::iter::once(&self.writer).chain(&self.readers) {
            let c = c.lock().unwrap_or_else(|e| e.into_inner());
            c.execute_batch(&format!("PRAGMA cache_size=-{kib}"))?;
        }
        Ok(())
    }

    /// Everything on one connection, for tests.
    pub fn in_memory(now: i64) -> Result<Db> {
        let w = Connection::open_in_memory()?;
        setup(&w)?;
        create(&w, now)?;
        Ok(Db { writer: Mutex::new(w), readers: vec![], path: PathBuf::new(), meter: Meter::default() })
    }

    /// Any free reader. None of them ever sees half a transaction.
    pub fn reader(&self) -> Reader<'_> {
        let once = Once::new();
        let free = self.readers.iter().find_map(|r| r.try_lock().ok());
        let c = free.unwrap_or_else(|| {
            let n = self.readers.len();
            let m = if n == 0 { &self.writer } else { &self.readers[now_ms() as usize % n] };
            m.lock().unwrap_or_else(|e| e.into_inner())
        });
        Reader { c, _once: once }
    }

    pub fn read<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        f(&self.reader())
    }

    /// Runs `f` in one transaction. Nothing it did remains if it fails.
    pub fn write<T>(&self, who: Actor, f: impl FnOnce(&mut Tx) -> Result<T>) -> Result<(T, Effects)> {
        self.write_at(now_ms(), who, f)
    }

    pub fn write_at<T>(
        &self,
        now: i64,
        who: Actor,
        f: impl FnOnce(&mut Tx) -> Result<T>,
    ) -> Result<(T, Effects)> {
        let _once = Once::new();
        let mut c = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let started = Instant::now();
        // Rolls back when dropped, also if `f` panics.
        let t = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut tx = Tx { c: &t, now, who, fx: Effects::default(), logged: false };
        let v = f(&mut tx)?;
        let (fx, who) = (tx.fx, tx.who.key_id);
        t.commit()?;
        self.meter.wrote(who.as_deref(), started.elapsed(), fx.changed.len());
        Ok((v, fx))
    }

    /// Outside a transaction, for `VACUUM INTO`.
    pub fn raw<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let _once = Once::new();
        f(&self.writer.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

pub fn meta(c: &Connection, name: &str) -> Result<Option<String>> {
    Ok(c.query_row("SELECT value FROM meta WHERE name=?1", [name], |r| r.get(0)).optional()?)
}

pub fn set_meta(c: &Connection, name: &str, value: &str) -> Result<()> {
    c.execute("INSERT INTO meta VALUES (?1, ?2) ON CONFLICT DO UPDATE SET value=?2", [name, value])?;
    Ok(())
}
