//! What every part of the server shares.

use crate::{
    alerts::Alerts,
    auth::{Limiter, Seen},
    away::Away,
    config::Config,
    db::{Db, Effects},
    error::{ApiError, Code, Result},
    event::{Actor, Event},
    library::{FolderHandle, Msg},
    machine::Machine,
    tls::Tls,
};
use serde_json::json;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard, RwLock,
        atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
        mpsc,
    },
};
use tokio::sync::{Semaphore, broadcast};
use trove_core::{hash::Hash, time::now_ms};

/// Something open streams have to hear about.
#[derive(Clone, Debug)]
pub enum Hint {
    Head(String),
    Wanted(String),
    /// A key's roles or folders changed, or a device or key ended.
    Access,
    /// A key's app settings changed.
    Settings(String),
    /// The address for computers away from home is another one.
    Away,
    Shutdown,
}

/// A one-time code that lives in memory only.
#[derive(Clone)]
pub struct Handoff {
    pub key_id: String,
    pub device_id: Option<String>,
    pub kind: &'static str,
    pub expires: i64,
}

#[derive(Clone)]
pub struct Link {
    pub device_id: String,
    pub actor: Actor,
    pub folder: String,
    /// The share it was made through, whose limits still hold when it is opened.
    pub share: Option<String>,
    pub entry: String,
    /// More entries, to be sent together with the first as one zip.
    pub also: Vec<String>,
    pub version: Option<String>,
    pub inline: bool,
    pub expires: i64,
}

/// Log entries that need no transaction of their own.
pub enum Later {
    Event(i64, Actor, Box<Event>),
    Seen(Seen),
    /// Entries, files and bytes sent to a device by sync.
    Pulled {
        actor: Actor,
        folder: String,
        entries: u64,
        files: u64,
        bytes: u64,
        cursor: Option<String>,
    },
    Flush(mpsc::Sender<()>),
}

pub struct App {
    pub db: Db,
    pub data: PathBuf,
    pub machine: Machine,
    config: RwLock<Arc<Config>>,
    pub tls: Option<Tls>,
    pub port: u16,
    pub started: i64,
    pub folders: RwLock<HashMap<String, Arc<FolderHandle>>>,
    pub hints: broadcast::Sender<Hint>,
    pub later: Mutex<mpsc::Sender<Later>>,
    pub limiter: Limiter,
    pub handoffs: Mutex<HashMap<Hash, Handoff>>,
    pub links: Mutex<HashMap<Hash, Link>>,
    pub chips: crate::chip::Desk,
    pub codes: crate::codes::Desk,
    pub super_key: crate::superadmin::Shown,
    pub setup_code: Mutex<String>,
    pub setup_failures: AtomicU64,
    /// No key exists yet.
    pub setup: AtomicBool,
    /// File data held in memory for uploads.
    pub transfer: Arc<Semaphore>,
    pub transfer_total: usize,
    /// Requests that move data right now. Background work steps aside for them.
    pub busy: AtomicU64,
    pub last_scrub: AtomicI64,
    pub recent: Mutex<crate::guard::Recent>,
    pub alerts: Alerts,
    /// Settings changed, so names may have to be announced or certificates renewed.
    pub reconfigured: tokio::sync::Notify,
    pub stopping: AtomicBool,
    /// The threads that work on the folders. Nothing else may touch the folders until they have ended.
    pub workers: Mutex<Vec<std::thread::JoinHandle<()>>>,
    pub backup: crate::backup::Desk,
    /// The server has to start again, with the database that a restore has fetched.
    pub restart: tokio::sync::Notify,
    pub away: Away,
}

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn no_keys(c: &rusqlite::Connection) -> Result<bool> {
    Ok(!c.query_row("SELECT EXISTS (SELECT 1 FROM key_secret)", [], |r| r.get::<_, bool>(0))?)
}

/// Counts a transfer while it lives.
pub struct Busy(Arc<App>);
impl Drop for Busy {
    fn drop(&mut self) {
        self.0.busy.fetch_sub(1, Ordering::Relaxed);
    }
}

impl App {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        db: Db,
        data: PathBuf,
        machine: Machine,
        tls: Option<Tls>,
        port: u16,
        setup_code: String,
        later: mpsc::Sender<Later>,
    ) -> Result<Arc<App>> {
        let config = db.read(Config::load)?;
        let setup = db.read(no_keys)?;
        let alerts = db.read(Alerts::load)?;
        let transfer_total = machine.transfer_bytes();
        Ok(Arc::new(App {
            db,
            data,
            machine,
            config: RwLock::new(Arc::new(config)),
            tls,
            port,
            started: now_ms(),
            folders: RwLock::default(),
            hints: broadcast::channel(1024).0,
            later: Mutex::new(later),
            limiter: Limiter::default(),
            handoffs: Mutex::default(),
            links: Mutex::default(),
            chips: Default::default(),
            codes: Default::default(),
            super_key: Default::default(),
            setup_code: Mutex::new(setup_code),
            setup_failures: AtomicU64::new(0),
            setup: AtomicBool::new(setup),
            transfer: Arc::new(Semaphore::new(transfer_total)),
            transfer_total,
            busy: AtomicU64::new(0),
            last_scrub: AtomicI64::new(0),
            recent: Mutex::default(),
            alerts,
            reconfigured: tokio::sync::Notify::new(),
            stopping: AtomicBool::new(false),
            workers: Mutex::default(),
            backup: Default::default(),
            restart: tokio::sync::Notify::new(),
            away: Away::default(),
        }))
    }

    pub fn config(&self) -> Arc<Config> {
        self.config.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The host and port that other computers use.
    fn reach(&self, config: &Config) -> (String, u16) {
        let usual = if self.tls.is_some() { self.port } else { 443 };
        let (host, port) = match crate::config::split_address(&config.address) {
            Some((h, p)) => (h.to_string(), p.unwrap_or(usual)),
            None => (config.tls_names.first().cloned().unwrap_or_else(crate::machine::address), usual),
        };
        (if host.contains(':') { format!("[{host}]") } else { host }, port)
    }
    pub fn origin(&self) -> String {
        match self.reach(&self.config()) {
            (host, 443) => format!("https://{host}"),
            (host, port) => format!("https://{host}:{port}"),
        }
    }
    pub fn pairing_link(&self, secret: &str) -> String {
        self.pairing_link_with(&self.config(), secret)
    }
    pub fn pairing_link_with(&self, config: &Config, secret: &str) -> String {
        let (host, port) = self.reach(config);
        // Behind a proxy, the proxy's certificate counts, and it is checked in the ordinary way.
        let pin = self.tls.as_ref().map_or(String::new(), |t| format!("pin={}&", t.pin()));
        format!("trove://{host}:{port}/#{pin}key={secret}")
    }

    pub fn handle(&self, folder: &str) -> Option<Arc<FolderHandle>> {
        self.folders.read().unwrap_or_else(|e| e.into_inner()).get(folder).cloned()
    }
    pub fn handles(&self) -> Vec<Arc<FolderHandle>> {
        self.folders.read().unwrap_or_else(|e| e.into_inner()).values().cloned().collect()
    }

    pub fn busy(self: &Arc<App>) -> Busy {
        self.busy.fetch_add(1, Ordering::Relaxed);
        Busy(self.clone())
    }

    pub fn log(&self, l: Later) {
        let _ = lock(&self.later).send(l);
    }
    pub fn log_event(&self, who: &Actor, e: Event) {
        self.log(Later::Event(now_ms(), who.clone(), Box::new(e)));
    }
    /// Waits until everything logged so far can be read back.
    pub fn flush_log(&self) {
        let (tx, rx) = mpsc::channel();
        self.log(Later::Flush(tx));
        let _ = rx.recv_timeout(std::time::Duration::from_secs(10));
    }

    pub fn internal(&self, who: &Actor, e: &ApiError) {
        eprintln!("error: {} [{}]", e.message, who.request_id.as_deref().unwrap_or("-"));
        self.log_event(
            who,
            Event::new("server.error", format!("Internal error: {}", e.message))
                .result("failed")
                .data(json!({"detail": e.message})),
        );
    }

    /// Everything that follows from a commit.
    pub fn after(self: &Arc<App>, fx: Effects) {
        if fx.config
            && let Ok(c) = self.db.read(Config::load)
        {
            *self.config.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(c);
            self.reconfigured.notify_one();
        }
        if fx.alerts {
            crate::alerts::reload(self);
        }
        if self.open_setup() {
            self.recheck_setup();
        }
        if fx.folders {
            crate::library::refresh(self);
        }
        for (f, version) in fx.purged {
            if let Some(h) = self.handle(&f) {
                h.send(Msg::Remove(crate::shelf::version_path(&version)));
            }
        }
        let mut by_folder: HashMap<String, Vec<String>> = HashMap::new();
        for (f, id) in fx.changed {
            by_folder.entry(f).or_default().push(id);
        }
        for (f, ids) in by_folder {
            if let Some(h) = self.handle(&f) {
                h.send(Msg::Changed(ids));
            }
        }
        for f in fx.heads {
            let _ = self.hints.send(Hint::Head(f));
        }
        for k in fx.settings {
            let _ = self.hints.send(Hint::Settings(k));
        }
        if fx.folders || !fx.access.is_empty() || !fx.revoked_devices.is_empty() {
            let mut links = lock(&self.links);
            links.retain(|_, l| !fx.revoked_devices.contains(&l.device_id));
            drop(links);
            let _ = self.hints.send(Hint::Access);
        }
    }

    pub fn recheck_setup(&self) {
        if let Ok(open) = self.db.read(no_keys) {
            self.setup.store(open, Ordering::Relaxed);
        }
    }

    pub fn open_setup(&self) -> bool {
        self.setup.load(Ordering::Relaxed)
    }

    /// Compares a setup code. Five wrong ones make a new code.
    pub fn check_code(&self, given: &str) -> Result<()> {
        let mut code = lock(&self.setup_code);
        let clean: String = given.chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_lowercase();
        let clean = clean.replace(['i', 'l'], "1").replace('o', "0");
        let want: String = code.chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_lowercase();
        let want = want.replace(['i', 'l'], "1").replace('o', "0");
        if blake3::hash(clean.as_bytes()) == blake3::hash(want.as_bytes()) {
            self.setup_failures.store(0, Ordering::Relaxed);
            return Ok(());
        }
        if self.setup_failures.fetch_add(1, Ordering::Relaxed) >= 4 {
            self.setup_failures.store(0, Ordering::Relaxed);
            *code = trove_core::secret::short_code();
            print_code(&code);
        }
        Err(ApiError {
            denied: Some(("setup_code", None)),
            ..ApiError::of(Code::SetupCodeWrong)
                .hint("The code is in the server's log. In Docker: docker logs trove")
        })
    }
}

pub fn print_code(code: &str) {
    println!("\n  Trove is ready to be set up.\n  Setup code: {code}\n");
}
