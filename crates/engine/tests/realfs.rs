//! The real disk behind the engine: links, names that are taken, times and permissions.
#![cfg(unix)]

use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::PathBuf,
};
use trove_core::hash::Content;
use trove_engine::{
    fs::{FileKind, Fs},
    realfs::RealFs,
};

struct Temp(PathBuf);
impl Temp {
    fn new(name: &str) -> Temp {
        let p = std::env::temp_dir().join(format!("trove-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Temp(p)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn never_leaves_the_folder() {
    let (t, out) = (Temp::new("links"), Temp::new("outside"));
    fs::write(out.0.join("secret"), "x").unwrap();
    symlink(&out.0, t.0.join("dir")).unwrap();
    symlink(out.0.join("secret"), t.0.join("file")).unwrap();
    let d = RealFs::open(&t.0).unwrap();
    assert_eq!(d.stat("dir").unwrap().unwrap().kind, FileKind::Other);
    assert!(d.stat("dir/secret").unwrap().is_none());
    assert!(d.read("dir/secret").is_err());
    assert!(d.read("file").is_err());
    assert!(d.list("dir").is_err());
    assert!(d.mkdir("dir/new").is_err());
    assert!(d.open_write("dir/new").is_err());
    fs::write(t.0.join("a"), "a").unwrap();
    assert!(d.rename("a", "dir/a").is_err());
    assert_eq!(fs::read_dir(&out.0).unwrap().count(), 1);
}

#[test]
fn files_keep_their_identity_and_nothing_is_replaced() {
    let t = Temp::new("files");
    fs::set_permissions(&t.0, fs::Permissions::from_mode(0o775)).unwrap();
    let d = RealFs::open(&t.0).unwrap();
    for up in ["..", "../x", "sub/../../x"] {
        assert!(d.mkdir(up).is_err() && d.open_write(up).is_err() && d.stat(up).is_err(), "{up}");
    }
    d.mkdir("sub").unwrap();
    assert_eq!(fs::metadata(t.0.join("sub")).unwrap().mode() & 0o777, 0o775);
    fs::write(t.0.join("a"), "one").unwrap();
    fs::write(t.0.join("b"), "two").unwrap();
    assert_eq!(d.rename("a", "b").unwrap_err().kind(), std::io::ErrorKind::AlreadyExists);
    let before = d.stat("a").unwrap().unwrap().stat;
    d.rename("a", "sub/a").unwrap();
    let after = d.stat("sub/a").unwrap().unwrap().stat;
    assert_eq!((before.size, before.mtime_ns, &before.file_id), (after.size, after.mtime_ns, &after.file_id));
    assert_eq!(d.read("sub/a").unwrap(), Content::of(b"one"));
    d.copy("sub/a", "c").unwrap();
    d.prepare("c", 1_500_000_000_123, "", None).unwrap();
    let m = fs::metadata(t.0.join("c")).unwrap();
    assert_eq!((m.mtime(), m.mtime_nsec(), m.mode() & 0o777), (1_500_000_000, 123_000_000, 0o664));
    fs::set_permissions(t.0.join("b"), fs::Permissions::from_mode(0o755)).unwrap();
    d.prepare("c", -1, "", Some("b")).unwrap();
    let m = fs::metadata(t.0.join("c")).unwrap();
    assert_eq!((m.mtime(), m.mtime_nsec(), m.mode() & 0o777), (-1, 999_000_000, 0o755));
    assert!(d.rmdir("sub").is_err());
    d.remove("sub/a").unwrap();
    d.rmdir("sub").unwrap();
    d.sync_dir("").unwrap();
    let mut n = d.names("").unwrap();
    n.sort();
    assert_eq!(n, ["b", "c"]);
}

#[test]
fn odd_names_are_reported_and_harmless() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    let t = Temp::new("names");
    if fs::write(t.0.join(OsStr::from_bytes(b"bad\xff")), "x").is_err() {
        return; // This file system takes only Unicode names.
    }
    let l = RealFs::open(&t.0).unwrap().list("").unwrap();
    assert!(l.len() == 1 && l[0].name.is_err());
}
