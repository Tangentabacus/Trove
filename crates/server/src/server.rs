//! Starting and stopping, and what the command line does.

use crate::{
    app::{App, lock, print_code},
    away,
    config::Config,
    db::{Db, set_meta},
    error::{ApiError, Code, Result},
    event::{Actor, Event},
    folders, library, logger,
    machine::Machine,
    mdns, net,
    tls::{Pinned, Tls, pin_of},
};
use rusqlite::{Connection, params};
use serde_json::json;
use std::{
    fs,
    net::{SocketAddr, TcpListener},
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    time::Duration,
};
use trove_core::{secret, time::now_ms};

pub struct Settings {
    pub data: PathBuf,
    pub listen: SocketAddr,
    pub setup_code: Option<String>,
    pub plain_http: bool,
    pub backup: Option<PathBuf>,
}

impl Settings {
    pub fn from_env() -> Result<Settings> {
        let var = |n: &str| std::env::var(n).ok().filter(|v| !v.is_empty());
        let data = match var("TROVE_DATA") {
            Some(d) => PathBuf::from(d),
            None if crate::machine::in_container() => "/data".into(),
            None => match var("HOME").filter(|_| !rustix::process::geteuid().is_root()) {
                Some(h) => Path::new(&h).join(".local/share/trove"),
                None => "/var/lib/trove".into(),
            },
        };
        let listen = var("TROVE_LISTEN").unwrap_or_else(|| "0.0.0.0:8443".into());
        let listen = listen
            .parse()
            .map_err(|_| ApiError::invalid(format!("TROVE_LISTEN={listen} must look like 0.0.0.0:8443")))?;
        let plain_http = var("TROVE_PLAIN_HTTP")
            .is_some_and(|v| matches!(v.to_lowercase().as_str(), "true" | "1" | "yes"));
        Ok(Settings {
            data,
            listen,
            setup_code: var("TROVE_SETUP_CODE"),
            plain_http,
            backup: var("TROVE_BACKUP").map(PathBuf::from),
        })
    }
}

/// Holds the data directory, so that two servers never work on the same one.
pub struct Lock(#[allow(dead_code)] fs::File);

pub fn hold(data: &Path) -> Result<Lock> {
    fs::create_dir_all(data).map_err(|e| ApiError::invalid(format!("Cannot use {}: {e}", data.display())))?;
    let f = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(data.join("lock"))
        .map_err(|e| ApiError::invalid(format!("Cannot write to {}: {e}. {OWNER}", data.display())))?;
    match rustix::fs::flock(&f, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
        Err(rustix::io::Errno::WOULDBLOCK) => {
            Err(ApiError::invalid(format!("Another Trove server is using {}", data.display())))
        }
        // Some network file systems have no locks. Those are warned about in setup.
        _ => Ok(Lock(f)),
    }
}

const OWNER: &str = "Give the user that Trove runs as permission to write there.";

/// A server that runs until it is dropped or told to stop.
pub struct Server {
    pub app: Arc<App>,
    pub addr: SocketAddr,
    stop: tokio::sync::oneshot::Sender<()>,
    net: tokio::task::JoinHandle<()>,
    logger: std::thread::JoinHandle<()>,
    clean: PathBuf,
    _lock: Lock,
}

/// Starts everything. Must be called inside a Tokio runtime.
pub fn start(s: &Settings, machine: Machine) -> Result<Server> {
    let held = hold(&s.data)?;
    let data = fs::canonicalize(&s.data)?;
    fs::create_dir_all(data.join("files"))?;
    let listener = TcpListener::bind(s.listen)
        .map_err(|e| ApiError::invalid(format!("Cannot listen on {}: {e}", s.listen)))?;
    listener.set_nonblocking(true)?;
    let addr = listener.local_addr()?;
    crate::backup::restore::adopt(&data)?;
    let db = Db::open(&data.join("trove.db"), machine.db_readers())?;
    db.tune(machine.db_cache())?;
    let config = db.read(Config::load)?;
    let aes = machine.aes;
    let tls = if s.plain_http { None } else { Some(Tls::open(&data, &db, aes, &config.tls_names)?) };
    let (tx, rx) = mpsc::channel();
    let code = s.setup_code.clone().unwrap_or_else(secret::short_code);
    let app = App::new(db, data.clone(), machine, tls, addr.port(), code, tx)?;
    *lock(&app.backup.extra) = s.backup.as_ref().and_then(|b| fs::canonicalize(b).ok());
    if let Some(t) = &app.tls {
        t.renew(&app.db, &app.cert_names())?;
    }

    let clean = data.join("running");
    let was_clean = !clean.exists();
    fs::write(&clean, "")?;
    app.db.write(Actor::none(), |tx| {
        let v = env!("CARGO_PKG_VERSION");
        tx.event(
            Event::new("server.started", format!("Trove {v} started"))
                .data(json!({"version": v, "clean_shutdown": was_clean})),
        )
    })?;

    library::refresh(&app);
    let logger = {
        let app = app.clone();
        std::thread::spawn(move || logger::run(&app, &rx))
    };
    for job in [
        library::verify as fn(&Arc<App>),
        library::maintain,
        crate::alerts::run,
        crate::backup::run,
        crate::meter::run,
    ] {
        let app = app.clone();
        std::thread::spawn(move || job(&app));
    }
    tokio::spawn(mdns::run(app.clone()));
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let listener = tokio::net::TcpListener::from_std(listener)?;
    let door = tokio::net::TcpListener::from_std(away::begin(&app)?)?;
    let net = tokio::spawn(net::run(app.clone(), listener, door, async {
        let _ = stopped.await;
    }));
    Ok(Server { app, addr, stop, net, logger, clean, _lock: held })
}

impl Server {
    pub async fn stop(self) {
        let _ = self.stop.send(());
        away::end(&self.app);
        let _ = self.net.await;
        self.app.reconfigured.notify_one();
        let (app, logger, clean) = (self.app, self.logger, self.clean);
        let _ = tokio::task::spawn_blocking(move || {
            // Workers finish the step they are in. The next server must not find them still at it.
            for h in app.handles() {
                h.send(library::Msg::Arrived);
            }
            for t in std::mem::take(&mut *lock(&app.workers)) {
                let _ = t.join();
            }
            let _ = logger.join();
            let _ = app.db.write(Actor::none(), |tx| tx.event(Event::new("server.stopped", "Trove stopped")));
            let _ = app.db.raw(|c| Ok(c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?));
            let _ = fs::remove_file(clean);
        })
        .await;
    }
}

/// The ordinary way to run: until the system says stop.
pub fn run(s: &Settings) -> Result<()> {
    let machine = Machine::look();
    while run_once(s, machine.clone())? {}
    Ok(())
}

/// Runs until the end, or until the server has to start again, which is `true`.
fn run_once(s: &Settings, machine: Machine) -> Result<bool> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(machine.cores.clamp(1, 32))
        .max_blocking_threads(machine.blocking_threads())
        .thread_stack_size(1 << 20)
        .enable_all()
        .build()?;
    rt.block_on(async {
        let server = start(s, machine)?;
        let app = &server.app;
        println!("Trove {} is listening on {} ({})", env!("CARGO_PKG_VERSION"), server.addr,
            if app.tls.is_some() { "https" } else { "plain http, for a proxy that provides TLS" });
        if app.open_setup() {
            print_code(&lock(&app.setup_code));
            println!("  Open {} in a browser to begin.", app.origin());
            if app.tls.is_some() {
                println!("  The browser will warn about the certificate once, because this server made it itself.\n");
            }
        } else {
            println!("Open {} in a browser.", app.origin());
        }
        let again = app.clone();
        let again = tokio::select! {
            () = wait_for_signal() => false,
            () = again.restart.notified() => true,
        };
        println!("{}", if again { "Starting again with the database from the backup." } else { "Stopping." });
        server.stop().await;
        Ok(again)
    })
}

async fn wait_for_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut term), Ok(mut int)) = (signal(SignalKind::terminate()), signal(SignalKind::interrupt()))
    else {
        return std::future::pending().await;
    };
    tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
}

fn opened(s: &Settings) -> Result<Db> {
    let path = s.data.join("trove.db");
    if !path.exists() {
        return Err(ApiError::invalid(format!(
            "There is no Trove database in {}. Set TROVE_DATA if it is elsewhere.",
            s.data.display()
        )));
    }
    Db::open(&path, 1)
}

/// `trove-server new-admin-key`: the way back in when every admin key is lost.
pub fn new_admin_key(s: &Settings, label: &str) -> Result<String> {
    let label = crate::keys::clean_label("The label", label)?;
    let db = opened(s)?;
    let ((_, secret), _) =
        db.write(Actor::none(), |tx| crate::keys::insert_key(tx, &label, &["admin".into()], &[]))?;
    Ok(secret)
}

/// `trove-server add-library <path>`: one more directory that folders may live in.
pub fn add_library(s: &Settings, dir: &Path) -> Result<PathBuf> {
    let db = opened(s)?;
    let data = fs::canonicalize(&s.data)?;
    Ok(db.write(Actor::none(), |tx| folders::add_root(&data, tx.c, dir, false))?.0)
}

/// `trove-server restore`: goes back to the last snapshot. Returns what to tell the user.
pub fn restore(s: &Settings, libraries: &[PathBuf]) -> Result<Vec<String>> {
    let _held = hold(&s.data).map_err(|e| e.hint("Stop the server first."))?;
    let (from, to) = (s.data.join("backup/trove.db"), s.data.join("trove.db"));
    if !from.exists() {
        return Err(ApiError::invalid(format!("There is no snapshot at {}", from.display())));
    }
    let new = s.data.join("trove.db.new");
    fs::copy(&from, &new)?;
    {
        let c = Connection::open(&new)?;
        let ok: String = c.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        if ok != "ok" {
            return Err(ApiError::new(Code::Internal, format!("The snapshot is damaged: {ok}")));
        }
    }
    fs::File::open(&new)?.sync_all()?;
    crate::backup::restore::swap(&s.data, &new)?;

    let db = Db::open(&to, 1)?;
    // Folders are known by the ID in their .trove/root, wherever they are now.
    let mut found = Vec::new();
    let mut roots = vec![s.data.join("files")];
    roots.extend(libraries.iter().cloned());
    for r in &roots {
        let Ok(r) = fs::canonicalize(r) else {
            return Err(ApiError::invalid(format!("{} does not exist", r.display())));
        };
        for d in std::iter::once(r.clone()).chain(fs::read_dir(&r)?.flatten().map(|e| e.path())) {
            if let Some(id) = library::owner(&d) {
                found.push((id, d));
            }
        }
    }
    let before = db.read(|c| Ok(crate::backup::restore::Before::read(&s.data, c)))?;
    let (lines, _) = db.write(Actor::none(), |tx| {
        before.keep_cut_off(tx)?;
        for l in libraries {
            folders::add_root(&fs::canonicalize(&s.data)?, tx.c, l, false)?;
        }
        let rows: Vec<(String, String, String)> = tx
            .c
            .prepare("SELECT folder_id, name, directory FROM folder WHERE removed_at IS NULL ORDER BY name")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut out = Vec::new();
        for (id, name, dir) in rows {
            if library::owner(Path::new(&dir)).as_deref() == Some(&id) {
                out.push(format!("{name}: {dir}"));
            } else if let Some((_, d)) = found.iter().find(|f| f.0 == id) {
                let d = d.to_str().ok_or_else(|| ApiError::invalid("A path is not valid Unicode"))?;
                tx.c.execute("UPDATE folder SET directory=?2 WHERE folder_id=?1", params![id, d])?;
                out.push(format!("{name}: now at {d}"));
            } else {
                out.push(format!("{name}: NOT FOUND at {dir}. If it moved, run this again with --library <the directory that holds it>. Nothing in it is treated as deleted."));
            }
        }
        // What was promised to repeated requests after the snapshot is not known any more.
        set_meta(tx.c, "restored_at", &now_ms().to_string())?;
        Ok(out)
    })?;
    Ok(lines)
}

/// `trove-server healthcheck`: asks the running server whether it is well.
pub fn healthcheck(s: &Settings) -> Result<()> {
    let bad = |e: String| ApiError::new(Code::Internal, e);
    let ip =
        if s.listen.ip().is_unspecified() { std::net::Ipv4Addr::LOCALHOST.into() } else { s.listen.ip() };
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let ask = async {
        let tcp = tokio::net::TcpStream::connect((ip, s.listen.port())).await?;
        if s.plain_http {
            return request(tcp).await;
        }
        use rustls::pki_types::{CertificateDer, pem::PemObject};
        let cert =
            CertificateDer::from_pem_file(s.data.join("tls/cert.pem")).map_err(|e| bad(e.to_string()))?;
        let pin = pin_of(&cert).ok_or_else(|| bad("cert.pem cannot be read".into()))?;
        let name = rustls::pki_types::ServerName::try_from("localhost").map_err(|e| bad(e.to_string()))?;
        let tls = tokio_rustls::TlsConnector::from(Arc::new(Pinned::client(pin)?)).connect(name, tcp).await?;
        request(tls).await
    };
    rt.block_on(async { tokio::time::timeout(Duration::from_secs(5), ask).await })
        .unwrap_or_else(|_| Err(bad("The server does not answer".into())))
}

async fn request(mut s: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin) -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    s.write_all(b"GET /api/v1/health HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n").await?;
    let mut head = [0; 12];
    s.read_exact(&mut head).await?;
    if &head == b"HTTP/1.1 200" {
        Ok(())
    } else {
        Err(ApiError::new(Code::Internal, "The server is not well"))
    }
}
