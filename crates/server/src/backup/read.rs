//! `trove-server read-backup`: single files out of a backup, encrypted or not, on a disk or in the cloud.

use super::{
    held, held_for, mark,
    place::{Place, TOP, TOP_SEALED, Target, failed},
    plan,
    seal::Held,
    secret,
};
use crate::error::{ApiError, Result};
use rusqlite::{Connection, OpenFlags};
use std::{
    fs,
    io::{self, Write},
    path::Path,
};
use trove_core::{id, name, time::now_ms};

/// The backup of this server, for which no password is needed as long as the server has its key.
fn own(data: &Path) -> Result<Place> {
    let db = data.join("trove.db");
    let none = || ApiError::invalid("No backup is set up here. Name its directory with --from.");
    if !db.exists() {
        return Err(none());
    }
    let c = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    c.busy_timeout(std::time::Duration::from_secs(30))?;
    let p = plan(&c)?.ok_or_else(none)?;
    let mut place = Place::open(&p.target, &secret(data), p.encrypted)?;
    if p.encrypted {
        place.unlock(held_for(data, &p.backup_id)?.seal()?);
    }
    Ok(place)
}

fn at(data: &Path, dir: &Path) -> Result<Place> {
    // Either the directory of the backup or the one it is in.
    let dir = fs::canonicalize(dir)?;
    let (up, encrypted) = match dir.file_name().and_then(|n| n.to_str()) {
        Some(n) if n == TOP || n == TOP_SEALED => (dir.parent().unwrap_or(&dir), n == TOP_SEALED),
        _ => (&*dir, dir.join(TOP_SEALED).exists()),
    };
    let mut place = Place::open(&Target::Directory { path: up.into() }, "", encrypted)?;
    let m =
        mark(&place)?.ok_or_else(|| ApiError::invalid(format!("There is no backup in {}", dir.display())))?;
    if let Some(lock) = m.lock.filter(|_| encrypted) {
        let h = match held(data).filter(|h| h.backup_id == m.backup_id) {
            Some(h) => h,
            None => Held::open(&m.backup_id, &lock, &password()?)?,
        };
        place.unlock(h.seal()?);
    }
    Ok(place)
}

fn password() -> io::Result<String> {
    if let Ok(p) = std::env::var("TROVE_BACKUP_PASSWORD") {
        return Ok(p);
    }
    eprint!("The password of the backup: ");
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(line)
}

/// Lists the files with `text` in their path, or copies them to a directory.
pub fn read_backup(data: &Path, from: Option<&Path>, to: Option<&Path>, text: &str) -> Result<()> {
    let place = match from {
        Some(dir) => at(data, dir)?,
        None => own(data)?,
    };
    let text = name::key(text);
    let (mut n, mut unknown, mut bad) = (0u64, 0u64, 0u64);
    for top in ["Files", "Older"] {
        place.list(top, &mut |some| {
            for (at, size) in some {
                let Some(path) = place.readable(&at) else {
                    unknown += 1;
                    continue;
                };
                if !name::key(&path).contains(&text) {
                    continue;
                }
                n += 1;
                let Some(to) = to else {
                    writeln!(io::stdout(), "{path}  ({size} bytes)")?;
                    continue;
                };
                match copy(&place, &at, &path, to) {
                    Ok(()) => writeln!(io::stdout(), "{path}")?,
                    // One bad file does not hold up the others.
                    Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                        eprintln!("{path}: {e}");
                        bad += 1;
                    }
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        })?;
    }
    if unknown > 0 {
        eprintln!("{unknown} files there do not belong to this backup.");
    }
    if n == 0 {
        return Err(ApiError::invalid("No file in the backup matches."));
    }
    if bad > 0 {
        return Err(ApiError::invalid(format!("{bad} of {n} files are damaged and were not copied.")));
    }
    Ok(())
}

fn copy(place: &Place, at: &str, path: &str, to: &Path) -> io::Result<()> {
    if !path.split('/').all(name::windows_ok) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "This name cannot be used"));
    }
    let to = to.join(path);
    fs::create_dir_all(to.parent().ok_or_else(|| failed("No directory was named"))?)?;
    // Under another name until it is whole. Nothing that is there is replaced.
    if to.exists() {
        return Err(failed(format!("{} is there already", to.display())));
    }
    let mut from = place.get(at)?.ok_or_else(|| failed("It is not there any more"))?;
    let part = to.with_file_name(id::new(".trove-part-", now_ms()));
    let mut f = fs::File::create_new(&part)?;
    let done = (|| {
        io::copy(&mut from, &mut f)?;
        f.sync_all()?;
        fs::rename(&part, &to)
    })();
    if done.is_err() {
        let _ = fs::remove_file(&part);
    }
    done
}
