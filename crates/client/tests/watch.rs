//! Hints from the file system arrive, with paths that the engine understands.
use std::{fs, sync::mpsc, time::Duration};
use trove_client::watch::{News, Watcher};

#[test]
fn hears_what_happens() {
    let dir = std::env::temp_dir().join(format!("trove-watch-{}", std::process::id()));
    fs::create_dir_all(dir.join("a")).unwrap();
    let (tell, hear) = mpsc::channel();
    let w = Watcher::new(&dir, move |n| drop(tell.send(n))).unwrap();
    let wait = |path: &str| {
        loop {
            match hear.recv_timeout(Duration::from_secs(10)) {
                Ok(News::At(p)) if p == path => return,
                Ok(_) => {}
                Err(e) => panic!("nothing about {path}: {e}"),
            }
        }
    };
    fs::write(dir.join("a/Grüße.txt"), "1").unwrap();
    wait("a/Grüße.txt");
    fs::rename(dir.join("a/Grüße.txt"), dir.join("b.txt")).unwrap();
    wait("b.txt");
    fs::remove_file(dir.join("b.txt")).unwrap();
    wait("b.txt");
    // More than fits in any buffer. Either all of it arrives, or the loss does.
    for i in 0..20_000 {
        fs::write(dir.join(format!("a/a rather long name to fill the buffer {i}.txt")), "").unwrap();
    }
    fs::write(dir.join("last"), "").unwrap();
    let mut heard = false;
    while let Ok(n) = hear.recv_timeout(Duration::from_secs(5)) {
        heard |= matches!(n, News::Lost) || matches!(&n, News::At(p) if p == "last");
        if heard {
            break;
        }
    }
    assert!(heard);
    drop(w);
    fs::remove_dir_all(dir).unwrap();
}
