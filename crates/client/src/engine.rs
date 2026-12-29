//! The whole background program: the connection to the server, the folders, and what the window asks for.

use crate::{
    Result, VERSION, cloud,
    config::{self, Config, Folder, Server},
    folder::{self, Handle, Msg},
    lock,
    net::{self, Broken, Fail, Net},
    pairing, system,
    transfer::Pool,
    trust::{Judge, Trust},
};
use bytes::Bytes;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::Sender,
    },
    time::{Duration, Instant, SystemTime},
};
use trove_core::{
    name,
    time::{self, now_ms},
};

/// What went through lately.
#[derive(Default)]
pub struct Newsreel(Mutex<VecDeque<(i64, String, &'static str, String)>>);

impl Newsreel {
    pub fn add(&self, f: &Folder, what: &'static str, path: &str) {
        let mut all = lock(&self.0);
        all.push_front((now_ms(), f.name.clone(), what, path.into()));
        all.truncate(200);
    }
    fn json(&self, most: usize) -> Value {
        let one = |(at, folder, what, path): &(i64, String, &str, String)| json!({"at": at, "folder": folder, "what": what, "path": path});
        lock(&self.0).iter().take(most).map(one).collect()
    }
}

/// What the folders need from the rest.
pub struct Shared {
    home: PathBuf,
    config: Mutex<Config>,
    pub pool: Arc<Pool>,
    pub online: AtomicBool,
    /// Whether the server tells us at once when there is news.
    pub streaming: AtomicBool,
    pub news: Newsreel,
    /// What `get_self` said.
    me: Mutex<Value>,
    /// Why there is no connection, as a code and in words.
    problem: Mutex<(String, String)>,
    refresh: AtomicBool,
    log: Mutex<Option<fs::File>>,
    /// How to reach each folder's thread.
    tells: Mutex<HashMap<String, Sender<Msg>>>,
}

impl Shared {
    pub fn paused(&self) -> bool {
        lock(&self.config).paused_until > now_ms()
    }
    pub fn role(&self, folder: &str) -> Option<String> {
        let me = lock(&self.me);
        let all = me["access"].as_array()?;
        Some(all.iter().find(|a| a["folder_id"] == folder)?["role"].as_str()?.into())
    }
    pub fn state_file(&self, folder: &str) -> PathBuf {
        self.home.join("folders").join(format!("{folder}.db"))
    }
    /// The server treats a folder differently than expected, so our rights may have changed.
    pub fn access_changed(&self) {
        self.refresh.store(true, Ordering::Relaxed);
    }
    pub fn log(&self, what: impl std::fmt::Display) {
        let line = format!("{} {what}\n", time::format(now_ms()));
        eprint!("{line}");
        let path = self.home.join("engine.log");
        let mut f = lock(&self.log);
        if f.as_ref().and_then(|f| f.metadata().ok()).is_some_and(|m| m.len() > 5 << 20) {
            *f = None;
            let _ = fs::rename(&path, self.home.join("engine.old.log"));
        }
        if f.is_none() {
            *f = fs::OpenOptions::new().create(true).append(true).open(path).ok();
        }
        if let Some(f) = f.as_mut() {
            let _ = f.write_all(line.as_bytes());
        }
    }
    fn save(&self, change: impl FnOnce(&mut Config)) -> Result<()> {
        let mut c = lock(&self.config);
        let mut new = c.clone();
        change(&mut new);
        new.save(&self.home)?;
        *c = new;
        Ok(())
    }
}

/// The connection to one server, until another one takes its place.
struct Link {
    net: Arc<Net>,
    stop: AtomicBool,
    /// Set to try again at once.
    hurry: Mutex<bool>,
    news: Condvar,
}

pub struct Engine {
    pub shared: Arc<Shared>,
    rt: Arc<tokio::runtime::Runtime>,
    link: Mutex<Option<Arc<Link>>>,
    folders: Mutex<Vec<Handle>>,
    /// The key itself, for as long as setup may need it to create folders. It is never saved.
    key: Mutex<Option<String>>,
    /// One change of what is synced at a time.
    changing: Mutex<()>,
    done: (Mutex<bool>, Condvar),
    /// Locked for as long as this runs, so that there is only one.
    alone: fs::File,
}

type Reply = std::result::Result<Value, (&'static str, String)>;

fn wrong(e: impl std::fmt::Display) -> (&'static str, String) {
    ("failed", e.to_string())
}

impl Engine {
    /// Starts everything. Returns `None` if an engine is running already.
    pub fn start(home: &Path) -> Result<Option<Arc<Engine>>> {
        config::private_dir(home)?;
        config::private_dir(&home.join("folders"))?;
        let alone =
            fs::OpenOptions::new().create(true).write(true).truncate(false).open(home.join("lock"))?;
        match alone.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => return Ok(None),
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
        }
        let shared = Arc::new(Shared {
            home: home.into(),
            config: Mutex::new(Config::load(home)?),
            pool: Pool::start()?,
            online: AtomicBool::new(false),
            streaming: AtomicBool::new(false),
            news: Newsreel::default(),
            me: Mutex::new(Value::Null),
            problem: Mutex::default(),
            refresh: AtomicBool::new(false),
            log: Mutex::new(None),
            tells: Mutex::default(),
        });
        shared.pool.hold(true);
        shared.log(format_args!("Trove {VERSION} starts"));
        let e = Arc::new(Engine {
            shared,
            rt: net::runtime()?,
            link: Mutex::new(None),
            folders: Mutex::new(vec![]),
            key: Mutex::new(None),
            changing: Mutex::new(()),
            done: (Mutex::new(false), Condvar::new()),
            alone,
        });
        // What was removed while something went wrong.
        let ours: Vec<String> = lock(&e.shared.config).folders.iter().map(|f| f.folder_id.clone()).collect();
        cloud::detach_others(&ours);
        e.connect()?;
        crate::control::serve(&e, home)?;
        let w = Arc::downgrade(&e);
        std::thread::Builder::new().name("minder".into()).spawn(move || {
            let mut m = Minder::default();
            while let Some(e) = w.upgrade() {
                e.mind(&mut m);
                drop(e);
                std::thread::sleep(Duration::from_millis(500));
            }
        })?;
        Ok(Some(e))
    }

    /// Waits until somebody asks the engine to stop.
    pub fn wait(&self) {
        let mut d = lock(&self.done.0);
        while !*d {
            d = self.done.1.wait(d).unwrap_or_else(|e| e.into_inner());
        }
    }
    pub fn leave(&self) {
        *lock(&self.done.0) = true;
        self.done.1.notify_all();
    }
    pub fn stop(&self) {
        self.shared.pool.stop();
        if let Some(l) = lock(&self.link).take() {
            l.stop.store(true, Ordering::Relaxed);
        }
        let all = std::mem::take(&mut *lock(&self.folders));
        all.iter().for_each(Handle::halt);
        drop(all);
        self.shared.log("Trove stops");
        let _ = self.alone.unlock();
    }

    /// (Re)starts the connection and all folders from what is in the settings.
    fn connect(&self) -> Result<()> {
        if let Some(l) = lock(&self.link).take() {
            l.stop.store(true, Ordering::Relaxed);
        }
        let old = std::mem::take(&mut *lock(&self.folders));
        old.iter().for_each(Handle::halt);
        drop(old);
        lock(&self.shared.tells).clear();
        self.shared.online.store(false, Ordering::Relaxed);
        self.shared.streaming.store(false, Ordering::Relaxed);
        *lock(&self.shared.me) = Value::Null;
        *lock(&self.shared.problem) = ("connecting".into(), String::new());
        let c = lock(&self.shared.config).clone();
        let Some(s) = &c.server else { return Ok(()) };
        let net = Arc::new(Net::of(self.rt.clone(), s));
        let link = Arc::new(Link {
            net: net.clone(),
            stop: AtomicBool::new(false),
            hurry: Mutex::new(false),
            news: Condvar::new(),
        });
        *lock(&self.link) = Some(link.clone());
        for f in &c.folders {
            self.open_folder(f.clone(), net.clone())?;
        }
        let shared = self.shared.clone();
        std::thread::Builder::new().name("connection".into()).spawn(move || listen(&shared, &link))?;
        Ok(())
    }

    fn net(&self) -> std::result::Result<Arc<Net>, (&'static str, String)> {
        let l = lock(&self.link);
        l.as_ref()
            .map(|l| l.net.clone())
            .ok_or(("not_paired", "This computer is not connected to a server".into()))
    }
    fn hurry(&self) {
        if let Some(l) = &*lock(&self.link) {
            *lock(&l.hurry) = true;
            l.news.notify_all();
        }
    }

    /// What has to be looked after all the time. Runs twice a second.
    fn mind(&self, m: &mut Minder) {
        let shared = &self.shared;
        // After sleep, the clock on the wall has gone further than the one that counts running time.
        let (now, wall) = (Instant::now(), SystemTime::now());
        if let Some((then, wall_then)) = m.last.replace((now, wall)) {
            let gone = wall.duration_since(wall_then).unwrap_or_default();
            if gone > now - then + Duration::from_secs(20) || now - then > Duration::from_secs(60) {
                self.hurry();
                shared.tell(None, || Msg::Pull);
            }
        }
        let hold = shared.paused() || !shared.online.load(Ordering::Relaxed);
        if m.hold != Some(hold) {
            m.hold = Some(hold);
            shared.pool.hold(hold);
            shared.tell(None, || Msg::Pull);
        }
        let awake = shared.pool.busy() && system::on_mains();
        if m.awake != awake {
            m.awake = awake;
            system::keep_awake(awake);
        }
        let link = lock(&self.link).clone();
        let Some(link) = link else { return };
        if shared.refresh.swap(false, Ordering::Relaxed)
            || (!hold && m.asked.is_none_or(|t| t.elapsed() > Duration::from_secs(3600)))
        {
            m.asked = Some(now);
            let shared = shared.clone();
            let _ = std::thread::Builder::new().name("access".into()).spawn(move || {
                let _ = look_up(&shared, &link.net);
            });
            return;
        }
        let (moved, trust) = (link.net.moved(), link.net.judge.changed.swap(false, Ordering::Relaxed));
        if moved.is_some() || trust {
            let _ = shared.save(|c| {
                if let Some(s) = &mut c.server {
                    s.trust = link.net.judge.trust();
                    s.addresses = moved.unwrap_or_else(|| s.addresses.clone());
                }
            });
        }
    }

    // ---- What the window and the command line can ask

    pub fn handle(&self, v: &Value) -> Reply {
        let text = |n: &str| v[n].as_str().unwrap_or("").to_string();
        match v["do"].as_str().unwrap_or("") {
            "status" => Ok(self.status()),
            "pair" => self.pair(&text("link"), v["name"].as_str()),
            "places" => Ok(self.places()),
            "check_place" => {
                self.check_place(Path::new(&text("path")), None, v["force"] == true)?;
                Ok(json!({}))
            }
            "add_folder" => self.add_folder(v),
            "remove_folder" => self.remove_folder(&text("folder_id")),
            "key" => self.use_key(&text("key")),
            "setup_done" => {
                *lock(&self.key) = None;
                Ok(json!({}))
            }
            "pause" => {
                let until = match v["minutes"].as_i64() {
                    Some(m) if m > 0 => now_ms() + m * 60_000,
                    _ => i64::MAX,
                };
                self.shared.save(|c| c.paused_until = until).map_err(wrong)?;
                Ok(json!({}))
            }
            "resume" => {
                self.shared.save(|c| c.paused_until = 0).map_err(wrong)?;
                Ok(json!({}))
            }
            "sync" => {
                self.hurry();
                self.shared.tell(None, || Msg::Now);
                Ok(json!({}))
            }
            "invite" => {
                let kind = if v["kind"] == "browser" { "browser" } else { "sync" };
                self.net()?.call("POST", "/api/v1/handoff", &json!({"kind": kind})).map_err(refused)
            }
            "disconnect" => self.disconnect(),
            "autostart" => system::autostart(v["on"] != false).map(|()| json!({})).map_err(wrong),
            "quit" => Ok("bye".into()),
            other => Err(("invalid", format!("The engine does not know \"{other}\""))),
        }
    }

    fn status(&self) -> Value {
        let c = lock(&self.shared.config).clone();
        let me = lock(&self.shared.me).clone();
        let paused = self.shared.paused();
        let mut folders = Vec::new();
        for h in lock(&self.folders).iter() {
            let v = lock(&h.view).clone();
            let issues: Vec<Value> = v
                .issues
                .iter()
                .take(200)
                .map(|i| json!({"issue": i.issue, "path": i.path, "detail": i.detail}))
                .collect();
            folders.push(json!({
                "folder_id": h.folder.folder_id, "name": h.folder.name, "path": h.folder.path,
                "role": self.shared.role(&h.folder.folder_id), "state": v.state, "reason": v.reason,
                "issues": issues, "issue_count": v.issues.len(), "reading": v.reading, "synced_at": v.synced_at,
                "files": v.files, "bytes": v.bytes, "up": v.progress.up, "up_bytes": v.progress.up_bytes,
                "down": v.progress.down, "down_bytes": v.progress.down_bytes,
            }));
        }
        let mine = |f: &Value| c.folders.iter().any(|m| f["folder_id"] == m.folder_id.as_str());
        let available: Vec<Value> =
            me["access"].as_array().into_iter().flatten().filter(|f| !mine(f)).cloned().collect();
        let (code, words) = lock(&self.shared.problem).clone();
        let online = self.shared.online.load(Ordering::Relaxed);
        json!({
            "version": VERSION,
            "server": c.server.as_ref().map(|s| json!({
                "name": s.name, "address": s.addresses.first(), "label": s.label
            })),
            "connection": {"state": if online { "online" } else { code.as_str() }, "detail": words},
            "paused": paused, "paused_until": (paused && c.paused_until < i64::MAX).then_some(c.paused_until),
            "folders": folders, "available": available, "news": self.shared.news.json(50),
            "computer": system::computer_name(),
        })
    }

    fn pair(&self, link: &str, name: Option<&str>) -> Reply {
        let _one = lock(&self.changing);
        let l = pairing::parse(link).map_err(|e| ("link", e))?;
        let judge = Judge::new(l.trust.clone());
        let old = lock(&self.shared.config).clone();
        let connect = |token: &str| Net::new(self.rt.clone(), judge.clone(), vec![l.address.clone()], token);
        let name =
            name.map(str::trim).filter(|n| !n.is_empty()).map_or_else(system::computer_name, String::from);
        let body =
            json!({"kind": "sync", "name": name, "platform": system::platform(), "app_version": VERSION});
        // This is all that a one-time link is good for, so everything else is asked afterwards.
        let d = connect(&l.secret).call("POST", "/api/v1/devices", &body).map_err(refused)?;
        let (Some(id), Some(token)) = (d["device_id"].as_str(), d["token"].as_str()) else {
            return Err((
                "failed",
                "The server's answer was lost on the way. Try again with a new link".into(),
            ));
        };
        let net = connect(token);
        let me = net.call("GET", "/api/v1/self", &Value::Null).map_err(refused)?;
        let access = me["access"].as_array().cloned().unwrap_or_default();
        let known = |f: &Folder| access.iter().any(|a| a["folder_id"] == f.folder_id.as_str());
        let same = old.server.as_ref().is_some_and(|s| s.trust == judge.trust() && s.trust != Trust::Public)
            || old.folders.iter().any(known);
        if !same && !old.folders.is_empty() {
            let _ = net.call("DELETE", &format!("/api/v1/devices/{id}"), &Value::Null);
            let why = "This link is for another server. Disconnect this computer from the old one first";
            return Err(("other_server", why.into()));
        }
        let mut addresses = vec![l.address];
        if let (true, Some(s)) = (same, old.server) {
            addresses.extend(s.addresses.into_iter().filter(|a| *a != addresses[0]).collect::<Vec<_>>());
        }
        let server = Server {
            name: me["server_name"].as_str().unwrap_or("Trove").into(),
            addresses,
            trust: judge.trust(),
            device_id: id.into(),
            token: token.into(),
            label: me["label"].as_str().unwrap_or("").into(),
        };
        for f in &old.folders {
            if folder::owner(&f.path).is_some_and(|o| o.0 == f.folder_id) {
                let _ = folder::claim(&f.path, &f.folder_id, id);
            }
        }
        self.shared.save(|c| c.server = Some(server)).map_err(wrong)?;
        *lock(&self.key) = l.secret.starts_with("trv_").then_some(l.secret);
        self.connect().map_err(wrong)?;
        // So that the next question has an answer.
        let net = self.net()?;
        look_up(&self.shared, &net).map_err(refused)?;
        self.shared.log("paired with a server");
        Ok(self.status())
    }

    /// Where folders could go: a suggestion for each, and the user's own directories.
    fn places(&self) -> Value {
        let status = self.status();
        let label = status["server"]["label"].as_str().unwrap_or("").to_string();
        let root = system::user_dir().join("Trove");
        let suggest = |f: &Value| {
            let dir = root.join(file_name(f["name"].as_str().unwrap_or("Folder")));
            json!({"folder_id": f["folder_id"], "name": f["name"], "role": f["role"], "path": dir})
        };
        let folders: Vec<Value> = status["available"].as_array().into_iter().flatten().map(suggest).collect();
        let personal: Vec<Value> = system::personal()
            .into_iter()
            .map(|(kind, path)| {
                let server_name = if label.is_empty() { kind.to_string() } else { format!("{kind} ({label})") };
                let there = status["available"].as_array().into_iter().flatten().find(|f| f["name"] == server_name.as_str());
                let problem = self.check_place(&path, None, false).err();
                json!({
                    "kind": kind, "path": path, "name": server_name, "folder_id": there.map(|f| &f["folder_id"]),
                    "problem": problem.as_ref().map(|p| &p.1), "problem_code": problem.as_ref().map(|p| p.0),
                })
            })
            .collect();
        json!({"folders": folders, "personal": personal, "root": root, "can_create": self.can_create()})
    }

    /// Takes the key for the time of the setup, because only it may create folders on some servers.
    fn use_key(&self, key: &str) -> Reply {
        let key = key.trim();
        let server = lock(&self.shared.config)
            .server
            .clone()
            .ok_or(("not_paired", "Connect to the server first".to_string()))?;
        if !key.starts_with("trv_") {
            return Err(("invalid", "A Trove key starts with trv_".into()));
        }
        let me = Net::of(self.rt.clone(), &Server { token: key.into(), ..server })
            .call("GET", "/api/v1/self", &Value::Null)
            .map_err(refused)?;
        if me["key_id"] != lock(&self.shared.me)["key_id"] {
            return Err(("invalid", "This key belongs to somebody else than this computer".into()));
        }
        *lock(&self.key) = Some(key.into());
        Ok(json!({}))
    }

    fn can_create(&self) -> bool {
        let me = lock(&self.shared.me);
        let has = |s: &Value| s == "folders.create" || s == "admin";
        lock(&self.key).is_some() || me["scopes"].as_array().is_some_and(|s| s.iter().any(has))
    }

    /// Whether a folder can live there. `folder` is the one it is for.
    fn check_place(
        &self,
        path: &Path,
        folder: Option<&str>,
        force: bool,
    ) -> std::result::Result<(), (&'static str, String)> {
        let no = |code, text: &str| Err((code, text.to_string()));
        if !path.is_absolute() {
            return no("place", "Choose a folder on this computer");
        }
        let same = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
        let here = if cfg!(windows) { same(path) } else { path.to_path_buf() };
        let user = if cfg!(windows) { same(&system::user_dir()) } else { system::user_dir() };
        if path.parent().is_none() || user.starts_with(&here) {
            return no(
                "place",
                "That is too much for one folder: it holds programs and settings that must not be synced. Choose a folder inside it",
            );
        }
        let system_dirs =
            ["SystemRoot", "ProgramFiles", "ProgramFiles(x86)", "ProgramData", "LOCALAPPDATA", "APPDATA"];
        let inside = |v: &str| {
            std::env::var_os(v).is_some_and(|d| !d.is_empty() && here.starts_with(same(Path::new(&d))))
        };
        if cfg!(windows) && system_dirs.iter().any(|v| inside(v)) {
            return no("place", "Programs keep their own files there. Choose another folder");
        }
        for f in &lock(&self.shared.config).folders {
            let other = if cfg!(windows) { same(&f.path) } else { f.path.clone() };
            if here.starts_with(&other) || other.starts_with(&here) {
                return Err((
                    "place",
                    format!("{} is there already, and one folder cannot be inside another", f.name),
                ));
            }
        }
        if let Some(p) = system::other_sync(path) {
            return Err((
                "other_sync",
                format!(
                    "{p} looks after this folder. Two sync programs in one place damage each other's work, so turn it off for this folder first"
                ),
            ));
        }
        for dir in path.ancestors().skip(1) {
            if dir.join(".trove").join("root").exists() {
                return no("place", "It is inside a folder that Trove already uses");
            }
        }
        match folder::owner(path) {
            Some((_, None)) => no(
                "place",
                "This is the server's own copy, reached over the network. Choose a folder on this computer",
            ),
            Some((f, _)) if !force && folder != Some(&f) => {
                no("in_use", "This folder was used with Trove before, for something else")
            }
            _ => Ok(()),
        }
    }

    /// Connects a folder of the server to a directory here. With `create`, makes it on the server first.
    fn add_folder(&self, v: &Value) -> Reply {
        let _one = lock(&self.changing);
        let net = self.net()?;
        let path = PathBuf::from(v["path"].as_str().unwrap_or(""));
        self.check_place(&path, v["folder_id"].as_str(), v["force"] == true)?;
        fs::create_dir_all(&path).map_err(|e| ("place", format!("The folder cannot be made there: {e}")))?;
        // Finds out now, and not later, whether files can be written there.
        let probe = path.join(".trove-probe");
        fs::write(&probe, "")
            .and_then(|()| fs::remove_file(&probe))
            .map_err(|e| ("place", format!("Trove cannot write there: {e}")))?;

        let id = match (v["folder_id"].as_str(), v["create"].as_str()) {
            (Some(id), _) => id.to_string(),
            (None, Some(name)) => {
                let body = json!({ "name": name });
                let key = lock(&self.key).clone();
                let made = match key {
                    Some(k) => {
                        let server = lock(&self.shared.config).server.clone().expect("there is a connection");
                        Net::of(self.rt.clone(), &Server { token: k, ..server }).call(
                            "POST",
                            "/api/v1/folders",
                            &body,
                        )
                    }
                    None => net.call("POST", "/api/v1/folders", &body),
                };
                let made = made.map_err(refused)?;
                made["folder_id"]
                    .as_str()
                    .ok_or_else(|| wrong("the server's answer makes no sense"))?
                    .to_string()
            }
            _ => return Err(("invalid", "Choose a folder".into())),
        };
        if self.shared.role(&id).is_none() {
            look_up(&self.shared, &net).map_err(refused)?;
        }
        let name = {
            let me = lock(&self.shared.me);
            let f = me["access"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|f| f["folder_id"] == id.as_str())
                .cloned();
            f.and_then(|f| f["name"].as_str().map(String::from))
        };
        let name = name.ok_or(("not_found", "The server does not offer this folder".to_string()))?;
        if lock(&self.shared.config).folders.iter().any(|f| f.folder_id == id) {
            return Err(("place", format!("{name} is on this computer already")));
        }
        let device =
            lock(&self.shared.config).server.as_ref().map(|s| s.device_id.clone()).unwrap_or_default();
        // What was remembered from an earlier time is of no use, because the directory may be another.
        self.forget_state(&id);
        folder::claim(&path, &id, &device)
            .map_err(|e| ("place", format!("Trove cannot write there: {e}")))?;
        let f = Folder { folder_id: id, name, path, on_demand: true };
        self.shared.save(|c| c.folders.push(f.clone())).map_err(wrong)?;
        self.shared.log(format_args!("added {} at {}", f.name, f.path.display()));
        self.open_folder(f, net).map_err(wrong)?;
        Ok(self.status())
    }

    fn open_folder(&self, f: Folder, net: Arc<Net>) -> Result<()> {
        let h = Handle::start(self.shared.clone(), net, f)?;
        lock(&self.shared.tells).insert(h.folder.folder_id.clone(), h.sender());
        lock(&self.folders).push(h);
        Ok(())
    }

    fn forget_state(&self, id: &str) {
        let p = self.shared.state_file(id);
        for tail in ["", "-wal", "-shm"] {
            let _ = fs::remove_file(format!("{}{tail}", p.display()));
        }
    }

    /// Stops syncing a folder. Its files stay, here and on the server.
    fn remove_folder(&self, id: &str) -> Reply {
        let _one = lock(&self.changing);
        let handle = {
            let mut all = lock(&self.folders);
            all.iter().position(|h| h.folder.folder_id == id).map(|i| all.remove(i))
        };
        lock(&self.shared.tells).remove(id);
        let folder = lock(&self.shared.config).folders.iter().find(|f| f.folder_id == id).cloned();
        drop(handle);
        if let Some(f) = folder {
            self.shared.save(|c| c.folders.retain(|f| f.folder_id != id)).map_err(wrong)?;
            // Only now, because this takes files away that are online only, and nobody may take that for a
            // deletion.
            self.forget_state(id);
            self.detach(&f);
            if folder::owner(&f.path).is_some_and(|o| o.0 == id) {
                unclaim(&f.path);
            }
            self.shared.log(format_args!("removed {}", f.name));
        }
        Ok(self.status())
    }

    fn detach(&self, f: &Folder) {
        if let Err(e) = cloud::detach(&f.path, &f.folder_id) {
            self.shared.log(format_args!("{} stays an on-demand folder: {e}", f.name));
        }
    }

    /// Forgets the server. All files stay, except those that are online only.
    fn disconnect(&self) -> Reply {
        let ids: Vec<String> =
            lock(&self.shared.config).folders.iter().map(|f| f.folder_id.clone()).collect();
        for id in ids {
            self.remove_folder(&id)?;
        }
        let _one = lock(&self.changing);
        let device = lock(&self.shared.config).server.as_ref().map(|s| s.device_id.clone());
        if let (Ok(net), Some(d), true) = (self.net(), device, self.shared.online.load(Ordering::Relaxed)) {
            // If this fails, the device stays in the server's list until somebody removes it there.
            let _ = net.call("DELETE", &format!("/api/v1/devices/{d}?keep_added=true"), &Value::Null);
        }
        *lock(&self.key) = None;
        self.shared.save(|c| *c = Config::default()).map_err(wrong)?;
        self.connect().map_err(wrong)?;
        Ok(self.status())
    }
}

/// Takes Trove's own directory away again, except for files that only exist there.
fn unclaim(dir: &Path) {
    let own = dir.join(".trove");
    let _ = fs::remove_file(own.join("root"));
    let _ = fs::remove_dir_all(own.join("staging"));
    let _ = fs::remove_dir(own);
}

fn refused(f: Fail) -> (&'static str, String) {
    match &f {
        Fail::Offline(_) => ("offline", f.to_string()),
        Fail::Stranger => ("stranger", f.to_string()),
        Fail::Refused { code, .. } if code == "unauthorized" => {
            ("unauthorized", "The server does not accept this key. It may have been replaced, or a one-time link was used already".into())
        }
        Fail::Refused { code, .. } if code == "forbidden" => ("forbidden", f.to_string()),
        Fail::Refused { code, .. } if code == "name_taken" => ("name_taken", f.to_string()),
        Fail::Refused { .. } => ("refused", f.to_string()),
    }
}

/// A directory name from a folder name.
fn file_name(n: &str) -> String {
    let odd = |c: char| c.is_control() || r#"<>:"/\|?*"#.contains(c);
    let s: String = n.chars().map(|c| if odd(c) { '-' } else { c }).collect();
    let s = s.trim().trim_end_matches('.').to_string();
    if name::valid(&s) && !name::ignored(&s) { s } else { "Folder".into() }
}

impl Shared {
    fn tell(&self, folder: Option<&str>, m: impl Fn() -> Msg) {
        for (id, t) in lock(&self.tells).iter() {
            if folder.is_none_or(|f| f == id) {
                let _ = t.send(m());
            }
        }
    }
}

#[derive(Default)]
struct Minder {
    last: Option<(Instant, SystemTime)>,
    hold: Option<bool>,
    awake: bool,
    asked: Option<Instant>,
}

/// Asks the server who we are and what we may use.
fn look_up(shared: &Shared, net: &Net) -> std::result::Result<(), Fail> {
    let me = net.call("GET", "/api/v1/self", &Value::Null)?;
    let text = |v: &Value| v.as_str().map(String::from);
    let names: HashMap<String, String> = me["access"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| Some((text(&f["folder_id"])?, text(&f["name"])?)))
        .collect();
    let c = lock(&shared.config).clone();
    let (server, label) = (text(&me["server_name"]), text(&me["label"]));
    let renamed = |f: &Folder| names.get(&f.folder_id).is_some_and(|n| *n != f.name);
    let news = c
        .server
        .as_ref()
        .is_some_and(|s| Some(&s.name) != server.as_ref() || Some(&s.label) != label.as_ref());
    if news || c.folders.iter().any(renamed) {
        let _ = shared.save(|c| {
            if let Some(s) = &mut c.server {
                s.name = server.unwrap_or_default();
                s.label = label.unwrap_or_default();
            }
            for f in &mut c.folders {
                f.name = names.get(&f.folder_id).unwrap_or(&f.name).clone();
            }
        });
    }
    *lock(&shared.me) = me;
    shared.tell(None, || Msg::Nudge);
    Ok(())
}

/// Keeps a stream of hints open, and with it the knowledge of whether the server is there.
fn listen(shared: &Shared, link: &Link) {
    let mut wait = Duration::from_secs(1);
    let mut said = String::new();
    while !link.stop.load(Ordering::Relaxed) {
        let fail = match look_up(shared, &link.net) {
            Ok(()) => {
                shared.online.store(true, Ordering::Relaxed);
                *lock(&shared.problem) = Default::default();
                if !said.is_empty() {
                    shared.log("the server is back");
                    said.clear();
                }
                let (began, fail) = (Instant::now(), hints(shared, link));
                shared.streaming.store(false, Ordering::Relaxed);
                if began.elapsed() > Duration::from_secs(60) {
                    wait = Duration::from_secs(1);
                }
                fail
            }
            Err(f) => Some(f),
        };
        if link.stop.load(Ordering::Relaxed) {
            return;
        }
        if let Some(f) = fail {
            // One lost stream is not a lost server. The next round finds out.
            let again = look_up(shared, &link.net);
            if again.is_err() {
                shared.online.store(false, Ordering::Relaxed);
                let (code, words) = refused(f.clone());
                *lock(&shared.problem) = (code.into(), words.clone());
                if said != words {
                    shared.log(&words);
                    said = words;
                }
            }
            if f.code() == "unauthorized" {
                wait = Duration::from_secs(300);
            }
        }
        let h = lock(&link.hurry);
        let jitter = Duration::from_millis(now_ms() as u64 % 700);
        let (mut h, _) =
            link.news.wait_timeout_while(h, wait + jitter, |h| !*h).unwrap_or_else(|e| e.into_inner());
        wait = if *h { Duration::from_secs(1) } else { (wait * 2).min(Duration::from_secs(60)) };
        *h = false;
    }
}

fn hints(shared: &Shared, link: &Link) -> Option<Fail> {
    let mut buf = Vec::new();
    let end = link.net.read("GET", "/api/v1/stream", &[], Bytes::new(), |b| {
        if link.stop.load(Ordering::Relaxed) {
            return Err("stopped".into());
        }
        shared.streaming.store(true, Ordering::Relaxed);
        buf.extend_from_slice(&b);
        while let Some(end) = buf.windows(2).position(|w| w == b"\n\n") {
            let event = String::from_utf8_lossy(&buf[..end]).into_owned();
            buf.drain(..end + 2);
            let field = |n: &str| event.lines().find_map(|l| l.strip_prefix(n)).unwrap_or("").trim();
            let data: Value = serde_json::from_str(field("data:")).unwrap_or_default();
            match field("event:") {
                "head" => shared.tell(data["folder_id"].as_str(), || Msg::Pull),
                "access" => shared.access_changed(),
                _ => {}
            }
        }
        Ok(())
    });
    match end {
        Err(Broken::Net(f)) => Some(f),
        _ => None,
    }
}
