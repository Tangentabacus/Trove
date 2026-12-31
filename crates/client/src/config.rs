//! What this computer remembers about its server and folders. The token is in here too, in a place that
//! only this user can read (docs/client.md §4).

use crate::{Result, trust::Trust};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs,
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub server: Option<Server>,
    pub folders: Vec<Folder>,
    /// Pause until then, in ms since 1970. The largest number means until somebody resumes.
    pub paused_until: i64,
    /// Files whose problem the user does not want to hear about, as [`crate::health::ignored`] names them.
    pub ignored: BTreeSet<String>,
    pub settings: Settings,
    /// Folders of the server that this computer has heard of. Only others are new, and come here by
    /// themselves (docs/client.md §7). `None` until the first look, which finds what was there already.
    pub known: Option<BTreeSet<String>>,
    /// Settings that were changed here, and that the server has not heard of yet.
    pub unsent: BTreeSet<String>,
    /// The settings of this computer are its own, and not the ones of all the user's computers.
    pub own_settings: bool,
    /// Whether this computer has joined the server's private network, to reach it from anywhere.
    pub away: bool,
    /// The user has seen that this is possible, and does not want to hear it again.
    pub away_seen: bool,
    /// Only in the engine that works for everybody, on a computer that IT has set up (docs/client.md §13).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub managed: Option<Managed>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Managed {
    /// The link to connect with, until that has worked.
    pub link: Option<String>,
    /// The hash of its code, to tell whether another link is a new one.
    pub code: String,
    /// The directory that the folders go into, and which one it is, as for [`Everyone::place`].
    pub root: PathBuf,
    pub place: (u64, u64),
    /// Days until files that were not used become online only.
    pub free_after: Option<u32>,
}

/// What the user can switch on the settings page (docs/client.md §12). Everything is on until somebody
/// turns it off, except for new folders where every file would have to fit on the disk.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Files may become online only without being asked for: by Storage Sense, and by Trove on a nearly
    /// full disk.
    pub storage_sense: bool,
    /// Windows shows a notification when a problem needs somebody.
    pub notifications: bool,
    /// The computer does not go to sleep in the middle of a transfer.
    pub keep_awake: bool,
    /// Folders that are new on the server come here without being asked for.
    pub new_folders: bool,
    /// Whether the window's program installs every update without asking. `None` if nobody ever said, or only
    /// that program knows.
    pub auto_update: Option<bool>,
}
impl Settings {
    /// All of them, by the names that the window and the server use.
    pub const NAMES: [&str; 5] =
        ["storage_sense", "notifications", "keep_awake", "new_folders", "auto_update"];

    pub fn get(&self, name: &str) -> Option<bool> {
        match name {
            "storage_sense" => Some(self.storage_sense),
            "notifications" => Some(self.notifications),
            "keep_awake" => Some(self.keep_awake),
            "new_folders" => Some(self.new_folders),
            "auto_update" => self.auto_update,
            _ => None,
        }
    }
    /// Returns whether there is such a setting.
    pub fn put(&mut self, name: &str, on: bool) -> bool {
        match name {
            "storage_sense" => self.storage_sense = on,
            "notifications" => self.notifications = on,
            "keep_awake" => self.keep_awake = on,
            "new_folders" => self.new_folders = on,
            "auto_update" => self.auto_update = Some(on),
            _ => return false,
        }
        true
    }
}
impl Default for Settings {
    fn default() -> Settings {
        Settings {
            storage_sense: true,
            notifications: true,
            keep_awake: true,
            new_folders: cfg!(windows),
            auto_update: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Server {
    pub name: String,
    /// Every address that worked, the latest first.
    pub addresses: Vec<String>,
    /// The address in the owner's private network, for when none of the others can be reached.
    #[serde(default)]
    pub away: Option<String>,
    pub trust: Trust,
    pub device_id: String,
    pub token: String,
    /// The label of the key.
    #[serde(default)]
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Folder {
    pub folder_id: String,
    pub name: String,
    pub path: PathBuf,
    /// Whether files may be online only, where the system can do that (docs/client.md §7).
    #[serde(default = "yes")]
    pub on_demand: bool,
    /// Directories in it that this computer leaves out, by the ID that the server has for them.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub skip: BTreeSet<String>,
    /// Set if `path` stands for one directory of the server's folder, and not for all of it (docs/client.md §5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top: Option<Top>,
    /// Only in the engine that works for everybody on a computer (docs/client.md §3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub everyone: Option<Everyone>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Top {
    pub id: String,
    /// Where it was on the server when that was last looked up, such as `Sam/Desktop`. For people to read.
    pub path: String,
}
impl Folder {
    /// What tells it from the others on this computer. The server knows only `folder_id`, and several
    /// directories of one folder can be in several places here. Older versions of Trove expect `folder_id` in
    /// [`crate::folder::owner`], so they leave a directory alone that is only a part.
    pub fn key(&self) -> String {
        match &self.top {
            Some(t) => format!("{}.{}", self.folder_id, t.id),
            None => self.folder_id.clone(),
        }
    }
    /// What people call it.
    pub fn title(&self) -> String {
        match &self.top {
            Some(t) => format!("{}/{}", self.name, t.path),
            None => self.name.clone(),
        }
    }
    /// The same in a word, for File Explorer.
    pub fn short(&self) -> &str {
        self.top
            .as_ref()
            .and_then(|t| t.path.rsplit('/').next())
            .filter(|n| !n.is_empty())
            .unwrap_or(&self.name)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Everyone {
    /// The very directory that an administrator chose, as [`trove_engine::realfs::identity`] tells it. Another
    /// one in its place may be a trap.
    pub place: (u64, u64),
    /// Whether the people here may change files, or only look at them.
    pub change: bool,
    /// Whether everything in the folder has the permissions for that.
    pub done: bool,
    /// Files become online only once the server has them and nobody used them here for so many days. Without
    /// it, only when the disk is nearly full.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_after: Option<u32>,
}
fn yes() -> bool {
    true
}

/// Where Trove keeps its own data on this computer.
pub fn home() -> PathBuf {
    if let Some(p) = std::env::var_os("TROVE_HOME") {
        return p.into();
    }
    let var = |n: &str| std::env::var_os(n).filter(|v| !v.is_empty()).map(PathBuf::from);
    if cfg!(windows) {
        return var("LOCALAPPDATA").unwrap_or_else(std::env::temp_dir).join("Trove");
    }
    let user = var("HOME").unwrap_or_else(|| "/".into());
    if cfg!(target_os = "macos") {
        return user.join("Library/Application Support/Trove");
    }
    var("XDG_DATA_HOME").unwrap_or_else(|| user.join(".local/share")).join("trove")
}

/// Makes a directory that only this user can read. On Windows, the one it is in sees to that.
pub fn private_dir(p: &Path) -> std::io::Result<()> {
    fs::create_dir_all(p)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(p, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Does something with a file, and again for up to 2 seconds if another program is in the way. Virus
/// scanners and backups open every new file for a moment, and Windows then refuses to replace it.
pub fn patiently<T>(mut act: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    const SHARING_VIOLATION: i32 = 32;
    for _ in 0..20 {
        match act() {
            Err(e)
                if cfg!(windows)
                    && (e.kind() == std::io::ErrorKind::PermissionDenied
                        || e.raw_os_error() == Some(SHARING_VIOLATION)) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            done => return done,
        }
    }
    act()
}

/// Replaces a file as a whole, so that a power cut leaves the old one or the new one.
pub fn write_whole(p: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = p.with_extension("new");
    let mut f = patiently(|| fs::File::create(&tmp))?;
    f.write_all(data)?;
    f.sync_all()?;
    drop(f);
    patiently(|| fs::rename(&tmp, p))
}

impl Config {
    fn path(home: &Path) -> PathBuf {
        home.join("config.json")
    }
    pub fn load(home: &Path) -> Result<Config> {
        match patiently(|| fs::read(Config::path(home))) {
            Ok(b) => Ok(serde_json::from_slice(&b)
                .map_err(|e| format!("{} is damaged: {e}", Config::path(home).display()))?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e.into()),
        }
    }
    pub fn save(&self, home: &Path) -> Result<()> {
        private_dir(home)?;
        Ok(write_whole(&Config::path(home), &serde_json::to_vec_pretty(self)?)?)
    }
}
