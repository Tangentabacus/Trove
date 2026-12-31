//! On-demand files with the real Windows, and a server that is only a list.
#![cfg(windows)]
use bytes::Bytes;
use std::{
    fs,
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use trove_client::{
    Result,
    cloud::{self, Read, Source},
};
use trove_core::hash::{BLOCK_SIZE, Content, Hash};
use trove_engine::{
    fs::{FileKind, Fs, Meta},
    realfs::RealFs,
};

struct Shelf {
    all: Vec<(Content, Vec<u8>)>,
    given: AtomicU64,
    /// What lies behind this cannot be had.
    most: AtomicU64,
}
impl Source for Shelf {
    fn content(&self, h: &Hash) -> Option<Content> {
        self.all.iter().find(|c| c.0.hash == *h).map(|c| c.0.clone())
    }
    fn read(&self, h: &Hash, start: u64, end: u64, each: &mut dyn FnMut(Bytes) -> Result<()>) -> Read {
        let Some((_, d)) = self.all.iter().find(|c| c.0.hash == *h) else { return Read::Gone };
        let mut at = start;
        for part in d[start as usize..end as usize].chunks(100_000) {
            if at >= self.most.load(Ordering::Relaxed) {
                return Read::Gone;
            }
            at += part.len() as u64;
            self.given.fetch_add(part.len() as u64, Ordering::Relaxed);
            if each(Bytes::copy_from_slice(part)).is_err() {
                return Read::Stopped;
            }
        }
        Read::Done
    }
    fn log(&self, what: &str) {
        println!("log: {what}");
    }
}

struct Place {
    dir: PathBuf,
    id: String,
}
impl Drop for Place {
    fn drop(&mut self) {
        let _ = cloud::detach(&self.dir, &self.id);
        let _ = fs::remove_dir_all(&self.dir);
    }
}
fn place(name: &str) -> Place {
    let dir = PathBuf::from(std::env::var_os("USERPROFILE").unwrap())
        .join(format!("trove-cloud-{name}-{}", std::process::id()));
    fs::create_dir_all(dir.join(".trove/staging")).unwrap();
    Place { dir, id: format!("fld_test_{name}_{}", std::process::id()) }
}
fn noise(n: usize) -> Vec<u8> {
    let mut x = 88172645463325252u64;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x as u8
    };
    (0..n).map(|_| next()).collect()
}
fn see(fs: &RealFs, path: &str) -> Meta {
    let one = fs.stat(path).unwrap().unwrap_or_else(|| panic!("{path} is gone"));
    let (dir, name) = trove_engine::fs::split(path);
    let all = fs.list(dir).unwrap();
    let two = all.into_iter().find(|l| l.name.as_deref() == Ok(name)).unwrap().meta.unwrap();
    println!("{path}: {:?} {:?} {:?}", one.kind, one.cloud, one.stat);
    assert_eq!(one.cloud, two.cloud, "{path}: a listing says something else");
    assert_eq!(one.kind, two.kind);
    assert!(one.kind == FileKind::Dir || one.stat == two.stat, "{:?} {:?}", one.stat, two.stat);
    one
}
/// Copies a file with another program, as only others may cause a download.
fn copy_elsewhere(from: &Path) -> std::result::Result<Vec<u8>, String> {
    let to = std::env::temp_dir().join(format!(
        "copy-{}-{}",
        std::process::id(),
        from.file_name().unwrap().display()
    ));
    let _ = fs::remove_file(&to);
    let script = format!(
        "[IO.File]::WriteAllBytes('{}', [IO.File]::ReadAllBytes('{}'))",
        to.display(),
        from.display()
    );
    let out = Command::new("powershell").args(["-NoProfile", "-Command", &script]).output().unwrap();
    let data = fs::read(&to).map_err(|_| String::from_utf8_lossy(&out.stderr).into_owned());
    let _ = fs::remove_file(&to);
    data
}
fn attrib(flags: &[&str], p: &Path) {
    assert!(Command::new("attrib").args(flags).arg(p).status().unwrap().success());
}

#[test]
fn files_come_and_go() {
    let at = place("files");
    let (small, big) = (b"a letter from the server".to_vec(), noise(3 * BLOCK_SIZE + 12_345));
    let all: Vec<_> = [small.clone(), big.clone()].into_iter().map(|d| (Content::of(&d), d)).collect();
    let (h_small, h_big) = (all[0].0.hash, all[1].0.hash);
    let shelf = Arc::new(Shelf { all, given: AtomicU64::new(0), most: AtomicU64::new(u64::MAX) });

    // A folder that was synced before, with real files in it.
    fs::create_dir(at.dir.join("Old")).unwrap();
    fs::write(at.dir.join("Old/paper.txt"), "written long ago").unwrap();

    assert!(!cloud::registered(&at.dir));
    let root = cloud::attach(&at.dir, &at.id, "Test", true, true, shelf.clone()).unwrap();
    assert!(cloud::registered(&at.dir));
    assert_eq!(cloud::windows_frees(&at.dir), Some(true));
    assert!(!cloud::registered(&at.dir.join("Old")));
    let real = RealFs::open(&at.dir).unwrap();
    real.set_on_demand(true);
    see(&real, "Old");
    println!("root: {:?}", real.stat("").unwrap().unwrap().cloud);

    // ---- Marking what is here changes nothing in it
    let paper = see(&real, "Old/paper.txt");
    assert!(!paper.cloud.marked);
    let h_paper = Content::of(b"written long ago").hash;
    let s = real.mark("Old/paper.txt", &paper.stat, Some(&h_paper), false).unwrap();
    let m = see(&real, "Old/paper.txt");
    assert!(m.cloud.is_settled() && !m.cloud.online);
    assert_eq!(m.stat, s);
    assert!(m.stat.same_times(&paper.stat) || m.stat.change_ns != paper.stat.change_ns);
    assert_eq!(real.stands_for("Old/paper.txt").unwrap(), Some((s, h_paper)));
    real.mark("Old", &see(&real, "Old").stat, None, false).unwrap();
    assert!(see(&real, "Old").cloud.is_settled());
    assert_eq!(real.read("Old/paper.txt").unwrap().hash, h_paper);

    // ---- Files that are online only
    real.make_online(".trove/staging/new-1", small.len() as u64, 1_700_000_000_000, &h_small).unwrap();
    real.make_online(".trove/staging/new-2", big.len() as u64, 1_700_000_000_000, &h_big).unwrap();
    real.prepare(".trove/staging/new-2", 1_700_000_001_000, "", None).unwrap();
    real.rename(".trove/staging/new-1", "Old/letter.txt").unwrap();
    real.rename(".trove/staging/new-2", "film.bin").unwrap();
    for (p, h, size) in [("Old/letter.txt", h_small, small.len()), ("film.bin", h_big, big.len())] {
        let m = see(&real, p);
        assert!(m.kind == FileKind::File && m.cloud.online && m.cloud.is_settled(), "{p}");
        assert_eq!(m.stat.size, size as u64);
        assert_eq!(real.stands_for(p).unwrap().unwrap().1, h);
        // Trove itself never downloads by accident.
        println!("reading {p}: {:?}", real.read(p).err());
        assert!(see(&real, p).cloud.online);
    }
    assert_eq!(shelf.given.load(Ordering::Relaxed), 0);
    assert_eq!(see(&real, "film.bin").stat.mtime_ns, 1_700_000_001_000_000_000);

    // ---- Opening
    let before = see(&real, "Old/letter.txt").stat;
    assert_eq!(copy_elsewhere(&at.dir.join("Old/letter.txt")).unwrap(), small);
    std::thread::sleep(std::time::Duration::from_millis(500));
    let after = see(&real, "Old/letter.txt");
    assert!(!after.cloud.online && after.cloud.is_settled());
    assert_eq!((after.stat.size, after.stat.mtime_ns), (before.size, before.mtime_ns));
    assert_eq!(real.read("Old/letter.txt").unwrap().hash, h_small);
    assert!(copy_elsewhere(&at.dir.join("film.bin")).unwrap() == big);
    // Windows notes that it is complete a moment after the reader has everything.
    for _ in 0..50 {
        if !see(&real, "film.bin").cloud.online {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(!see(&real, "film.bin").cloud.online);

    // ---- Freeing, and downloading on request
    let s = real.free("film.bin").unwrap();
    let m = see(&real, "film.bin");
    assert!(m.cloud.online && m.cloud.is_settled() && m.stat == s);
    std::thread::sleep(std::time::Duration::from_millis(50));
    let gone = see(&real, "film.bin").stat.change_ns;
    real.fill("film.bin").unwrap();
    assert!(!see(&real, "film.bin").cloud.online);
    // Disk::free_old goes by this, so that what somebody opened again is not freed at once.
    assert!(see(&real, "film.bin").stat.change_ns > gone);
    assert_eq!(real.read("film.bin").unwrap().hash, h_big);
    assert!(real.freeable().iter().any(|f| f.2 == "film.bin"));

    // ---- A check-up reads what is here, and that does not count as using it
    let used = |p: &str| fs::metadata(at.dir.join(p)).unwrap().last_access_time();
    let (before, was) = (see(&real, "film.bin").stat, used("film.bin"));
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert_eq!(Content::read(real.open_unnoticed("film.bin").unwrap()).unwrap().hash, h_big);
    assert_eq!((see(&real, "film.bin").stat, used("film.bin")), (before, was));

    // ---- Nobody frees a file that lost its mark, which is what happens to a damaged one
    let good = see(&real, "film.bin").stat;
    real.unmark("film.bin");
    let m = see(&real, "film.bin");
    assert!(!m.cloud.in_sync && !m.cloud.online);
    assert_eq!((m.stat.size, m.stat.mtime_ns, &m.stat.file_id), (good.size, good.mtime_ns, &good.file_id));
    assert!(real.free("film.bin").is_err());
    assert!(!real.freeable().iter().any(|f| f.2 == "film.bin"));
    real.mark("film.bin", &m.stat, Some(&h_big), false).unwrap();
    assert!(see(&real, "film.bin").cloud.is_settled());

    // ---- What a right click asks for
    attrib(&["+P", "-U"], &at.dir.join("film.bin"));
    let m = see(&real, "film.bin");
    assert!(m.cloud.keep && !m.cloud.free);
    assert!(!real.freeable().iter().any(|f| f.2 == "film.bin"));
    attrib(&["+U", "-P"], &at.dir.join("film.bin"));
    let m = see(&real, "film.bin");
    assert!(m.cloud.free && !m.cloud.keep && !m.cloud.is_settled());
    real.free("film.bin").unwrap();
    let m = see(&real, "film.bin");
    assert!(m.cloud.online && m.cloud.is_settled());

    // ---- What arrived of a file that could not be read to its end goes too
    assert!(!real.freeable().iter().any(|f| f.2 == "film.bin"));
    shelf.most.store(2 * BLOCK_SIZE as u64, Ordering::Relaxed);
    copy_elsewhere(&at.dir.join("film.bin")).unwrap_err();
    shelf.most.store(u64::MAX, Ordering::Relaxed);
    assert!(see(&real, "film.bin").cloud.online);
    let part = |real: &RealFs| real.freeable().into_iter().find(|f| f.2 == "film.bin").map(|f| f.1);
    println!("a part is here: {:?}", part(&real));
    assert!(part(&real).unwrap() >= BLOCK_SIZE as u64);
    real.free("film.bin").unwrap();
    assert_eq!(part(&real), None);
    let m = see(&real, "film.bin");
    assert!(m.cloud.online && m.cloud.is_settled());

    // ---- Changing a file ends the mark, so that it cannot be freed
    fs::write(at.dir.join("Old/letter.txt"), "my own words").unwrap();
    let m = see(&real, "Old/letter.txt");
    assert!(!m.cloud.in_sync && !m.cloud.online);
    assert_eq!(real.stands_for("Old/letter.txt").unwrap(), None);
    assert!(real.free("Old/letter.txt").is_err());
    assert_eq!(fs::read(at.dir.join("Old/letter.txt")).unwrap(), b"my own words");
    let mine = Content::of(b"my own words").hash;
    let s = real.mark("Old/letter.txt", &m.stat, Some(&mine), false).unwrap();
    assert_eq!(real.stands_for("Old/letter.txt").unwrap(), Some((s, mine)));
    // Somebody is writing to it.
    let open = fs::OpenOptions::new().write(true).open(at.dir.join("Old/letter.txt")).unwrap();
    let now = see(&real, "Old/letter.txt").stat;
    assert_eq!(
        real.mark("Old/letter.txt", &now, Some(&mine), false).unwrap_err().kind(),
        std::io::ErrorKind::ResourceBusy
    );
    drop(open);

    // Adding to a file that is online only brings the rest here first.
    let script = format!("[IO.File]::AppendAllText('{}', 'more')", at.dir.join("film.bin").display());
    println!("{:?}", Command::new("powershell").args(["-NoProfile", "-Command", &script]).output().unwrap());
    let m = see(&real, "film.bin");
    println!("after adding: {:?} {:?}", m.cloud, real.stands_for("film.bin"));
    assert!(!m.cloud.in_sync);
    let mut more = big.clone();
    more.extend(b"more");
    if m.cloud.online {
        real.fill("film.bin").unwrap();
    }
    assert_eq!(real.read("film.bin").unwrap().hash, Content::of(&more).hash);

    // ---- Moving a directory with all kinds in it
    real.make_online(".trove/staging/new-3", small.len() as u64, 1_700_000_000_000, &h_small).unwrap();
    real.rename(".trove/staging/new-3", "Old/again.txt").unwrap();
    real.rename("Old", "New").unwrap();
    assert!(see(&real, "New/again.txt").cloud.online);
    real.make_online(".trove/staging/new-4", small.len() as u64, 1_700_000_000_000, &h_small).unwrap();
    real.remove(".trove/staging/new-4").unwrap();

    // ---- Nobody answers
    drop(root);
    let e = copy_elsewhere(&at.dir.join("New/again.txt")).unwrap_err();
    println!("without Trove: {e}");
    assert!(see(&real, "New/again.txt").cloud.online);
    // The user does not want Windows to free files. Everything else goes on as before.
    let root = cloud::attach(&at.dir, &at.id, "Test", false, true, shelf.clone()).unwrap();
    assert_eq!(cloud::windows_frees(&at.dir), Some(false));
    assert!(see(&real, "New/again.txt").cloud.online);
    assert_eq!(copy_elsewhere(&at.dir.join("New/again.txt")).unwrap(), small);
    real.free("New/again.txt").unwrap();
    drop(root);
    let root = cloud::attach(&at.dir, &at.id, "Test", true, true, shelf).unwrap();
    assert_eq!(cloud::windows_frees(&at.dir), Some(true));
    assert_eq!(copy_elsewhere(&at.dir.join("New/again.txt")).unwrap(), small);
    real.free("New/again.txt").unwrap();

    // ---- An ordinary folder again: what is here stays, and the rest goes
    drop(root);
    cloud::detach(&at.dir, &at.id).unwrap();
    assert!(!cloud::registered(&at.dir));
    real.set_on_demand(false);
    assert_eq!(fs::read(at.dir.join("New/paper.txt")).unwrap(), b"written long ago");
    assert_eq!(fs::read(at.dir.join("New/letter.txt")).unwrap(), b"my own words");
    assert_eq!(fs::read(at.dir.join("film.bin")).unwrap().len(), more.len());
    println!("left: {:?}", real.stat("New/again.txt").unwrap());
    let a = fs::metadata(at.dir.join("New/paper.txt")).unwrap().file_attributes();
    assert_eq!(a & 0x400, 0, "still a cloud file");
}
