//! A computer that IT has set up (docs/client.md §13): it connects itself with the link that it was installed
//! with, and has every folder of the link's key, for everybody who uses it. Nobody has to be signed in.

use super::*;
use crate::config::Managed;
use std::path::PathBuf;
use trove_core::{hash::Hash, secret};

/// The link in an install command: a pairing link with the choices that were made on the server's page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Order {
    pub link: String,
    /// Where the folders go, if not to the usual place.
    pub root: Option<PathBuf>,
    /// Days until files that were not used become online only.
    pub free_after: Option<u32>,
}

/// Reads such a link. The errors are for whoever wrote the install command, and never repeat the code.
pub fn order(text: &str) -> std::result::Result<Order, String> {
    let l = pairing::parse(text)?;
    if !l.secret.starts_with(secret::DEPLOY) {
        return Err(
            "This link is for one computer. Make one under “Set up many computers” on the server".into()
        );
    }
    let (at, tail) = text.trim().split_once('#').expect("it was read as a link");
    let (mut link, mut root, mut free_after) = (Vec::new(), None, None);
    for part in tail.split('&') {
        match part.split_once('=') {
            Some(("root", v)) => {
                let v = plain(v).ok_or("The folder in the link is damaged. Copy all of the link")?;
                root = Some(PathBuf::from(if cfg!(windows) { v.replace('/', "\\") } else { v }));
            }
            Some(("free_after", v)) => {
                let days = v.parse().ok().filter(|d| *d <= 3650);
                free_after = Some(days.ok_or("The number of days in the link is not valid")?);
            }
            _ => link.push(part),
        }
    }
    Ok(Order { link: format!("{at}#{}", link.join("&")), root, free_after })
}

/// Undoes the encoding of an address.
fn plain(s: &str) -> Option<String> {
    let (b, mut out, mut i) = (s.as_bytes(), Vec::new(), 0);
    while i < b.len() {
        if b[i] == b'%' {
            out.push(u8::from_str_radix(s.get(i + 1..i + 3)?, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok().filter(|s| !s.contains(char::is_control))
}

fn code_of(link: &str) -> std::result::Result<Hash, (&'static str, String)> {
    Ok(secret::stored(&pairing::parse(link).map_err(|e| ("link", e))?.secret))
}

pub(super) fn locked() -> (&'static str, String) {
    ("managed", "Your IT team looks after Trove on this computer, so this cannot be changed here".into())
}

/// Takes back what somebody changed by hand before the computer was managed, or before that locked it.
pub(super) fn as_ordered(mut c: Config) -> Config {
    let Some(m) = &c.managed else { return c };
    for e in c.folders.iter_mut().filter_map(|f| f.everyone.as_mut()) {
        e.free_after = m.free_after;
    }
    Config { paused_until: 0, ignored: BTreeSet::new(), settings: Settings::default(), ..c }
}

/// When things are tried again.
#[derive(Default)]
pub(super) struct Turns {
    connect: Option<(Instant, Duration)>,
    folders: HashMap<String, Instant>,
    update: Option<Instant>,
}

const AGAIN: Duration = Duration::from_secs(600);
/// A whole company's computers do not all ask in the same minute.
const UPDATES: Duration = Duration::from_secs(6 * 3600);

impl Engine {
    /// Whether a managed computer lets an administrator of that computer ask for something. How it is set up
    /// comes from the server's page alone, with a new line ("manage").
    pub(super) fn may_owner(&self, v: &Value) -> bool {
        match v["do"].as_str().unwrap_or("") {
            "status" | "health" | "sync" | "check" | "space" | "free_up" | "versions" | "restore_version"
            | "copy_version" | "rename" | "settle" | "mend" | "manage" | "quit" => true,
            // This is how the package removes Trove, and an older one asks a newer service.
            "disconnect" => true,
            // One that the key has no more. As long as the server has not said so, nobody knows.
            "remove_folder" => {
                let known = lock(&self.shared.me)["access"].is_array();
                known && self.shared.role(v["folder_id"].as_str().unwrap_or("")).is_none()
            }
            _ => false,
        }
    }

    /// Takes the order of an administrator. A server that cannot be reached is no error: the computer may be
    /// anywhere while it is set up, and connects itself later.
    pub(super) fn manage(&self, v: &Value) -> Reply {
        let link = v["link"].as_str().unwrap_or("");
        let code = code_of(link)?.to_string();
        let root = PathBuf::from(v["root"].as_str().unwrap_or(""));
        let place = serde_json::from_value(v["place"].clone()).map_err(wrong)?;
        let days = |v: &Value| v.as_u64().and_then(|n| u32::try_from(n).ok());
        let free_after = days(&v["free_after"]);
        let _one = lock(&self.linking);
        let c = lock(&self.shared.config).clone();
        // Installing it once more, as an update does, leaves a connection that works alone.
        let refused = matches!(lock(&self.shared.problem).0.as_str(), "unauthorized" | "chip_wrong");
        let same = c.server.is_some() && !refused && c.managed.as_ref().is_some_and(|m| m.code == code);
        let before = c.managed.clone();
        let m = Managed {
            code,
            root,
            place,
            free_after,
            link: if same { before.as_ref().and_then(|m| m.link.clone()) } else { Some(link.into()) },
        };
        self.shared
            .save(|c| {
                c.managed = Some(m);
                *c = as_ordered(std::mem::take(c));
            })
            .map_err(wrong)?;
        if before.is_none() {
            // Explorer learns what it may offer when a folder is opened.
            let _one = lock(&self.changing);
            for f in &c.folders {
                let _ = self.reopen(&f.key(), |_| Ok(()));
            }
        }
        if let Err((code, e)) = self.follow_link()
            && code != "offline"
        {
            // What worked before goes on.
            self.shared
                .save(|now| {
                    now.managed = before;
                    (now.paused_until, now.ignored, now.settings) = (c.paused_until, c.ignored, c.settings);
                    for f in &mut now.folders {
                        if let Some(old) = c.folders.iter().find(|o| o.key() == f.key()) {
                            f.everyone.clone_from(&old.everyone);
                        }
                    }
                })
                .map_err(wrong)?;
            return Err((code, e));
        }
        Ok(self.status())
    }

    /// Connects with the link of the install command, if that is still to be done. The caller holds `linking`,
    /// or two attempts would connect this computer twice.
    fn follow_link(&self) -> std::result::Result<(), (&'static str, String)> {
        let c = lock(&self.shared.config).clone();
        let Some(link) = c.managed.and_then(|m| m.link) else { return Ok(()) };
        let old = c.server;
        let name = format!("{} (everyone)", system::computer_name());
        let done = self.pair(&link, Some(&name));
        let now = lock(&self.shared.config).server.clone();
        // The connection may have broken right after the server had accepted this computer.
        let id = |s: &Option<Server>| s.as_ref().map(|s| s.device_id.clone());
        if id(&now) == id(&old) {
            return done.map(|_| ()).map_err(|(code, e)| match code {
                "unauthorized" => (code, "The server does not accept this link. It was ended, or another one took its place. Make a new one on the server's page".into()),
                _ => (code, e),
            });
        }
        self.shared
            .save(|c| {
                if let Some(m) = &mut c.managed {
                    m.link = None;
                }
            })
            .map_err(wrong)?;
        // So that the server does not list this computer twice.
        if let Some(s) = old {
            let path = format!("/api/v1/devices/{}?keep_added=true", s.device_id);
            let _ = self.net_of(&s).call("DELETE", &path, &Value::Null);
        }
        Ok(())
    }

    /// Looks after a managed computer. Runs twice a second.
    pub(super) fn mind_managed(&self, t: &mut Turns) {
        let Some(m) = lock(&self.shared.config).managed.clone() else { return };
        if t.update.is_none() {
            // Soon, for a computer that was set up with an old package.
            t.update = Some(Instant::now() + Duration::from_secs(60));
        }
        if m.link.is_some() {
            let (at, wait) = *t.connect.get_or_insert((Instant::now(), Duration::from_secs(5)));
            if at <= Instant::now() {
                let done = {
                    let _one = lock(&self.linking);
                    self.follow_link()
                };
                if let Err((code, e)) = &done
                    && *code != "offline"
                {
                    self.shared.log(format_args!("this computer cannot connect itself: {e}"));
                }
                let next = match done {
                    Ok(()) => return t.connect = None,
                    Err(("offline", _)) => (wait * 2).min(Duration::from_secs(60)),
                    // Rarely, because the server shuts out an address with many failures, and a whole
                    // office may share one.
                    Err(("unauthorized", _)) => UPDATES,
                    Err(_) => AGAIN,
                };
                t.connect = Some((Instant::now() + next, next));
            }
        } else if self.shared.online.load(Ordering::Relaxed) {
            self.have_all(&m, t);
        }
        if t.update.is_some_and(|at| at <= Instant::now()) {
            let spread = Duration::from_secs(now_ms() as u64 % 3600);
            t.update = Some(Instant::now() + UPDATES + spread);
            if let Err(e) = crate::shared::update_self(self) {
                self.shared.log(format_args!("no update: {e}"));
            }
        }
    }

    /// Adds every folder of the key that is not here yet.
    fn have_all(&self, m: &Managed, t: &mut Turns) {
        let mine: BTreeSet<String> =
            lock(&self.shared.config).folders.iter().map(|f| f.folder_id.clone()).collect();
        let me = lock(&self.shared.me).clone();
        for f in me["access"].as_array().into_iter().flatten() {
            let (Some(id), Some(name)) = (f["folder_id"].as_str(), f["name"].as_str()) else { continue };
            if mine.contains(id) || t.folders.get(id).is_some_and(|at| at.elapsed() < AGAIN) {
                continue;
            }
            t.folders.insert(id.into(), Instant::now());
            match self.bring_managed(m, id, name) {
                Ok(_) => drop(t.folders.remove(id)),
                Err((_, e)) => self.shared.log(format_args!("{name} could not be added: {e}")),
            }
        }
    }

    fn bring_managed(&self, m: &Managed, id: &str, name: &str) -> Reply {
        let _one = lock(&self.changing);
        // It may have been told to stop meanwhile.
        if lock(&self.shared.config).managed.as_ref() != Some(m) {
            return Ok(json!({}));
        }
        // Only the service and administrators can write in this directory. The list in it survives an
        // uninstall, and so tells which folder of the server the files of an earlier time belong to.
        let list = m.root.join(".trove").join("folders.json");
        let read = fs::read(&list).ok().and_then(|b| serde_json::from_slice(&b).ok());
        let mut were: HashMap<String, String> = read.unwrap_or_default();
        let empty = |p: &Path| match fs::read_dir(p) {
            Ok(mut d) => d.next().is_none(),
            Err(e) => e.kind() == std::io::ErrorKind::NotFound && fs::symlink_metadata(p).is_err(),
        };
        let plain = file_name(name);
        let mut names = std::iter::once(plain.clone()).chain((2..100).map(|n| format!("{plain} ({n})")));
        let earlier = were.get(id).filter(|n| **n == file_name(n)).cloned();
        let dir =
            earlier.or_else(|| names.find(|n| !were.values().any(|w| w == n) && empty(&m.root.join(n))));
        let dir = dir.ok_or(("place", format!("{} is full of folders with this name", m.root.display())))?;
        let path = m.root.join(&dir);
        let fresh = !path.exists();
        let place =
            crate::shared::prepare_inside(&m.root, m.place, &path).map_err(|e| ("place", e.to_string()))?;
        were.insert(id.into(), dir);
        let note = || -> Result<()> {
            fs::create_dir_all(m.root.join(".trove"))?;
            Ok(config::write_whole(&list, &serde_json::to_vec_pretty(&were)?)?)
        };
        note().map_err(wrong)?;
        let done =
            self.add(&json!({"folder_id": id, "path": path, "place": place, "free_after": m.free_after}));
        if done.is_err() && fresh {
            // Only goes if it is empty.
            let _ = fs::remove_dir(&path);
        }
        done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_of_install_commands() {
        let code = secret::new(secret::DEPLOY);
        let bare = format!("trove://nas.local:8443/#pin=abc&key={code}");
        let same = |o: Order| assert_eq!(o.link, bare);
        let o = order(&bare).unwrap();
        assert_eq!((&o.root, o.free_after), (&None, None));
        same(o);
        let o = order(&format!(" {bare}&root=/srv/Body%20cams&free_after=7\n")).unwrap();
        assert_eq!(
            o.root,
            Some(PathBuf::from(if cfg!(windows) { r"\srv\Body cams" } else { "/srv/Body cams" }))
        );
        assert_eq!(o.free_after, Some(7));
        same(o);
        let once = secret::new(secret::HANDOFF);
        for bad in [
            format!("trove://nas.local/#key={once}"),
            format!("{bare}&free_after=soon"),
            format!("{bare}&free_after=4000"),
            format!("{bare}&root=%zz"),
            bare[..bare.len() - 3].to_string(),
            String::new(),
        ] {
            let e = order(&bad).unwrap_err();
            assert!(!e.contains("tre_") && !e.contains("trh_"), "{e}");
        }
    }
}
