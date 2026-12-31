//! Older versions of a file on this computer, as the right-click menu of File Explorer offers them
//! (docs/client.md §7). The server keeps them, so this asks there.

use crate::{
    Result,
    config::Folder,
    engine::{Engine, Reply, refused, wrong},
    folder::Msg,
    net::{Broken, Net},
    store::Sql,
};
use bytes::Bytes;
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use trove_core::{
    hash::{BLOCK_SIZE, Content, Hash, block_hash},
    name,
    proto::Kind,
};
use trove_engine::{
    fs::Fs,
    realfs::RealFs,
    state::{Base, State},
};

type No = (&'static str, String);

fn no<T>(code: &'static str, text: &str) -> std::result::Result<T, No> {
    Err((code, text.into()))
}

/// Where a path is inside a directory, with slashes. The system decides whether upper and lower case differ.
fn inside(dir: &Path, path: &Path) -> Option<String> {
    let same = |a: &str, b: &str| if cfg!(windows) { a.to_lowercase() == b.to_lowercase() } else { a == b };
    let mut rest = path.components();
    for d in dir.components() {
        let p = rest.next()?;
        if !same(&d.as_os_str().to_string_lossy(), &p.as_os_str().to_string_lossy()) {
            return None;
        }
    }
    let parts: Option<Vec<&str>> = rest
        .map(|p| match p {
            std::path::Component::Normal(n) => n.to_str(),
            _ => None,
        })
        .collect();
    parts.filter(|p| !p.is_empty()).map(|p| p.join("/"))
}

/// A file of this computer that the server knows.
struct Found {
    folder: Folder,
    /// Where it is in the folder.
    path: String,
    base: Base,
}

impl Found {
    /// Its address at the server.
    fn address(&self) -> String {
        format!("/api/v1/folders/{}/entries/{}", self.folder.folder_id, self.base.id)
    }
    /// Whether it was changed here, and the server has not heard of that.
    fn is_unsent(&self) -> bool {
        let now = RealFs::open(&self.folder.path).and_then(|r| r.stat(&self.path));
        let was = &self.base.stat;
        now.is_ok_and(|m| m.is_some_and(|m| (m.stat.size, m.stat.mtime_ns) != (was.size, was.mtime_ns)))
    }
}

impl Engine {
    /// The folder that a path is in, and where it is there.
    fn place_of(&self, path: &Path) -> Option<(Folder, String)> {
        let real = fs::canonicalize(path).ok();
        // Somebody may have come here by a link or by another name of the disk.
        let within = |f: &Folder| {
            inside(&f.path, path).or_else(|| inside(&fs::canonicalize(&f.path).ok()?, real.as_deref()?))
        };
        self.shared.folders().into_iter().find_map(|f| within(&f).map(|p| (f, p)))
    }
    pub(crate) fn folder_at(&self, path: &Path) -> Option<String> {
        Some(self.place_of(path)?.0.key())
    }

    fn find(&self, path: &Path) -> std::result::Result<Found, No> {
        let Some((folder, path)) = self.place_of(path) else {
            return no("not_here", "This file is not in a folder that Trove syncs");
        };
        let state = Sql::open_to_read(&self.shared.state_file(&folder.key())).map_err(wrong)?;
        let mut base: Option<Base> = None;
        for part in path.split('/') {
            let parent = base.as_ref().map(|b| b.id.as_str());
            base = state.base_child(parent, &name::key(part)).map_err(wrong)?;
            if base.is_none() {
                return no(
                    "not_sent",
                    "The server does not have this file yet, so there are no older versions of it",
                );
            }
        }
        match base {
            Some(base) if base.kind == Kind::File => Ok(Found { folder, path, base }),
            _ => no("invalid", "Only files have versions"),
        }
    }

    /// Every version of a file that is still there.
    pub(crate) fn versions(&self, path: &Path) -> Reply {
        let f = self.find(path)?;
        let v =
            self.net()?.call("GET", &format!("{}/versions", f.address()), &Value::Null).map_err(refused)?;
        let role = self.shared.role(&f.folder.folder_id);
        Ok(json!({
            "folder": f.folder.title(), "path": f.path, "current": v["current"], "items": v["items"],
            "may_restore": role.is_some_and(|r| r != "viewer"), "unsent": f.is_unsent(),
        }))
    }

    /// Makes an old version the current one. What is current now becomes an old one.
    pub(crate) fn restore_version(&self, path: &Path, version: &str) -> Reply {
        let f = self.find(path)?;
        // The server cannot keep what it never got.
        if f.is_unsent() {
            return no(
                "unsent",
                "The file was changed here, and that is not on the server yet. Close it if it is open, and try again in a moment",
            );
        }
        let body = json!({ "version_id": version });
        self.net()?.call("POST", &format!("{}/restore", f.address()), &body).map_err(refused)?;
        self.shared.log(format_args!("an older version of {} is current again", f.path));
        self.shared.tell(Some(&f.folder.folder_id), || Msg::Pull);
        Ok(json!({}))
    }

    /// Puts a copy of an old version among the temporary files, to look at it.
    pub(crate) fn copy_version(&self, path: &Path, version: &str) -> Reply {
        let f = self.find(path)?;
        let net = self.net()?;
        let all = net.call("GET", &format!("{}/versions", f.address()), &Value::Null).map_err(refused)?;
        let v = all["items"].as_array().into_iter().flatten().find(|v| v["version_id"] == version);
        let Some(v) = v else { return no("gone", "This version is not kept any more") };
        let hash: Hash = v["content_hash"].as_str().unwrap_or("").parse().map_err(wrong)?;
        let all = self.home().join("versions");
        clear(&all);
        let dir = all.join(&hash.to_string()[..16]);
        let to = dir.join(name_of(&f.base.name, v["number"].as_i64()));
        if !to.exists() {
            fs::create_dir_all(&dir).map_err(wrong)?;
            let part = dir.join(format!("{}.part", trove_core::id::new("", trove_core::time::now_ms())));
            let done =
                fetch(&net, &f.folder.folder_id, &hash, &part).and_then(|()| Ok(fs::rename(&part, &to)?));
            if let Err(e) = done {
                let _ = fs::remove_file(&part);
                return Err(wrong(e));
            }
            // What somebody writes into the copy would be lost.
            if let Ok(m) = fs::metadata(&to) {
                let mut p = m.permissions();
                p.set_readonly(true);
                let _ = fs::set_permissions(&to, p);
            }
        }
        Ok(json!({ "path": to }))
    }

    /// The directories in which files have older versions.
    pub(crate) fn roots(&self) -> Vec<PathBuf> {
        self.shared.folders().into_iter().map(|f| f.path).collect()
    }
}

/// `Plan.docx` becomes `Plan (version 3).docx`.
fn name_of(name: &str, number: Option<i64>) -> String {
    let what = number.map_or(" (older version)".into(), |n| format!(" (version {n})"));
    name::suffixed(name, &what, false)
}

/// Downloads a content and checks it.
fn fetch(net: &Net, folder: &str, hash: &Hash, to: &Path) -> Result<()> {
    let mut file = fs::OpenOptions::new().write(true).create_new(true).open(to)?;
    let (mut size, mut blocks, mut buf) = (0, Vec::new(), Vec::new());
    let mut take = |b: &[u8]| -> Result<()> {
        size += b.len() as u64;
        blocks.push(block_hash(b));
        Ok(file.write_all(b)?)
    };
    let path = format!("/api/v1/folders/{folder}/contents/{hash}");
    net.read("GET", &path, &[], Bytes::new(), |b| {
        buf.extend_from_slice(&b);
        while buf.len() >= BLOCK_SIZE {
            take(&buf[..BLOCK_SIZE])?;
            buf.drain(..BLOCK_SIZE);
        }
        Ok(())
    })
    .map_err(|e| match e {
        Broken::Net(f) => refused(f).1.into(),
        Broken::Local(e) => e,
    })?;
    if !buf.is_empty() {
        take(&buf)?;
    }
    if Content::new(size, blocks).is_none_or(|c| c.hash != *hash) {
        return Err("The file was damaged on its way. Try again".into());
    }
    Ok(())
}

/// Removes copies from earlier days, unless a program has them open.
fn clear(all: &Path) {
    let old = |p: &Path| {
        let at = fs::metadata(p).and_then(|m| m.modified()).ok();
        at.and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|d| d > Duration::from_secs(86_400))
    };
    for dir in fs::read_dir(all).into_iter().flatten().flatten().map(|d| d.path()).filter(|d| old(d)) {
        for f in fs::read_dir(&dir).into_iter().flatten().flatten() {
            // Windows does not delete a file that is read only.
            #[cfg(windows)]
            if let Ok(m) = f.metadata() {
                let mut p = m.permissions();
                #[allow(
                    clippy::permissions_set_readonly_false,
                    reason = "it says nothing about others here"
                )]
                p.set_readonly(false);
                let _ = fs::set_permissions(f.path(), p);
            }
            let _ = fs::remove_file(f.path());
        }
        let _ = fs::remove_dir(&dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn where_a_file_is() {
        let at = |d: &str, p: &str| inside(Path::new(d), Path::new(p));
        assert_eq!(at("/home/sam/Files", "/home/sam/Files/a/b.txt").as_deref(), Some("a/b.txt"));
        assert_eq!(at("/home/sam/Files", "/home/sam/Files"), None);
        assert_eq!(at("/home/sam/Files", "/home/sam/Files 2/b.txt"), None);
        assert_eq!(at("/home/sam/Files", "/home/sam/Files/../secret"), None);
        assert_eq!(at("/home/sam/Files", "/home/sam"), None);
        #[cfg(windows)]
        assert_eq!(at(r"C:\Users\Sam\Files", r"c:\users\sam\files\A\b.txt").as_deref(), Some("A/b.txt"));
    }

    #[test]
    fn what_a_copy_is_called() {
        assert_eq!(name_of("Plan.docx", Some(3)), "Plan (version 3).docx");
        assert_eq!(name_of("a.tar.gz", Some(1)), "a.tar (version 1).gz");
        assert_eq!(name_of(".env", Some(2)), ".env (version 2)");
        assert_eq!(name_of("README", None), "README (older version)");
        let long = name_of(&format!("{}.txt", "x".repeat(251)), Some(12));
        assert!(long.len() == 255 && long.ends_with("x (version 12).txt"));
    }
}
