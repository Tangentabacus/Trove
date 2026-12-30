//! Runs `trove-away`, Trove's own Tailscale, next to a server or a computer (docs/away.md).

use serde::{Deserialize, Serialize};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::IpAddr,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::{Duration, Instant},
};

/// What the program is told at its start.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Start {
    pub dir: PathBuf,
    pub hostname: String,
    /// Another coordination server than Tailscale's own.
    pub control: String,
    pub secret: String,
    /// Where a server takes the connections that arrive on `ports`.
    pub forward: String,
    pub ports: Vec<u16>,
}

/// How it goes, as the program says it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct State {
    /// `starting`, `sign_in`, `approve` or `on`.
    pub state: String,
    pub url: String,
    pub ip: String,
    pub name: String,
    pub account: String,
    /// When somebody has to sign in again, in ms since 1970, or 0.
    pub expires: i64,
    pub port: u16,
    pub trouble: String,
}

impl State {
    pub fn on(&self) -> bool {
        self.state == "on"
    }
    /// The address to sign in at. It opens in a browser, so it has to be a web page.
    pub fn sign_in(&self) -> Option<&str> {
        Some(self.url.as_str()).filter(|u| u.starts_with("https://") || u.starts_with("http://"))
    }
}

/// The program, if it is part of this installation. It is next to the one that runs.
pub fn program() -> Option<PathBuf> {
    let p = match std::env::var_os("TROVE_AWAY_PROGRAM") {
        Some(p) => p.into(),
        None => std::env::current_exe()
            .ok()?
            .with_file_name(format!("trove-away{}", std::env::consts::EXE_SUFFIX)),
    };
    p.is_file().then_some(p)
}

/// Another coordination server, such as Headscale.
pub fn control() -> String {
    std::env::var("TROVE_AWAY_CONTROL").unwrap_or_default()
}

/// Whether an address belongs to Tailscale's private networks.
pub fn is_private(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v) => v.octets()[0] == 100 && v.octets()[1] & 0xc0 == 64,
        IpAddr::V6(v) => v.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

/// A name for a machine in the private network.
pub fn hostname(name: &str) -> String {
    let mut s = String::new();
    for c in name.chars().map(|c| c.to_ascii_lowercase()) {
        if c.is_ascii_alphanumeric() {
            s.push(c);
        } else if !s.is_empty() && !s.ends_with('-') {
            s.push('-');
        }
    }
    s.truncate(50);
    let s = s.trim_end_matches('-');
    if s.is_empty() { "trove".into() } else { s.into() }
}

#[derive(Default)]
struct Inner {
    state: State,
    input: Option<ChildStdin>,
    /// Nobody wants it any more.
    stop: bool,
    /// The program has ended for good.
    ended: bool,
}

/// The program while it is wanted. It is started again whenever it stops, and ends with this.
pub struct Helper {
    inner: Arc<(Mutex<Inner>, Condvar)>,
    dir: PathBuf,
}

fn lock(m: &Mutex<Inner>) -> MutexGuard<'_, Inner> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Helper {
    /// `changed` hears about every new state.
    pub fn start(
        program: &Path,
        start: Start,
        changed: impl Fn(&State) + Send + 'static,
    ) -> std::io::Result<Helper> {
        let inner = Arc::new((Mutex::new(Inner::default()), Condvar::new()));
        lock(&inner.0).state.state = "starting".into();
        let (i, program, dir) = (inner.clone(), program.to_path_buf(), start.dir.clone());
        std::thread::Builder::new().name("away".into()).spawn(move || {
            let mut wait = Duration::from_secs(1);
            loop {
                let began = Instant::now();
                let why = once(&i, &program, &start, &changed);
                if began.elapsed() > Duration::from_secs(60) {
                    wait = Duration::from_secs(1);
                }
                let mut g = lock(&i.0);
                g.input = None;
                g.state = State { state: "starting".into(), trouble: why, ..State::default() };
                if !g.stop {
                    let s = g.state.clone();
                    drop(g);
                    changed(&s);
                    g = lock(&i.0);
                }
                g = i.1.wait_timeout_while(g, wait, |g| !g.stop).unwrap_or_else(|e| e.into_inner()).0;
                wait = (wait * 2).min(Duration::from_secs(60));
                if g.stop {
                    g.ended = true;
                    i.1.notify_all();
                    return;
                }
            }
        })?;
        Ok(Helper { inner, dir })
    }

    pub fn state(&self) -> State {
        lock(&self.inner.0).state.clone()
    }

    fn say(&self, what: &str) -> bool {
        lock(&self.inner.0).input.as_mut().is_some_and(|i| writeln!(i, "{what}").is_ok())
    }

    /// Asks for an address to sign in at, also while everything works. It comes with a later state.
    pub fn sign_in(&self) {
        if self.state().sign_in().is_none() {
            self.say("login");
        }
    }

    /// Leaves the private network for good and forgets it. Takes some seconds.
    pub fn log_out(self) {
        let said = self.say("logout");
        let mut g = lock(&self.inner.0);
        g.stop = true;
        if !said {
            g.input = None;
        }
        self.inner.1.notify_all();
        let end = Duration::from_secs(15);
        let ended =
            self.inner.1.wait_timeout_while(g, end, |g| !g.ended).unwrap_or_else(|e| e.into_inner()).0.ended;
        if ended {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        let mut g = lock(&self.inner.0);
        g.stop = true;
        // The program ends when its input does.
        g.input = None;
        self.inner.1.notify_all();
    }
}

/// Runs the program until it ends. Returns why it did.
fn once(i: &(Mutex<Inner>, Condvar), program: &Path, start: &Start, changed: &impl Fn(&State)) -> String {
    let mut child = match spawn(program) {
        Ok(c) => c,
        Err(e) => return format!("{} cannot be started: {e}", program.display()),
    };
    let (input, output, errors) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let said = std::thread::spawn(move || {
        let mut last = String::new();
        for l in errors.into_iter().flat_map(|e| BufReader::new(e).split(b'\n').map_while(Result::ok)) {
            let l = String::from_utf8_lossy(&l).trim().to_string();
            if std::env::var_os("TROVE_AWAY_LOG").is_some() {
                eprintln!("{l}");
            }
            // A crash prints pages, and its first line says what happened.
            if last.is_empty() || l.starts_with("error: ") {
                last = l;
            }
        }
        last
    });
    let begun = input.is_some_and(|mut p| {
        let ok = writeln!(p, "{}", serde_json::to_string(start).unwrap_or_default()).is_ok();
        let mut g = lock(&i.0);
        if !g.stop {
            g.input = Some(p);
        }
        ok
    });
    if let (true, Some(out)) = (begun, output) {
        let mut lines = BufReader::new(out);
        let mut line = String::new();
        while (&mut lines).take(1 << 16).read_line(&mut line).is_ok_and(|n| n > 0) {
            if let Ok(s) = serde_json::from_str::<State>(&line) {
                let news = {
                    let mut g = lock(&i.0);
                    let news = g.state != s;
                    g.state = s.clone();
                    news
                };
                if news {
                    changed(&s);
                }
            }
            line.clear();
        }
    }
    lock(&i.0).input = None;
    let _ = child.wait();
    said.join().unwrap_or_default()
}

fn spawn(program: &Path) -> std::io::Result<Child> {
    let mut c = Command::new(program);
    c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c.spawn()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_addresses() {
        assert_eq!(hostname("Sam's Trove!"), "sam-s-trove");
        assert_eq!(hostname("…"), "trove");
        for (ip, yes) in [
            ("100.64.0.1", true),
            ("100.127.255.254", true),
            ("100.128.0.1", false),
            ("192.168.1.2", false),
            ("fd7a:115c:a1e0::1", true),
            ("fd00::1", false),
        ] {
            assert_eq!(is_private(ip.parse().unwrap()), yes, "{ip}");
        }
        let odd = State { url: "file:///etc/passwd".into(), ..State::default() };
        assert_eq!(odd.sign_in(), None);
    }
}
