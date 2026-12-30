//! The real disk behind the engine on Windows: junctions, names, open files, times and attributes.
#![cfg(windows)]

use std::{
    fs,
    io::ErrorKind,
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::PathBuf,
    process::Command,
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
    let made = Command::new("cmd").args(["/c", "mklink", "/J"]).arg(t.0.join("dir")).arg(&out.0).output();
    assert!(made.unwrap().status.success());
    let d = RealFs::open(&t.0).unwrap();
    assert_eq!(d.stat("dir").unwrap().unwrap().kind, FileKind::Other);
    assert_eq!(d.list("").unwrap()[0].meta.as_ref().unwrap().kind, FileKind::Other);
    // Windows makes such links itself, hidden, and those are left out.
    let hide =
        |how: [&str; 2]| Command::new("attrib").args(how).arg(t.0.join("dir")).arg("/L").status().unwrap();
    assert!(hide(["+h", "+s"]).success());
    assert!(d.list("").unwrap().is_empty());
    assert!(hide(["-h", "-s"]).success());
    assert!(d.stat("dir/secret").unwrap().is_none());
    assert!(d.read("dir/secret").is_err());
    assert!(d.list("dir").is_err());
    assert!(d.mkdir("dir/new").is_err());
    assert!(d.open_write("dir/new").is_err());
    fs::write(t.0.join("a"), "a").unwrap();
    assert!(d.rename("a", "dir/a").is_err());
    assert!(d.rename("a", "../a").is_err());
    assert!(d.read("../secret").is_err());
    assert_eq!(fs::read_dir(&out.0).unwrap().count(), 1);
    // A stream inside a file is not a file.
    fs::write(format!("{}:hidden", t.0.join("a").display()), "x").unwrap();
    assert!(d.stat("a:hidden").unwrap().is_none());
    assert_eq!(d.names("").unwrap().len(), 2);
}

#[test]
fn files_keep_their_identity_and_nothing_is_replaced() {
    let t = Temp::new("files");
    let d = RealFs::open(&t.0).unwrap();
    d.mkdir("sub").unwrap();
    assert_eq!(d.mkdir("sub").unwrap_err().kind(), ErrorKind::AlreadyExists);
    fs::write(t.0.join("a"), "one").unwrap();
    fs::write(t.0.join("b"), "two").unwrap();
    assert_eq!(d.rename("a", "b").unwrap_err().kind(), ErrorKind::AlreadyExists);
    let before = d.stat("a").unwrap().unwrap().stat;
    assert!(before.has_identity() && before.change_ns != 0);
    d.rename("a", "sub/a").unwrap();
    let after = d.stat("sub/a").unwrap().unwrap().stat;
    assert_eq!((before.size, before.mtime_ns, &before.file_id), (after.size, after.mtime_ns, &after.file_id));
    assert_eq!(d.read("sub/a").unwrap(), Content::of(b"one"));
    assert!(d.stat("nothing").unwrap().is_none() && d.stat("nothing/at/all").unwrap().is_none());
    assert!(d.stat("b/below a file").unwrap().is_none());

    // What a listing says is what the file itself says.
    d.copy("sub/a", "c").unwrap();
    d.prepare("c", 1_500_000_000_123, "", None).unwrap();
    for l in d.list("").unwrap() {
        let (n, m) = (l.name.unwrap(), l.meta.unwrap());
        let own = d.stat(&n).unwrap().unwrap();
        assert_eq!(m.kind, own.kind, "{n}");
        if m.kind == FileKind::File {
            assert_eq!(m.stat, own.stat, "{n}");
        }
    }
    assert_eq!(d.stat("c").unwrap().unwrap().stat.mtime_ns, 1_500_000_000_123_000_000);

    // The case of a name can change, and a directory with contents stays.
    d.rename("c", "C").unwrap();
    assert!(d.names("").unwrap().contains(&"C".to_string()));
    assert!(d.rmdir("sub").is_err());
    d.remove("sub/a").unwrap();
    d.rmdir("sub").unwrap();
    assert!(d.free_bytes().unwrap().0 > 0);
}

#[test]
fn a_replacement_takes_over_attributes_and_read_only_files_can_go() {
    let t = Temp::new("attributes");
    let d = RealFs::open(&t.0).unwrap();
    fs::write(t.0.join("old"), "1").unwrap();
    let mut p = fs::metadata(t.0.join("old")).unwrap().permissions();
    p.set_readonly(true);
    fs::set_permissions(t.0.join("old"), p).unwrap();
    fs::write(t.0.join("new"), "2").unwrap();
    d.prepare("new", 0, "", Some("old")).unwrap();
    // It may be prepared again after something failed.
    d.prepare("new", 1000, "", Some("old")).unwrap();
    let m = fs::metadata(t.0.join("new")).unwrap();
    assert!(m.permissions().readonly());
    assert_eq!(m.creation_time(), fs::metadata(t.0.join("old")).unwrap().creation_time());
    assert_eq!(d.stat("new").unwrap().unwrap().stat.mtime_ns, 1_000_000_000);
    d.rename("old", "older").unwrap();
    d.remove("older").unwrap();
    d.remove("new").unwrap();
    assert!(d.names("").unwrap().is_empty());
}

#[test]
fn open_files_are_read_but_not_taken_away() {
    let t = Temp::new("open");
    let d = RealFs::open(&t.0).unwrap();
    d.mkdir("dir").unwrap();
    fs::write(t.0.join("dir/doc"), "text").unwrap();
    // As an editor does: others may read, and nothing else.
    let held = fs::OpenOptions::new().read(true).write(true).share_mode(1).open(t.0.join("dir/doc")).unwrap();
    assert_eq!(d.read("dir/doc").unwrap(), Content::of(b"text"));
    assert!(d.stat("dir/doc").unwrap().is_some());
    assert!(d.rename("dir/doc", "dir/moved").is_err());
    assert!(d.remove("dir/doc").is_err());
    assert_eq!(d.rename("dir", "elsewhere").unwrap_err().kind(), ErrorKind::ResourceBusy);
    drop(held);
    // Nobody else may even read it.
    let held = fs::OpenOptions::new().read(true).share_mode(0).open(t.0.join("dir/doc")).unwrap();
    assert!(d.read("dir/doc").is_err());
    assert!(d.stat("dir/doc").unwrap().is_some());
    drop(held);
    d.rename("dir", "elsewhere").unwrap();
}

#[test]
fn names_that_windows_cannot_use_are_refused() {
    let t = Temp::new("names");
    let d = RealFs::open(&t.0).unwrap();
    fs::write(t.0.join("a"), "a").unwrap();
    for bad in ["con", "a.", "b ", "x:y", "what?", "a*"] {
        assert_eq!(d.mkdir(bad).unwrap_err().kind(), ErrorKind::InvalidFilename, "{bad}");
        assert_eq!(d.rename("a", bad).unwrap_err().kind(), ErrorKind::InvalidFilename, "{bad}");
    }
    // Longer than the 260 characters that old programs can handle.
    let mut path = String::from("deep");
    d.mkdir(&path).unwrap();
    for _ in 0..12 {
        path += &format!("/{}", "ü".repeat(40));
        d.mkdir(&path).unwrap();
    }
    d.rename("a", &format!("{path}/a")).unwrap();
    assert_eq!(d.names(&path).unwrap(), ["a"]);
    d.remove(&format!("{path}/a")).unwrap();
}

/// Programs of an administrator may come with the privilege to read every file switched on, as on GitHub's
/// machines. The service does not have it, so what is closed has to be closed here too.
fn without_privileges() {
    use std::ptr::null_mut;
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        Security::{AdjustTokenPrivileges, TOKEN_ADJUST_PRIVILEGES, TOKEN_QUERY},
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };
    unsafe {
        let mut token = null_mut();
        assert_ne!(
            OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut token),
            0
        );
        assert_ne!(AdjustTokenPrivileges(token, 1, null_mut(), 0, null_mut(), null_mut()), 0);
        CloseHandle(token);
    }
}

#[test]
fn a_folder_for_everybody() {
    let privileges = Command::new("whoami").arg("/priv").output().unwrap();
    without_privileges();
    let (t, out) = (Temp::new("everybody"), Temp::new("private"));
    let icacls = |args: &[&str], p: &std::path::Path| {
        let o = Command::new("icacls").arg(p).args(args).output().unwrap();
        assert!(o.status.success(), "{o:?}");
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    // What nobody may open, not even whoever runs this.
    let close = |p: &std::path::Path| {
        icacls(&["/inheritance:r"], p);
    };
    let mut d = RealFs::open(&t.0).unwrap();
    d.share(true).unwrap();
    fs::create_dir(out.0.join("mine")).unwrap();
    fs::write(out.0.join("mine/letter.txt"), "a letter").unwrap();
    close(&out.0.join("mine/letter.txt"));
    close(&out.0.join("mine"));
    fs::rename(out.0.join("mine"), t.0.join("mine")).unwrap();
    let (dir, file) =
        (fs::read_dir(t.0.join("mine")).is_err(), fs::read(t.0.join("mine/letter.txt")).is_err());
    let privileges = String::from_utf8_lossy(&privileges.stdout);
    assert!(dir && file, "closed: {dir} {file}\n{}\n{privileges}", icacls(&[], &t.0.join("mine")));
    // Trove meets it as it does in a comparison: first the directory, then the file.
    assert_eq!(d.list("mine").unwrap().len(), 1);
    assert_eq!(d.read("mine/letter.txt").unwrap(), Content::of(b"a letter"));
    for p in ["mine", "mine/letter.txt"] {
        let list = icacls(&[], &t.0.join(p));
        assert!(list.contains("BUILTIN\\Users:") && list.contains("(M)"), "{list}");
    }
    let before = d.stat("mine/letter.txt").unwrap().unwrap().stat;
    d.read("mine/letter.txt").unwrap();
    assert_eq!(d.stat("mine/letter.txt").unwrap().unwrap().stat, before, "it was changed again");

    // A file that is known under another name too may be anybody's, so its permissions stay.
    fs::write(out.0.join("system.dll"), "x").unwrap();
    fs::hard_link(out.0.join("system.dll"), t.0.join("planted.dll")).unwrap();
    close(&out.0.join("system.dll"));
    assert_eq!(d.read("planted.dll").unwrap_err().kind(), ErrorKind::PermissionDenied);
    assert!(!icacls(&[], &out.0.join("system.dll")).contains("Users"));

    // Files that come from the server can be used by everybody, and Trove's own directory by nobody.
    d.open_write(".trove/staging/new").unwrap();
    d.rename(".trove/staging/new", "new.txt").unwrap();
    assert!(icacls(&[], &t.0.join("new.txt")).contains("BUILTIN\\Users:"));
    assert!(!icacls(&[], &t.0.join(".trove")).contains("Users"));
    // Later, people here may only look.
    d.share(false).unwrap();
    d.open_up_all(&false.into()).unwrap();
    for p in ["mine", "mine/letter.txt", "new.txt"] {
        let list = icacls(&[], &t.0.join(p));
        assert!(list.contains("(RX)") && !list.contains("(M)"), "{list}");
    }
}
