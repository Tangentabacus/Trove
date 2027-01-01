//! The whole background program: the connection to the server, the folders, and what the window asks for.

use crate::{
    Result, VERSION,
    away::{self, Away},
    chip::{self, Chip, Proofs},
    cloud,
    config::{self, Config, Everyone, Folder, Server, Settings, Top},
    disk::{Disk, Freed},
    folder::{self, Common, Fix, Handle, Keep, Msg, View},
    health::{self, Since},
    lock,
    net::{self, Broken, Fail, Net},
    pairing,
    store::{Sql, Subfolder},
    system,
    transfer::Pool,
    trust::{Judge, Trust},
};
pub mod managed;

use bytes::Bytes;
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Sender},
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
        all.push_front((now_ms(), f.title(), what, path.into()));
        all.truncate(200);
    }
    fn json(&self, most: usize) -> Value {
        let one = |(at, folder, what, path): &(i64, String, &str, String)| json!({"at": at, "folder": folder, "what": what, "path": path});
        lock(&self.0).iter().take(most).map(one).collect()
    }
    fn latest(&self) -> i64 {
        lock(&self.0).front().map_or(0, |n| n.0)
    }
}

/// What the folders need from the rest.
pub struct Shared {
    home: PathBuf,
    /// Whether this engine works for everybody on this computer, as a service (docs/client.md §3).
    pub everyone: bool,
    config: Mutex<Config>,
    pub pool: Arc<Pool>,
    pub online: AtomicBool,
    /// Whether the server tells us at once when there is news.
    pub streaming: AtomicBool,
    pub news: Newsreel,
    pub away: Away,
    proofs: Arc<Proofs>,
    /// Bytes per second, over the last few seconds.
    speed: AtomicU64,
    /// What `get_self` said.
    me: Mutex<Value>,
    /// Why there is no connection, as a code and in words.
    problem: Mutex<(String, String)>,
    refresh: AtomicBool,
    log: Mutex<Option<fs::File>>,
    /// What belongs together because it is one folder to the server, by its ID.
    common: Mutex<HashMap<String, Arc<Mutex<Common>>>>,
    /// How to reach each folder's thread, by [`Folder::key`].
    tells: Mutex<HashMap<String, Sender<Msg>>>,
}

impl Shared {
    /// Whether IT looks after this computer (docs/client.md §13).
    pub fn managed(&self) -> bool {
        lock(&self.config).managed.is_some()
    }
    pub fn paused(&self) -> bool {
        lock(&self.config).paused_until > now_ms()
    }
    pub fn settings(&self) -> Settings {
        lock(&self.config).settings.clone()
    }
    pub fn folders(&self) -> Vec<Folder> {
        lock(&self.config).folders.clone()
    }
    pub fn role(&self, folder: &str) -> Option<String> {
        let me = lock(&self.me);
        let all = me["access"].as_array()?;
        Some(all.iter().find(|a| a["folder_id"] == folder)?["role"].as_str()?.into())
    }
    /// After how many days without use the files of a folder for everybody leave this computer.
    pub fn free_after(&self, folder: &str) -> Option<u32> {
        let c = lock(&self.config);
        c.folders.iter().find(|f| f.key() == folder)?.everyone.as_ref()?.free_after
    }
    /// Notes whether the server is there, and what is wrong. A connection that was given up may find out late
    /// that its server is gone, and has no say about the one that took its place.
    fn reached(&self, link: Option<&Link>, online: bool, problem: (String, String)) {
        let mut p = lock(&self.problem);
        if link.is_none_or(|l| !l.stop.load(Ordering::Relaxed)) {
            self.online.store(online, Ordering::Relaxed);
            *p = problem;
        }
    }
    /// Where the state of a folder is, by [`Folder::key`].
    pub fn state_file(&self, key: &str) -> PathBuf {
        self.home.join("folders").join(format!("{key}.db"))
    }
    pub fn common(&self, folder: &str) -> Arc<Mutex<Common>> {
        lock(&self.common).entry(folder.into()).or_default().clone()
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
    pub(crate) fn save(&self, change: impl FnOnce(&mut Config)) -> Result<()> {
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
    /// One attempt at a time to connect with the link of an install command.
    linking: Mutex<()>,
    since: Mutex<Since>,
    /// Whether the server answered at its address in the private network, when that was last tried.
    away_works: Arc<Mutex<Option<bool>>>,
    done: (Mutex<bool>, Condvar),
    /// Whether another version of this program is in its place now.
    updated: AtomicBool,
    /// Locked for as long as this runs, so that there is only one.
    alone: fs::File,
}

/// Smaller files give hardly any space back.
const WORTH_IT: u64 = 4 << 10;
/// What the window offers to choose from. 0 stands for all.
const UNUSED_DAYS: [i64; 3] = [30, 7, 0];

pub(crate) type Reply = std::result::Result<Value, (&'static str, String)>;

pub(crate) fn wrong(e: impl std::fmt::Display) -> (&'static str, String) {
    ("failed", e.to_string())
}

impl Engine {
    /// Starts everything. Returns `None` if an engine is running already.
    pub fn start(home: &Path) -> Result<Option<Arc<Engine>>> {
        Engine::start_as(home, None, chip::of_this_computer())
    }
    /// The same with something else than the chip of this computer.
    pub fn start_with_chip(home: &Path, chip: Arc<dyn Chip>) -> Result<Option<Arc<Engine>>> {
        Engine::start_as(home, None, Some(chip))
    }
    /// The same for everybody on this computer. `public` is a directory that all of them can read.
    pub fn start_for_everyone(home: &Path, public: &Path) -> Result<Option<Arc<Engine>>> {
        Engine::start_as(home, Some(public), chip::of_this_computer())
    }
    fn start_as(
        home: &Path,
        public: Option<&Path>,
        chip: Option<Arc<dyn Chip>>,
    ) -> Result<Option<Arc<Engine>>> {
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
            everyone: public.is_some(),
            config: Mutex::new(managed::as_ordered(Config::load(home)?)),
            pool: Pool::start()?,
            online: AtomicBool::new(false),
            streaming: AtomicBool::new(false),
            news: Newsreel::default(),
            away: Away::new(home),
            proofs: Proofs::new(chip),
            speed: AtomicU64::new(0),
            me: Mutex::new(Value::Null),
            problem: Mutex::default(),
            refresh: AtomicBool::new(false),
            log: Mutex::new(None),
            common: Mutex::default(),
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
            linking: Mutex::new(()),
            since: Mutex::default(),
            away_works: Arc::default(),
            done: (Mutex::new(false), Condvar::new()),
            updated: AtomicBool::new(false),
            alone,
        });
        // What was removed while something went wrong.
        let ours: Vec<String> = lock(&e.shared.config).folders.iter().map(Folder::key).collect();
        cloud::detach_others(&ours);
        e.join();
        e.connect()?;
        crate::control::serve(&e, home, false)?;
        if let Some(p) = public {
            crate::control::serve(&e, p, true)?;
        }
        let w = Arc::downgrade(&e);
        std::thread::Builder::new().name("minder".into()).spawn(move || {
            let mut m = Minder::default();
            while let Some(e) = w.upgrade() {
                e.mind(&mut m);
                drop(e);
                std::thread::sleep(Duration::from_millis(500));
            }
        })?;
        // Apart from the minder, because this may have to wait for the disk or for somebody's own choice.
        if !e.shared.everyone {
            let w = Arc::downgrade(&e);
            std::thread::Builder::new().name("follower".into()).spawn(move || {
                let mut later: Option<Instant> = None;
                while let Some(e) = w.upgrade() {
                    e.welcome();
                    if later.is_none_or(|t| t <= Instant::now()) {
                        later = (!e.agree()).then(|| Instant::now() + Duration::from_secs(30));
                    }
                    drop(e);
                    std::thread::sleep(Duration::from_millis(500));
                }
            })?;
        } else {
            let w = Arc::downgrade(&e);
            std::thread::Builder::new().name("managed".into()).spawn(move || {
                let mut turns = managed::Turns::default();
                while let Some(e) = w.upgrade() {
                    e.mind_managed(&mut turns);
                    drop(e);
                    std::thread::sleep(Duration::from_millis(500));
                }
            })?;
        }
        Ok(Some(e))
    }

    /// Waits until somebody asks the engine to stop.
    pub fn wait(&self) {
        let mut d = lock(&self.done.0);
        while !*d {
            d = self.done.1.wait(d).unwrap_or_else(|e| e.into_inner());
        }
    }
    pub fn home(&self) -> &Path {
        &self.shared.home
    }
    /// Stops in a way that has the system start it again.
    pub fn leave_for_update(&self) {
        self.updated.store(true, Ordering::Relaxed);
        self.leave();
    }
    pub fn is_updated(&self) -> bool {
        self.updated.load(Ordering::Relaxed)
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
        self.shared.away.stop();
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
        lock(&self.shared.common).clear();
        self.shared.streaming.store(false, Ordering::Relaxed);
        *lock(&self.shared.me) = Value::Null;
        self.shared.reached(None, false, ("connecting".into(), String::new()));
        let c = lock(&self.shared.config).clone();
        let Some(s) = &c.server else { return Ok(()) };
        let net = Arc::new(self.net_of(s));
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

    pub(crate) fn net(&self) -> std::result::Result<Arc<Net>, (&'static str, String)> {
        let l = lock(&self.link);
        l.as_ref()
            .map(|l| l.net.clone())
            .ok_or(("not_paired", "This computer is not connected to a server".into()))
    }
    fn net_of(&self, s: &Server) -> Net {
        Net::through(self.rt.clone(), s, self.shared.away.tunnel.clone()).proving(self.shared.proofs.clone())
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
        let carried = shared.pool.carried.load(Ordering::Relaxed);
        m.carried.push_back((now, carried));
        // From when it began to move, and a few seconds back at most.
        while m.carried.len() > 1
            && (now - m.carried[0].0 > Duration::from_secs(8) || m.carried[1].1 == m.carried[0].1)
        {
            m.carried.pop_front();
        }
        let (took, before) = ((now - m.carried[0].0).as_secs_f64(), m.carried[0].1);
        // The first moments say little about the rest.
        let speed = if took < 2.5 { 0.0 } else { (carried - before) as f64 / took };
        shared.speed.store(speed as u64, Ordering::Relaxed);

        let hold = shared.paused() || !shared.online.load(Ordering::Relaxed);
        if m.hold != Some(hold) {
            m.hold = Some(hold);
            shared.pool.hold(hold);
            shared.tell(None, || Msg::Pull);
        }
        let awake = shared.pool.busy() && shared.settings().keep_awake && system::on_mains();
        if m.awake != awake {
            m.awake = awake;
            system::keep_awake(awake);
        }
        let link = lock(&self.link).clone();
        let Some(link) = link else { return };
        self.mind_roads(m, &link);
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
                    // The address in the private network is kept apart, unless it is the only one.
                    let mut home = moved.unwrap_or_default();
                    if home.iter().any(|a| !away::is_private(a)) {
                        home.retain(|a| !away::is_private(a));
                    }
                    if !home.is_empty() {
                        s.addresses = home;
                    }
                }
            });
        }
    }

    /// Joins the private network, if the user wants that.
    fn join(&self) {
        if lock(&self.shared.config).away
            && let Err(e) = self.shared.away.start()
        {
            self.shared.log(format_args!("no access away from home: {e}"));
        }
    }

    /// Goes back to the ordinary address when that can be reached again, and finds out while at home
    /// whether the other one will work.
    fn mind_roads(&self, m: &mut Minder, link: &Arc<Link>) {
        let c = lock(&self.shared.config).clone();
        let Some(s) = c.server else { return };
        let joined = self.shared.away.news.swap(false, Ordering::Relaxed);
        if joined {
            self.shared.log("connected to Tailscale");
            self.hurry();
        }
        let old = |t: Option<Instant>, secs| t.is_none_or(|t| t.elapsed() > Duration::from_secs(secs));
        let home: Vec<String> = s.addresses.iter().filter(|a| !away::is_private(a)).cloned().collect();
        if !away::is_private(&link.net.address()) {
            m.home = None;
        } else if !home.is_empty() && old(m.home, 15) {
            m.home = Some(Instant::now());
            let (shared, link) = (self.shared.clone(), link.clone());
            let nets = home.into_iter().map(|a| {
                let one = Server { addresses: vec![a.clone()], away: None, ..s.clone() };
                (a, self.net_of(&one))
            });
            let nets: Vec<(String, Net)> = nets.collect();
            let _ = std::thread::Builder::new().name("home".into()).spawn(move || {
                if let Some((a, _)) = nets.iter().find(|(_, n)| answers(n)) {
                    link.net.prefer(a);
                    shared.log("the server is on this network again");
                }
            });
        }
        let Some(afar) = s.away.clone() else {
            m.afar = None;
            *lock(&self.away_works) = None;
            return;
        };
        let works = *lock(&self.away_works);
        let secs = match works {
            Some(true) => 3600,
            // Somebody may be waiting to see that it works.
            _ if c.away => 20,
            _ => 300,
        };
        let same = m.afar.as_ref().filter(|(_, a)| *a == afar).map(|(t, _)| *t);
        if joined || old(same, secs) {
            m.afar = Some((Instant::now(), afar.clone()));
            let net = self.net_of(&s).only(afar);
            let works = self.away_works.clone();
            let _ = std::thread::Builder::new().name("afar".into()).spawn(move || {
                let found = answers(&net);
                *lock(&works) = Some(found);
            });
        }
    }

    /// Joins the private network, or leaves it.
    fn set_away(&self, on: Option<bool>) -> Reply {
        let _one = lock(&self.changing);
        let on = on.ok_or(("invalid", "Say whether it should be on or off".to_string()))?;
        *lock(&self.away_works) = None;
        self.shared.save(|c| (c.away, c.away_seen) = (on, true)).map_err(wrong)?;
        if on {
            self.shared.away.start().map_err(wrong)?;
        } else {
            self.shared.away.log_out();
        }
        Ok(json!({}))
    }

    /// Where the user has to sign in, if anywhere. The window opens it.
    fn away_sign_in(&self) -> Reply {
        if !lock(&self.shared.config).away {
            self.set_away(Some(true))?;
        }
        Ok(json!({"url": self.shared.away.sign_in().map_err(wrong)?}))
    }

    fn away(&self, c: &Config) -> Value {
        let address = c.server.as_ref().and_then(|s| s.away.clone());
        if address.is_none() && !c.away {
            return Value::Null;
        }
        let s = self.shared.away.state().unwrap_or_default();
        let used = self.net().is_ok_and(|n| away::is_private(&n.address()));
        json!({
            "address": address, "on": c.away, "seen": c.away_seen, "possible": Away::possible(),
            "state": if c.away { s.state.as_str() } else { "off" }, "account": s.account,
            "expires_at": (s.expires > 0).then_some(s.expires), "trouble": s.trouble,
            "works": *lock(&self.away_works), "used": used && self.shared.online.load(Ordering::Relaxed),
        })
    }

    // ---- What the window and the command line can ask

    /// What every user of a shared computer may ask for. They can do all of it to the files themselves, or
    /// it concerns nobody else. Nothing here says anything about folders that are not theirs.
    pub fn handle_anyone(&self, v: &Value) -> Reply {
        match v["do"].as_str().unwrap_or("") {
            // These speak for everybody. Where IT looks after the computer, that is not up to whoever sits at it.
            "answer" | "ignore" | "ignore_nothing" if self.shared.managed() => Err(managed::locked()),
            "status" => {
                let mut s = self.status();
                s["available"] = json!([]);
                s["server"]["label"] = Value::Null;
                Ok(s)
            }
            "update" => crate::shared::update_self(self).map(|()| json!({})).map_err(wrong),
            // Getting a damaged file from the server changes nothing for anybody else.
            what @ ("rename" | "settle" | "answer" | "mend")
                if !(what == "mend" && v["theirs"] == true)
                    && !self.may_change(v["folder_id"].as_str().unwrap_or("")) =>
            {
                Err(("forbidden", "You may only look at this folder".into()))
            }
            // What an older version holds is no secret from those who can open the file.
            "versions" => {
                let mut a = self.handle(v)?;
                if !self.may_change_at(v) {
                    a["may_restore"] = false.into();
                }
                Ok(a)
            }
            "restore_version" if !self.may_change_at(v) => {
                Err(("forbidden", "You may only look at this folder".into()))
            }
            "restore_version" => self.handle(v),
            "health" | "sync" | "rename" | "settle" | "answer" | "mend" | "ignore" | "ignore_nothing"
            | "check" | "space" | "free_up" => self.handle(v),
            _ => Err(("forbidden", "Only an administrator of this computer can change that".into())),
        }
    }
    /// What the owner of this engine may ask for: the user, or an administrator of a shared computer.
    pub fn handle_owner(&self, v: &Value) -> Reply {
        if self.shared.managed() && !self.may_owner(v) {
            return Err(managed::locked());
        }
        self.handle(v)
    }
    fn may_change(&self, id: &str) -> bool {
        let c = lock(&self.shared.config);
        c.folders.iter().any(|f| f.key() == id && f.everyone.as_ref().is_some_and(|e| e.change))
    }

    fn may_change_at(&self, v: &Value) -> bool {
        self.folder_at(Path::new(v["path"].as_str().unwrap_or(""))).is_some_and(|id| self.may_change(&id))
    }

    pub fn handle(&self, v: &Value) -> Reply {
        let text = |n: &str| v[n].as_str().unwrap_or("").to_string();
        match v["do"].as_str().unwrap_or("") {
            "status" => Ok(self.status()),
            // Only what the icon needs, because it asks every second.
            "health" => {
                let mut h = self.health();
                h["notify"] = self.shared.settings().notifications.into();
                h["roots"] = json!(self.roots());
                Ok(h)
            }
            "away" => self.set_away(v["on"].as_bool()),
            "away_sign_in" => self.away_sign_in(),
            "away_seen" => {
                self.shared.save(|c| c.away_seen = true).map_err(wrong)?;
                Ok(json!({}))
            }
            "set" => self.set(&text("name"), v["on"].as_bool()),
            "versions" => self.versions(Path::new(&text("path"))),
            "restore_version" => self.restore_version(Path::new(&text("path")), &text("version_id")),
            "copy_version" => self.copy_version(Path::new(&text("path")), &text("version_id")),
            "rename" => self.fix(&text("folder_id"), Fix::Rename { path: text("path"), name: text("name") }),
            "settle" => {
                let keep = match v["keep"].as_str() {
                    Some("current") => Keep::Current,
                    Some("copy") => Keep::Copy,
                    Some("both") => Keep::Both,
                    _ => return Err(("invalid", "Choose which one to keep".into())),
                };
                let copy = v["copy"].as_str().map(String::from);
                if copy.is_none() && keep != Keep::Both {
                    return Err(("invalid", "Choose one file".into()));
                }
                self.fix(&text("folder_id"), Fix::Settle { copy, keep })
            }
            "answer" => {
                let (folder, id, allow) = (text("folder_id"), text("hold_id"), v["allow"] == true);
                // Only what was asked about this folder.
                let known = |h: &&Handle| {
                    h.folder.key() == folder && lock(&h.view).questions.iter().any(|q| q.hold_id == id)
                };
                let folder = lock(&self.folders).iter().find(known).map(|h| h.folder.folder_id.clone());
                let folder = folder.ok_or(("not_found", "That is settled already".to_string()))?;
                let body = json!({"answer": if allow { "allow" } else { "undo" }});
                self.net()?.call("POST", &format!("/api/v1/holds/{id}/answer"), &body).map_err(refused)?;
                self.shared.tell(Some(&folder), || Msg::Pull);
                Ok(json!({}))
            }
            "ignore" => self.ignore(v),
            "mend" => {
                let (path, theirs) = (v["path"].as_str().map(String::from), v["theirs"] == true);
                self.fix(&text("folder_id"), Fix::Mend { path, theirs })
            }
            "check" => self.check(),
            "space" => self.space(),
            "free_up" => self.free_up(v["unused_days"].as_i64()),
            "subfolders" => self.subfolders(&text("folder_id"), v["parent"].as_str()),
            "choose_subfolders" => self.choose_subfolders(v),
            "ignore_nothing" => {
                self.shared.save(|c| c.ignored.clear()).map_err(wrong)?;
                Ok(json!({}))
            }
            "free_after" => self.set_free_after(&text("folder_id"), &v["free_after"]),
            "locate" => self.locate(&text("folder_id"), Path::new(&text("path")), &v["place"]),
            "download_again" => self.download_again(&text("folder_id"), &v["place"]),
            "address" => self.move_server(&text("address")),
            "manage" if self.shared.everyone => self.manage(v),
            "pair" => self.pair(&text("link"), v["name"].as_str()),
            "places" => Ok(self.places()),
            "check_place" => {
                let path = text("path");
                self.check_place(Path::new(&path), v["folder_id"].as_str(), v["force"] == true)?;
                Ok(json!({"looked_after": system::looked_after(Path::new(&path))}))
            }
            "add_folder" => self.add_folder(v),
            "browse" => self.browse(&text("folder_id"), v["parent"].as_str()),
            "put_back" => self.put_back(&text("folder_id")),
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

    /// How it goes, in one answer (docs/client.md §6).
    fn health(&self) -> Value {
        let views: Vec<(Folder, View)> =
            lock(&self.folders).iter().map(|h| (h.folder.clone(), lock(&h.view).clone())).collect();
        self.health_of(&views)
    }
    fn health_of(&self, views: &[(Folder, View)]) -> Value {
        let c = lock(&self.shared.config).clone();
        let online = self.shared.online.load(Ordering::Relaxed);
        let problem = lock(&self.shared.problem).clone();
        let paused = self.shared.paused();
        let address = c.server.as_ref().and_then(|s| s.addresses.first()).map_or("", String::as_str);
        let names: Vec<(String, String)> = views.iter().map(|(f, v)| (f.key(), title(f, v))).collect();
        let folders = views.iter().zip(&names).map(|((f, view), (id, name))| health::Folder {
            id,
            name,
            path: f.path.display().to_string(),
            disk: view.cause != "missing" || f.path.ancestors().last().is_some_and(Path::exists),
            view,
        });
        let afar = self.shared.away.state().unwrap_or_default();
        let facts = health::Facts {
            now: now_ms(),
            server: c.server.as_ref().map(|s| health::Server {
                name: &s.name,
                address,
                pinned: s.trust != Trust::Public,
            }),
            paused,
            paused_until: Some(c.paused_until).filter(|t| paused && *t < i64::MAX),
            online,
            problem: (&problem.0, &problem.1),
            network: online || system::has_network(address),
            folders: folders.collect(),
            ignored: &c.ignored,
            away: health::Away {
                there: c.server.as_ref().is_some_and(|s| s.away.is_some()) && Away::possible(),
                on: c.away,
                sign_in: afar.state == "sign_in",
                expires: afar.expires,
                used: online && self.net().is_ok_and(|n| away::is_private(&n.address())),
            },
            speed: self.shared.speed.load(Ordering::Relaxed),
            moved_at: self.shared.news.latest(),
        };
        let how = health::look(&facts, &mut lock(&self.since));
        if c.managed.is_some() { health::locked(how) } else { how }
    }

    fn status(&self) -> Value {
        let c = lock(&self.shared.config).clone();
        let me = lock(&self.shared.me).clone();
        let paused = self.shared.paused();
        let (mut folders, mut moving) = (Vec::new(), Vec::new());
        let views: Vec<(Folder, View)> =
            lock(&self.folders).iter().map(|h| (h.folder.clone(), lock(&h.view).clone())).collect();
        let health = self.health_of(&views);
        // What has a place of its own here is not left out.
        let elsewhere = |i: &str| c.folders.iter().any(|f| f.top.as_ref().is_some_and(|t| t.id == i));
        for (f, v) in views {
            moving.extend(v.moving.iter().map(|m| {
                let way = if m.up { "up" } else { "down" };
                json!({"folder": title(&f, &v), "path": m.path, "way": way, "size": m.size, "moved": m.moved})
            }));
            if !v.reading_now.is_empty() {
                moving.push(json!({"folder": title(&f, &v), "path": v.reading_now, "way": "read"}));
            }
            let issues: Vec<Value> = v
                .issues
                .iter()
                .take(200)
                .map(|i| json!({"issue": i.issue, "path": i.path, "detail": i.detail}))
                .collect();
            folders.push(json!({
                // The window names a folder by its key. For most of them it is the server's ID.
                "folder_id": f.key(), "name": title(&f, &v), "path": f.path, "part": f.top.is_some(),
                "role": self.shared.role(&f.folder_id), "state": v.state, "reason": v.reason, "cause": v.cause,
                "issues": issues, "issue_count": v.issues.len(), "reading": v.reading, "synced_at": v.synced_at,
                "free_after": self.shared.free_after(&f.key()), "left_out": f.skip.iter().filter(|i| !elsewhere(i)).count(), "files": v.files, "bytes": v.bytes, "up": v.progress.up, "up_bytes": v.progress.up_bytes,
                "down": v.progress.down, "down_bytes": v.progress.down_bytes, "on_demand": v.on_demand,
                "check": {
                    "running": v.check.running.map(|(done, all)| json!({"done": done, "all": all, "by_hand": v.check.by_hand})),
                    "last": v.check.last,
                },
            }));
        }
        let mine =
            |f: &Value| c.folders.iter().any(|m| m.top.is_none() && f["folder_id"] == m.folder_id.as_str());
        let available: Vec<Value> =
            me["access"].as_array().into_iter().flatten().filter(|f| !mine(f)).cloned().collect();
        let (code, words) = lock(&self.shared.problem).clone();
        let online = self.shared.online.load(Ordering::Relaxed);
        json!({
            "version": VERSION, "managed": c.managed.is_some(),
            "server": c.server.as_ref().map(|s| json!({
                "name": s.name, "address": s.addresses.first(), "label": s.label
            })),
            "connection": {"state": if online { "online" } else { code.as_str() }, "detail": words},
            "paused": paused, "paused_until": (paused && c.paused_until < i64::MAX).then_some(c.paused_until),
            "folders": folders, "available": available, "news": self.shared.news.json(50),
            "computer": system::computer_name(), "health": health, "moving": moving,
            "settings": c.settings, "same_settings": me["settings"].is_object().then_some(!c.own_settings), "away": self.away(&c),
            "speed": self.shared.speed.load(Ordering::Relaxed),
        })
    }

    fn pair(&self, link: &str, name: Option<&str>) -> Reply {
        let _one = lock(&self.changing);
        let l = pairing::parse(link).map_err(|e| ("link", e))?;
        let judge = Judge::new(l.trust.clone());
        let old = lock(&self.shared.config).clone();
        let connect = |token: &str| {
            let tunnel = self.shared.away.tunnel.clone();
            Net::new(self.rt.clone(), judge.clone(), vec![l.address.clone()], token, tunnel)
                .proving(self.shared.proofs.clone())
        };
        let name =
            name.map(str::trim).filter(|n| !n.is_empty()).map_or_else(system::computer_name, String::from);
        let mut body = json!({"kind": "sync", "name": name, "platform": system::platform(), "app_version": VERSION, "shared": self.shared.everyone});
        // The device from before has no way to take itself off the server's list. A server that asks for the
        // chip knows this parameter.
        let same = |s: &&Server| {
            s.trust == l.trust && (s.trust != Trust::Public || s.addresses.contains(&l.address))
        };
        let strange = lock(&self.shared.problem).0 == "chip_wrong";
        if let Some(s) = old.server.as_ref().filter(same).filter(|_| strange) {
            body["replaces"] = s.token.as_str().into();
        }
        // This is all that a one-time link is good for, so everything else is asked afterwards.
        let d = connect(&l.secret).call("POST", "/api/v1/devices", &body).map_err(refused)?;
        let (Some(id), Some(token)) = (d["device_id"].as_str(), d["token"].as_str()) else {
            return Err((
                "failed",
                "The server's answer was lost on the way. Try again with a new link".into(),
            ));
        };
        let net = connect(token);
        let me = net.call("GET", "/api/v1/self", &Value::Null).map_err(|f| {
            // Otherwise every attempt would leave another computer in the server's list.
            if f.code() == "chip_required" {
                let _ = net.call("DELETE", &format!("/api/v1/devices/{id}"), &Value::Null);
            }
            refused(f)
        })?;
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
            away: me["away"]["address"].as_str().map(String::from),
            trust: judge.trust(),
            device_id: id.into(),
            token: token.into(),
            label: me["label"].as_str().unwrap_or("").into(),
        };
        for f in &old.folders {
            if folder::owner(&f.path).is_some_and(|o| o.0 == f.key()) {
                let _ = folder::claim(&f.path, &f.key(), id);
            }
        }
        self.shared
            .save(|c| {
                c.server = Some(server);
                if !same {
                    c.known = None;
                    c.unsent.clear();
                }
            })
            .map_err(wrong)?;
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
            let everyone = crate::shared::default_place(&file_name(f["name"].as_str().unwrap_or("Folder")));
            json!({"folder_id": f["folder_id"], "name": f["name"], "role": f["role"], "path": dir, "everyone": everyone})
        };
        let folders: Vec<Value> = status["available"].as_array().into_iter().flatten().map(suggest).collect();
        let personal: Vec<Value> = system::personal()
            .into_iter()
            .map(|(kind, path)| {
                let server_name = personal_name(kind, &label);
                let there = status["available"].as_array().into_iter().flatten().find(|f| f["name"] == server_name.as_str());
                let problem = self.check_place(&path, None, false).err();
                json!({
                    "kind": kind, "path": path, "name": server_name, "folder_id": there.map(|f| &f["folder_id"]),
                    "problem": problem.as_ref().map(|p| &p.1), "problem_code": problem.as_ref().map(|p| p.0),
                    "looked_after": system::looked_after(&path), "network": system::on_network(&path),
                })
            })
            .collect();
        json!({"folders": folders, "personal": personal, "root": root, "can_create": self.can_create(), "backup_programs": system::backup_programs()})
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
        let me = self
            .net_of(&Server { token: key.into(), ..server })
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
                    format!("{} is there already, and one folder cannot be inside another", f.title()),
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
        if self.shared.everyone && crate::shared::is_private(path) {
            return no("place", "That belongs to one user or to programs. Choose a place for everybody");
        }
        for dir in path.ancestors().skip(1) {
            // Trove's own directory in a shared folder is closed, which is an answer too.
            let there = dir.join(".trove").join("root").try_exists();
            if there.unwrap_or_else(|e| e.kind() == std::io::ErrorKind::PermissionDenied) {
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

    /// The folders of the server that this computer has not heard of, as IDs and names. `None` if it never
    /// looked, or cannot know.
    fn newcomers(&self) -> Option<Vec<(String, String)>> {
        let me = lock(&self.shared.me).clone();
        let all = me["access"].as_array()?;
        let c = lock(&self.shared.config);
        let new = |id: &str| {
            c.known.as_ref().is_none_or(|k| !k.contains(id)) && !c.folders.iter().any(|f| f.folder_id == id)
        };
        let one = |f: &Value| Some((f["folder_id"].as_str()?.to_string(), f["name"].as_str()?.to_string()));
        Some(all.iter().filter_map(one).filter(|(id, _)| new(id)).collect())
    }

    /// Brings folders here that are new on the server (docs/client.md §7). Each gets one try. What does not
    /// work, or what the user stops later, is only offered from then on.
    fn welcome(&self) {
        let first = lock(&self.shared.config).known.is_none();
        if !first && self.newcomers().is_none_or(|n| n.is_empty()) {
            return;
        }
        // Whoever adds a folder of their own right now is not disturbed.
        let _one = lock(&self.changing);
        let Some(new) = self.newcomers() else { return };
        let first = lock(&self.shared.config).known.is_none();
        let ids: Vec<String> = new.iter().map(|n| n.0.clone()).collect();
        if (new.is_empty() && !first)
            || self.shared.save(|c| c.known.get_or_insert_default().extend(ids)).is_err()
            || first
            || !self.wants_new_folders()
        {
            return;
        }
        let label = lock(&self.shared.config).server.as_ref().map(|s| s.label.clone()).unwrap_or_default();
        for (id, name) in new {
            // Another computer's Documents belong into the Documents here, which only the user can decide.
            if system::personal().iter().any(|(kind, _)| name == personal_name(kind, &label)) {
                continue;
            }
            if crate::shared::has(&id) {
                continue;
            }
            if let Err((_, e)) = self.bring(&id, &name) {
                self.shared.log(format_args!("{name} is new on the server, but could not be added: {e}"));
            }
        }
    }

    /// The setting as it is going to be: what another computer changed may have arrived with the news of the
    /// folders, and count for them already.
    fn wants_new_folders(&self) -> bool {
        let theirs = lock(&self.shared.me)["settings"]["values"]["new_folders"].as_bool();
        let c = lock(&self.shared.config);
        let ours = c.own_settings || c.unsent.contains("new_folders");
        theirs.filter(|_| !ours).unwrap_or(c.settings.new_folders)
    }

    /// Adds a folder at the usual place, or beside it if there is something already.
    fn bring(&self, id: &str, name: &str) -> Reply {
        let (root, name) = (system::user_dir().join("Trove"), file_name(name));
        let free = |p: &PathBuf| match fs::read_dir(p) {
            Ok(mut d) => d.next().is_none(),
            Err(e) => e.kind() == std::io::ErrorKind::NotFound && fs::symlink_metadata(p).is_err(),
        };
        let names = std::iter::once(name.clone()).chain((2..100).map(|n| format!("{name} ({n})")));
        let path = names.map(|n| root.join(n)).find(free);
        let path = path.ok_or(("place", format!("{} is full of folders with this name", root.display())))?;
        let done = self.add(&json!({"folder_id": id, "path": path}));
        if done.is_err() {
            // Only goes if it is empty.
            let _ = fs::remove_dir(&path);
        }
        done
    }

    /// Connects a folder of the server to a directory here. With `create`, makes it on the server first.
    fn add_folder(&self, v: &Value) -> Reply {
        let _one = lock(&self.changing);
        self.add(v)
    }
    fn add(&self, v: &Value) -> Reply {
        let net = self.net()?;
        let path = PathBuf::from(v["path"].as_str().unwrap_or(""));
        let free_after = days(&v["free_after"])?;
        // Whether it was the very same part before shows only later, so that is asked about.
        let whole = v["folder_id"].as_str().filter(|_| v["into"].is_null());
        self.check_place(&path, whole, v["force"] == true)?;
        fs::create_dir_all(&path).map_err(|e| ("place", format!("The folder cannot be made there: {e}")))?;
        let everyone = self.open_for_all(&path, &id_or_empty(v), &v["place"])?;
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
                        self.net_of(&Server { token: k, ..server }).call("POST", "/api/v1/folders", &body)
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
        let top = self.find_top(&net, &id, &v["into"])?;
        let mut f =
            Folder { folder_id: id, name, path, on_demand: true, everyone: None, skip: BTreeSet::new(), top };
        let others: Vec<Folder> = {
            let c = lock(&self.shared.config);
            c.folders.iter().filter(|o| o.folder_id == f.folder_id).cloned().collect()
        };
        if let Some(o) = others.iter().find(|o| o.key() == f.key()) {
            return Err((
                "place",
                format!("{} is on this computer already, at {}", o.title(), o.path.display()),
            ));
        }
        // What has a place of its own here is not in this one too.
        f.skip = others.iter().filter_map(|o| Some(o.top.as_ref()?.id.clone())).collect();
        let key = f.key();
        let device =
            lock(&self.shared.config).server.as_ref().map(|s| s.device_id.clone()).unwrap_or_default();
        // What was remembered from an earlier time is of no use, because the directory may be another.
        self.forget_state(&key);
        folder::claim(&f.path, &key, &device)
            .map_err(|e| ("place", format!("Trove cannot write there: {e}")))?;
        // The role was not known before.
        f.everyone = everyone.map(|e| Everyone {
            change: self.shared.role(&f.folder_id).as_deref() != Some("viewer"),
            free_after,
            ..e
        });
        self.shared.save(|c| c.folders.push(f.clone())).map_err(wrong)?;
        self.shared.log(format_args!("added {} at {}", f.title(), f.path.display()));
        self.open_folder(f.clone(), net).map_err(wrong)?;
        if let Some(t) = &f.top {
            for o in others {
                self.set_skip(&o.key(), |s| s.extend([t.id.clone()]))?;
            }
        }
        Ok(self.status())
    }

    /// The directory of a folder that a place on this computer is going to stand for, if it is not all of it:
    /// one that is there, by its ID, or one by its path, which is made if need be.
    fn find_top(
        &self,
        net: &Net,
        folder: &str,
        into: &Value,
    ) -> std::result::Result<Option<Top>, (&'static str, String)> {
        let at = format!("/api/v1/folders/{folder}/entries");
        let e = match (into["id"].as_str(), into["path"].as_str().map(|p| p.trim_matches('/'))) {
            _ if into.is_null() => return Ok(None),
            _ if self.shared.everyone => {
                return Err(("invalid", "Only a whole folder can be there for everyone".into()));
            }
            (Some(id), _) => net.call("GET", &format!("{at}/{id}"), &Value::Null),
            (None, Some("")) => return Ok(None),
            (None, Some(path)) => net.call("POST", &at, &json!({ "path": path })),
            (None, None) => return Err(("invalid", "Choose a folder on the server".into())),
        };
        let e = e.map_err(refused)?;
        let path = e["path"].as_str().unwrap_or("").trim_matches('/').to_string();
        match e["entry_id"].as_str() {
            Some(id) if e["type"] == "dir" && e["deleted_at"].is_null() => {
                Ok(Some(Top { id: id.into(), path }))
            }
            _ => Err(("not_found", "This folder is not on the server any more".into())),
        }
    }

    /// The directories that the server has in a directory of one of its folders, whether that is on this
    /// computer or not.
    fn browse(&self, folder: &str, parent: Option<&str>) -> Reply {
        let net = self.net()?;
        let c = lock(&self.shared.config).clone();
        let here = |id: &str| {
            let same = |f: &&Folder| f.folder_id == folder && f.top.as_ref().is_some_and(|t| t.id == id);
            c.folders.iter().find(same).map(|f| f.path.clone())
        };
        let (mut all, mut page) = (Vec::new(), String::new());
        // Far more than anybody looks through. It is only a stop for a server that never comes to an end.
        for _ in 0..200 {
            let mut at = format!("/api/v1/folders/{folder}/entries?limit=1000");
            if let Some(p) = parent {
                at += &format!("&parent_id={p}");
            }
            if !page.is_empty() {
                at += &format!("&page={}", in_url(&page));
            }
            let v = net.call("GET", &at, &Value::Null).map_err(refused)?;
            for e in v["items"].as_array().into_iter().flatten().filter(|e| e["type"] == "dir") {
                let id = e["entry_id"].as_str().unwrap_or("");
                all.push(json!({"id": id, "name": e["name"], "path": e["path"], "here": here(id)}));
            }
            match v["next"].as_str() {
                Some(n) => page = n.into(),
                None => break,
            }
        }
        Ok(json!({ "directories": all }))
    }

    /// Has the server bring back the directory that a place here stands for, with what was deleted with it.
    fn put_back(&self, key: &str) -> Reply {
        let f = lock(&self.shared.config).folders.iter().find(|f| f.key() == key).cloned();
        let Some((id, Some(t))) = f.map(|f| (f.folder_id, f.top)) else {
            return Err(("not_found", "This folder is not synced here".into()));
        };
        let at = format!("/api/v1/folders/{id}/entries/{}/restore", t.id);
        self.net()?.call("POST", &at, &json!({})).map_err(refused)?;
        self.shared.tell(Some(&id), || Msg::Pull);
        Ok(json!({}))
    }

    /// In the engine that works for everybody, takes a directory that an administrator has prepared
    /// ([`crate::shared`]). Its permissions come first, so that nobody can meddle with what Trove keeps in it.
    fn open_for_all(
        &self,
        path: &Path,
        id: &str,
        place: &Value,
    ) -> std::result::Result<Option<Everyone>, (&'static str, String)> {
        if !self.shared.everyone {
            return Ok(None);
        }
        let gone = |e: std::io::Error| ("place", format!("Trove cannot use this folder for everybody: {e}"));
        let mut real = trove_engine::realfs::RealFs::open(path).map_err(gone)?;
        let here = real.place().map_err(gone)?;
        if json!(here) != *place {
            return Err(("place", "Another folder is in its place now. Try again".into()));
        }
        let change = self.shared.role(id).as_deref() != Some("viewer");
        real.share(change).map_err(gone)?;
        Ok(Some(Everyone { place: here, change, done: false, free_after: self.shared.free_after(id) }))
    }

    fn open_folder(&self, f: Folder, net: Arc<Net>) -> Result<()> {
        let h = Handle::start(self.shared.clone(), net, f)?;
        lock(&self.shared.tells).insert(h.folder.key(), h.sender());
        lock(&self.folders).push(h);
        Ok(())
    }

    /// Has the folder's own thread settle a problem, and waits for how that went.
    fn fix(&self, id: &str, f: Fix) -> Reply {
        let (tell, hear) = mpsc::channel();
        let to = lock(&self.shared.tells).get(id).cloned();
        let to = to.ok_or(("not_found", "This folder is not synced here".to_string()))?;
        to.send(Msg::Fix(f, tell)).map_err(wrong)?;
        // It may be in the middle of something else.
        match hear.recv_timeout(Duration::from_secs(120)) {
            Ok(done) => done.map(|()| json!({})).map_err(|e| ("failed", e)),
            Err(_) => Err(("busy", "Trove is busy with this folder. Try again in a moment".into())),
        }
    }

    /// The directories that the server has in a directory of a folder, to choose which ones to sync here.
    fn subfolders(&self, id: &str, parent: Option<&str>) -> Reply {
        let c = lock(&self.shared.config).clone();
        let f = c.folders.iter().find(|f| f.key() == id);
        let f = f.ok_or(("not_found", "This folder is not synced here".to_string()))?;
        let all = Sql::open_to_read(&self.shared.state_file(id))
            .and_then(|s| s.with_top(f.top.as_ref().map(|t| t.id.clone())).subfolders(parent))
            .map_err(wrong)?;
        // Some have a place of their own on this computer.
        let place = |s: &Subfolder| {
            c.folders.iter().find(|o| o.top.as_ref().is_some_and(|t| t.id == s.id)).map(|o| o.path.clone())
        };
        let one = |s: &Subfolder| json!({"id": s.id, "name": s.name, "sync": !f.skip.contains(&s.id), "more": s.more, "files": s.files, "bytes": s.bytes, "place": place(s)});
        Ok(json!({"subfolders": all.iter().map(one).collect::<Vec<_>>()}))
    }

    /// Leaves out the directories in `leave_out`, and syncs the ones in `sync` again. Others stay as they are.
    fn choose_subfolders(&self, v: &Value) -> Reply {
        let _one = lock(&self.changing);
        let id = v["folder_id"].as_str().unwrap_or("");
        let ids = |n: &str| -> Vec<String> {
            v[n].as_array().into_iter().flatten().filter_map(|i| i.as_str().map(String::from)).collect()
        };
        let (leave_out, sync) = (ids("leave_out"), ids("sync"));
        let elsewhere: Vec<String> = {
            let c = lock(&self.shared.config);
            c.folders.iter().filter_map(|f| Some(f.top.as_ref()?.id.clone())).collect()
        };
        self.set_skip(id, |skip| {
            skip.retain(|i| !sync.contains(i) || elsewhere.contains(i));
            skip.extend(leave_out);
        })
    }

    /// Changes which directories a folder leaves out, by [`Folder::key`].
    fn set_skip(&self, id: &str, change: impl FnOnce(&mut BTreeSet<String>)) -> Reply {
        let mut new = None;
        self.shared
            .save(|c| {
                if let Some(f) = c.folders.iter_mut().find(|f| f.key() == id) {
                    change(&mut f.skip);
                    new = Some(f.skip.clone());
                }
            })
            .map_err(wrong)?;
        let new = new.ok_or(("not_found", "This folder is not synced here".to_string()))?;
        lock(&self.folders)
            .iter_mut()
            .filter(|h| h.folder.key() == id)
            .for_each(|h| h.folder.skip = new.clone());
        if let Some(t) = lock(&self.shared.tells).get(id) {
            let _ = t.send(Msg::Skip(new));
        }
        Ok(json!({}))
    }

    /// Compares everything and tries again what failed, and then reads every file that is here.
    fn check(&self) -> Reply {
        self.hurry();
        self.shared.tell(None, || Msg::Now);
        if lock(&self.folders).is_empty() {
            return Ok(json!({}));
        }
        if self.shared.paused() {
            return Err(("paused", "Trove is paused. Resume first, and then check".into()));
        }
        if !self.shared.online.load(Ordering::Relaxed) {
            return Err((
                "offline",
                "Your server cannot be reached, so there is nothing to compare with".into(),
            ));
        }
        self.shared.tell(None, || Msg::Check);
        Ok(json!({}))
    }

    /// The disks of all on-demand folders, with the IDs of the folders.
    fn lent(&self) -> Vec<(String, Arc<Disk>)> {
        let all: Vec<(String, Sender<Msg>)> =
            lock(&self.shared.tells).iter().map(|(id, t)| (id.clone(), t.clone())).collect();
        let ask = |(id, to): (String, Sender<Msg>)| {
            let (tell, hear) = mpsc::channel();
            to.send(Msg::Lend(tell)).ok()?;
            Some((id, hear))
        };
        let asked: Vec<_> = all.into_iter().filter_map(ask).collect();
        let until = Instant::now() + Duration::from_secs(30);
        let wait = |(id, hear): (String, mpsc::Receiver<Arc<Disk>>)| {
            Some((id, hear.recv_timeout(until.saturating_duration_since(Instant::now())).ok()?))
        };
        asked.into_iter().filter_map(wait).collect()
    }

    /// How much space files take that could be online only, by how long they were not used.
    fn space(&self) -> Reply {
        let (mut disks, mut sums) = (HashMap::new(), [(0u64, 0u64); 3]);
        let now = now_ms();
        for (_, d) in self.lent() {
            if let (Ok(place), Ok((free, total))) = (d.real.place(), d.real.free_bytes()) {
                disks.insert(place.0, json!({"free": free, "total": total}));
            }
            for (used, size, _) in d.unused(0, WORTH_IT) {
                for (days, sum) in UNUSED_DAYS.iter().zip(&mut sums) {
                    if now - used >= days * 86_400_000 {
                        *sum = (sum.0 + 1, sum.1 + size);
                    }
                }
            }
        }
        let unused = UNUSED_DAYS.iter().zip(sums);
        Ok(json!({
            "disks": disks.into_values().collect::<Vec<Value>>(),
            "unused": unused.map(|(d, (n, b))| json!({"days": d, "files": n, "bytes": b})).collect::<Vec<Value>>(),
        }))
    }

    /// Makes files online only that were not used for some days. Says `more` if it did not get to the end in
    /// the time that whoever asked is willing to wait.
    fn free_up(&self, days: Option<i64>) -> Reply {
        let days = days.filter(|d| (0..100_000).contains(d));
        let days = days.ok_or(("invalid", "Say for how many days they were not used".to_string()))?;
        let until = Instant::now() + Duration::from_secs(60);
        let mut sum = Freed::default();
        for (id, d) in self.lent() {
            let saved = Sql::open_to_read(&self.shared.state_file(&id)).map_err(wrong)?;
            d.free_unused(days * 86_400_000, WORTH_IT, &saved, until, &mut sum);
        }
        let Freed { files, bytes, busy, more } = sum;
        self.shared.log(format_args!("freed {bytes} bytes of {files} files, because somebody asked for it"));
        Ok(json!({"files": files, "bytes": bytes, "busy": busy, "more": more && files > 0}))
    }

    /// Chooses how long files that nobody uses stay in a folder for everybody. The folder looks at it once a
    /// minute.
    fn set_free_after(&self, id: &str, v: &Value) -> Reply {
        let _one = lock(&self.changing);
        let (after, mut found) = (days(v)?, false);
        self.shared
            .save(|c| {
                for e in c.folders.iter_mut().filter(|f| f.key() == id).filter_map(|f| f.everyone.as_mut()) {
                    (e.free_after, found) = (after, true);
                }
            })
            .map_err(wrong)?;
        if !found {
            return Err(("not_found", "This folder is not here for everyone".into()));
        }
        Ok(self.status())
    }

    /// Says nothing more about a problem that the user knows of.
    fn ignore(&self, v: &Value) -> Reply {
        let id = v["folder_id"].as_str().unwrap_or("");
        let mut keys = Vec::new();
        for h in lock(&self.folders).iter().filter(|h| h.folder.key() == id) {
            let same = |i: &&trove_engine::Issue| {
                v["issue"] == i.issue
                    && (v["path"].is_null() || v["path"] == i.path.as_str())
                    && (v["detail"].is_null() || v["detail"] == i.detail.as_str())
            };
            keys.extend(lock(&h.view).issues.iter().filter(same).map(|i| health::ignored(id, i)));
        }
        self.shared.save(|c| c.ignored.extend(keys)).map_err(wrong)?;
        Ok(json!({}))
    }

    /// Stops a folder, changes something about it, and starts it again.
    fn reopen(
        &self,
        id: &str,
        change: impl FnOnce(&mut Folder) -> std::result::Result<(), (&'static str, String)>,
    ) -> Reply {
        let net = self.net()?;
        let folder = lock(&self.shared.config).folders.iter().find(|f| f.key() == id).cloned();
        let mut folder = folder.ok_or(("not_found", "This folder is not synced here".to_string()))?;
        let old = {
            let mut all = lock(&self.folders);
            all.iter().position(|h| h.folder.key() == id).map(|i| all.remove(i))
        };
        // Waits for its thread.
        drop(old);
        let mut new = folder.clone();
        let done = change(&mut new).and_then(|()| {
            self.shared
                .save(|c| c.folders.iter_mut().filter(|f| f.key() == id).for_each(|f| *f = new.clone()))
                .map_err(wrong)?;
            folder = new;
            Ok(())
        });
        self.open_folder(folder, net).map_err(wrong)?;
        let order: Vec<String> = lock(&self.shared.config).folders.iter().map(Folder::key).collect();
        lock(&self.folders).sort_by_key(|h| order.iter().position(|o| *o == h.folder.key()));
        done?;
        Ok(self.status())
    }

    /// Turns one of the settings on or off, here and on the user's other computers.
    fn set(&self, name: &str, on: Option<bool>) -> Reply {
        let _one = lock(&self.changing);
        let on = on.ok_or(("invalid", "Say whether it should be on or off".to_string()))?;
        if name == "same_settings" {
            // Whoever joins the others takes what they have.
            self.shared.save(|c| (c.own_settings, c.unsent) = (!on, BTreeSet::new())).map_err(wrong)?;
            return Ok(json!({}));
        }
        let mut s = self.shared.settings();
        if !s.put(name, on) {
            return Err(("invalid", format!("There is no setting \"{name}\"")));
        }
        self.apply(s, Some(name))?;
        Ok(json!({}))
    }

    /// Goes by other settings from now on. `mine` is the one that somebody changed on this computer.
    fn apply(&self, s: Settings, mine: Option<&str>) -> std::result::Result<(), (&'static str, String)> {
        let old = self.shared.settings();
        if s == old {
            return Ok(());
        }
        for n in Settings::NAMES.iter().filter(|n| s.get(n) != old.get(n)) {
            self.shared.log(format_args!("{n} is {}", if s.get(n) == Some(true) { "on" } else { "off" }));
        }
        let frees = s.storage_sense != old.storage_sense;
        self.shared
            .save(|c| {
                c.settings = s;
                if !c.own_settings && !self.shared.everyone {
                    c.unsent.extend(mine.map(String::from));
                }
            })
            .map_err(wrong)?;
        if frees {
            // Windows learns about it when a folder is opened.
            let all = lock(&self.shared.config).folders.clone();
            for f in all.iter().filter(|f| f.on_demand) {
                self.reopen(&f.key(), |_| Ok(()))?;
            }
        }
        Ok(())
    }

    /// Keeps the settings the same on all of the user's computers (docs/client.md §12). The latest change of
    /// each one counts. Returns whether the server took everything.
    fn agree(&self) -> bool {
        if !self.shared.online.load(Ordering::Relaxed) {
            return true;
        }
        let theirs = lock(&self.shared.me)["settings"].clone();
        let c = lock(&self.shared.config).clone();
        // An older server does not know them.
        if c.own_settings || !theirs.is_object() {
            return true;
        }
        let given = |n: &str| theirs["values"][n].as_bool();
        let usual = Settings::default();
        // What somebody changed before the server knew any settings counts too.
        let ours =
            |n: &&&str| c.unsent.contains(**n) || (given(n).is_none() && c.settings.get(n) != usual.get(n));
        if let Some(n) = Settings::NAMES.iter().find(ours) {
            let (Ok(net), Some(on)) = (self.net(), c.settings.get(n)) else { return true };
            let answer = net.call("PUT", &format!("/api/v1/self/settings/{n}"), &json!({ "on": on }));
            let Ok(now) = answer else { return false };
            let _one = lock(&self.changing);
            let mut me = lock(&self.shared.me);
            // Unless this is about another server by now.
            if self.net().is_ok_and(|n| Arc::ptr_eq(&n, &net)) && me.is_object() {
                // Somebody else's later change may have come in meanwhile.
                if now["version"].as_i64() >= me["settings"]["version"].as_i64() {
                    me["settings"] = now;
                }
                drop(me);
                let sent = |c: &mut Config| {
                    if c.settings.get(n) == Some(on) {
                        c.unsent.remove(*n);
                    }
                };
                return self.shared.save(sent).is_ok();
            }
            return true;
        }
        let differs = |n: &&str| given(n).is_some_and(|on| c.settings.get(n) != Some(on));
        if !Settings::NAMES.iter().any(differs) {
            return true;
        }
        let _one = lock(&self.changing);
        // Both may have changed while this waited.
        let theirs = lock(&self.shared.me)["settings"].clone();
        let c = lock(&self.shared.config).clone();
        let mut s = c.settings.clone();
        for n in Settings::NAMES.iter().filter(|n| !c.own_settings && !c.unsent.contains(**n)) {
            if let Some(on) = theirs["values"][n].as_bool() {
                s.put(n, on);
            }
        }
        self.apply(s, None).is_ok()
    }

    /// The user moved a folder, and says where it is now.
    fn locate(&self, id: &str, path: &Path, place: &Value) -> Reply {
        let _one = lock(&self.changing);
        match folder::owner(path) {
            Some((f, Some(_))) if f == id => {}
            _ => {
                return Err((
                    "place",
                    "That is not the folder Trove was syncing. Choose the folder itself, not one inside or around it. If it is gone, use “Download it again”".into(),
                ));
            }
        }
        let device = lock(&self.shared.config).server.as_ref().map(|s| s.device_id.clone());
        self.reopen(id, |f| {
            f.everyone = self.open_for_all(path, id, place)?;
            folder::claim(path, id, &device.unwrap_or_default())
                .map_err(|e| ("place", format!("Trove cannot write there: {e}")))?;
            f.path = path.into();
            Ok(())
        })
    }

    /// Starts over with a folder whose directory is gone. Nothing is deleted on the server.
    fn download_again(&self, id: &str, place: &Value) -> Reply {
        let _one = lock(&self.changing);
        let device =
            lock(&self.shared.config).server.as_ref().map(|s| s.device_id.clone()).unwrap_or_default();
        self.reopen(id, |f| {
            match folder::owner(&f.path) {
                // It came back meanwhile.
                Some((o, Some(_))) if o == id => return Ok(()),
                Some(_) => return Err(("in_use", "Another folder is in its place now".into())),
                None => {}
            }
            // What was here before is forgotten first, so that nothing looks like a deletion.
            self.forget_state(id);
            let no = |e| ("place", format!("The folder cannot be made there: {e}"));
            fs::create_dir_all(&f.path).map_err(no)?;
            f.everyone = self.open_for_all(&f.path, id, place)?;
            folder::claim(&f.path, id, &device).map_err(no)?;
            Ok(())
        })
    }

    /// The same server is somewhere else now. Its key proves that it is the same one.
    fn move_server(&self, typed: &str) -> Reply {
        let _one = lock(&self.changing);
        let (address, _) = pairing::page(typed, "").map_err(|e| ("address", e))?;
        let server = lock(&self.shared.config).server.clone();
        let server = server.ok_or(("not_paired", "Connect to a server first".to_string()))?;
        if server.trust == Trust::Public {
            return Err(("address", "Use “Connect again” with the new address".into()));
        }
        let probe = Server { addresses: vec![address.clone()], away: None, ..server };
        self.net_of(&probe).call("GET", "/api/v1/self", &Value::Null).map_err(|f| match f {
            Fail::Stranger => ("stranger", "Another server answers at that address, and not yours".into()),
            Fail::Offline(_) => ("offline", format!("Nothing answers at {address}. Check the address")),
            f => refused(f),
        })?;
        self.shared
            .save(|c| {
                if let Some(s) = &mut c.server {
                    s.addresses.retain(|a| *a != address);
                    s.addresses.insert(0, address.clone());
                }
            })
            .map_err(wrong)?;
        self.connect().map_err(wrong)?;
        Ok(self.status())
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
            all.iter().position(|h| h.folder.key() == id).map(|i| all.remove(i))
        };
        lock(&self.shared.tells).remove(id);
        let folder = lock(&self.shared.config).folders.iter().find(|f| f.key() == id).cloned();
        drop(handle);
        if let Some(f) = folder {
            self.shared
                .save(|c| {
                    c.folders.retain(|f| f.key() != id);
                    // It does not come back by itself.
                    c.known.get_or_insert_default().insert(f.folder_id.clone());
                })
                .map_err(wrong)?;
            // Only now, because this takes files away that are online only, and nobody may take that for a
            // deletion.
            self.forget_state(id);
            lock(&self.shared.common(&f.folder_id)).leave(id);
            self.detach(&f);
            if folder::owner(&f.path).is_some_and(|o| o.0 == id) {
                unclaim(&f.path);
            }
            self.shared.log(format_args!("removed {}", f.title()));
        }
        Ok(self.status())
    }

    fn detach(&self, f: &Folder) {
        if let Err(e) = cloud::detach(&f.path, &f.key()) {
            self.shared.log(format_args!("{} stays an on-demand folder: {e}", f.title()));
        }
    }

    /// Forgets the server. All files stay, except those that are online only.
    fn disconnect(&self) -> Reply {
        // First, or its folders would come back.
        self.shared.save(|c| c.managed = None).map_err(wrong)?;
        let ids: Vec<String> = lock(&self.shared.config).folders.iter().map(Folder::key).collect();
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
        // The settings are about this computer, whatever server comes next.
        self.shared
            .save(|c| {
                *c =
                    Config { settings: c.settings.clone(), own_settings: c.own_settings, ..Config::default() }
            })
            .map_err(wrong)?;
        self.shared.away.log_out();
        self.connect().map_err(wrong)?;
        Ok(self.status())
    }
}

/// A number of days, or `null` for never.
fn days(v: &Value) -> std::result::Result<Option<u32>, (&'static str, String)> {
    match v.as_u64() {
        Some(d @ 0..=3650) => Ok(Some(d as u32)),
        None if v.is_null() => Ok(None),
        _ => Err(("invalid", "Say after how many days, up to 3650".into())),
    }
}
fn id_or_empty(v: &Value) -> String {
    v["folder_id"].as_str().unwrap_or("").into()
}

/// Takes Trove's own directory away again, except for files that only exist there.
fn unclaim(dir: &Path) {
    let own = dir.join(".trove");
    let _ = fs::remove_file(own.join("root"));
    let _ = fs::remove_dir_all(own.join("staging"));
    let _ = fs::remove_dir(own);
}

pub(crate) fn refused(f: Fail) -> (&'static str, String) {
    match &f {
        Fail::Offline(_) => ("offline", f.to_string()),
        Fail::Stranger => ("stranger", f.to_string()),
        Fail::Refused { code, .. } if code == "unauthorized" => {
            ("unauthorized", "The server does not accept this key. It may have been replaced, or a one-time link was used already".into())
        }
        Fail::Refused { code, .. } if code == "chip_wrong" => ("chip_wrong", f.to_string()),
        Fail::Refused { code, .. } if code == "chip_required" => (
            "chip_required",
            "Your server only accepts computers with a security chip (TPM 2.0), and Trove cannot use one here. It may be switched off in this computer's BIOS".into(),
        ),
        Fail::Refused { code, .. } if code == "forbidden" => ("forbidden", f.to_string()),
        Fail::Refused { code, .. } if code == "name_taken" => ("name_taken", f.to_string()),
        Fail::Refused { code, .. } if code == "unsupported_version" => (
            "unsupported_version",
            "Trove on this computer is too old for your server. Update Trove here".into(),
        ),
        Fail::Refused { .. } => ("refused", f.to_string()),
    }
}

/// What people call a folder, with where it is on the server now.
fn title(f: &Folder, v: &View) -> String {
    match (&f.top, &v.top) {
        (Some(_), Some(now)) => format!("{}/{now}", f.name),
        _ => f.title(),
    }
}

/// Text as a part of an address.
fn in_url(s: &str) -> String {
    let one = |b: u8| match b {
        b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' => (b as char).to_string(),
        _ => format!("%{b:02X}"),
    };
    s.bytes().map(one).collect()
}

/// What Desktop and so on are called on the server.
fn personal_name(kind: &str, label: &str) -> String {
    if label.is_empty() { kind.into() } else { format!("{kind} ({label})") }
}

/// A directory name from a folder name.
fn file_name(n: &str) -> String {
    let odd = |c: char| c.is_control() || r#"<>:"/\|?*"#.contains(c);
    let s: String = n.chars().map(|c| if odd(c) { '-' } else { c }).collect();
    let s = s.trim().trim_end_matches('.').to_string();
    if name::valid(&s) && !name::ignored(&s) { s } else { "Folder".into() }
}

impl Shared {
    /// This computer's ID on the server.
    pub fn device(&self) -> Option<String> {
        lock(&self.config).server.as_ref().map(|s| s.device_id.clone())
    }
    /// Tells every place here that belongs to a folder of the server, or to any.
    pub(crate) fn tell(&self, folder: Option<&str>, m: impl Fn() -> Msg) {
        for (key, t) in lock(&self.tells).iter() {
            if folder.is_none_or(|f| key.split('.').next() == Some(f)) {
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
    /// When the way home and the way from afar were last tried, and for which address.
    home: Option<Instant>,
    afar: Option<(Instant, String)>,
    /// How much had gone over the line, and when.
    carried: VecDeque<(Instant, u64)>,
}

/// Whether the right server is there.
fn answers(net: &Net) -> bool {
    net.send("GET", "/api/v1/health", &[], Bytes::new()).is_ok()
}

/// Asks the server who we are and what we may use.
fn look_up(shared: &Shared, net: &Net) -> std::result::Result<(), Fail> {
    let mut me = net.call("GET", "/api/v1/self", &Value::Null)?;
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
    let afar = text(&me["away"]["address"]);
    let news = news || c.server.as_ref().is_some_and(|s| s.away != afar);
    if news || c.folders.iter().any(renamed) {
        net.set_away(afar.as_deref());
        let _ = shared.save(|c| {
            if let Some(s) = &mut c.server {
                s.name = server.unwrap_or_default();
                s.label = label.unwrap_or_default();
                s.away = afar;
            }
            for f in &mut c.folders {
                f.name = names.get(&f.folder_id).unwrap_or(&f.name).clone();
            }
        });
    }
    let mut old = lock(&shared.me);
    let version = |v: &Value| v["settings"]["version"].as_i64();
    // Two answers may overtake each other, and the older one must not undo what somebody just changed.
    if version(&old) > version(&me) && old["key_id"] == me["key_id"] && me["settings"].is_object() {
        me["settings"] = old["settings"].take();
    }
    *old = me;
    drop(old);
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
                shared.reached(Some(link), true, Default::default());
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
                let (code, words) = refused(f.clone());
                shared.reached(Some(link), false, (code.into(), words.clone()));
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
        if !shared.streaming.swap(true, Ordering::Relaxed) {
            // Hints that came while nobody listened are lost.
            shared.tell(None, || Msg::Wanted);
        }
        buf.extend_from_slice(&b);
        while let Some(end) = buf.windows(2).position(|w| w == b"\n\n") {
            let event = String::from_utf8_lossy(&buf[..end]).into_owned();
            buf.drain(..end + 2);
            let field = |n: &str| event.lines().find_map(|l| l.strip_prefix(n)).unwrap_or("").trim();
            let data: Value = serde_json::from_str(field("data:")).unwrap_or_default();
            match field("event:") {
                "head" => shared.tell(data["folder_id"].as_str(), || Msg::Pull),
                "wanted" => shared.tell(data["folder_id"].as_str(), || Msg::Wanted),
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
