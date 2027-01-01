//! `trove-server read-backup`: single files out of a backup, encrypted or not, on a disk or in the cloud.

use super::{
    PLACES, fetch, held, held_for, mark, open_places,
    place::{Place, TOP, TOP_SEALED, Target, failed},
    plan,
    seal::Held,
    secret,
};
use crate::error::{ApiError, Result};
use rusqlite::{Connection, OpenFlags, params};
use rustix::termios::{self, LocalModes, OptionalActions, SpecialCodeIndex};
use std::{
    fs,
    io::{self, Write},
    os::fd::AsFd,
    path::{Path, PathBuf},
};
use trove_core::{
    hash::{Content, Hash},
    id, name,
    time::now_ms,
};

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
    let stdin = io::stdin();
    if !termios::isatty(&stdin) {
        let mut line = String::new();
        stdin.read_line(&mut line)?;
        return Ok(line);
    }
    eprint!("(it is not shown while you type) ");
    let line = typed(&stdin);
    eprintln!();
    line
}

/// Reads a line from a terminal without showing it.
fn typed(from: impl AsFd) -> io::Result<String> {
    const CTRL_C: u8 = 3;
    let before = termios::tcgetattr(&from)?;
    let mut quiet = before.clone();
    // Ctrl+C would end the program before it could turn this back, so it ends the line instead.
    quiet.local_modes.remove(LocalModes::ECHO | LocalModes::ISIG);
    quiet.special_codes[SpecialCodeIndex::VEOL] = CTRL_C;
    termios::tcsetattr(&from, OptionalActions::Now, &quiet)?;
    let line = (|| {
        let (mut line, mut b) = (Vec::new(), [0; 1]);
        while rustix::io::retry_on_intr(|| rustix::io::read(&from, &mut b))? == 1 && b[0] != b'\n' {
            if b[0] == CTRL_C {
                return Err(failed("Stopped"));
            }
            line.push(b[0]);
        }
        String::from_utf8(line).map_err(|_| failed("The password is not valid text"))
    })();
    termios::tcsetattr(&from, OptionalActions::Now, &before)?;
    line
}

/// What the backup's own list says about its files, fetched to where the files go.
struct List {
    file: PathBuf,
    c: Option<Connection>,
}

enum Verdict {
    Right,
    /// The list does not know the file, or a backup that broke off was about to replace it.
    Unknown,
    /// Damaged, or it changed places with another.
    Wrong,
}

impl List {
    fn fetch(place: &Place, dir: &Path) -> List {
        let file = dir.join(id::new(".trove-list-", now_ms()));
        let c = match fetch(place, PLACES, &file) {
            Ok(true) => open_places(&file).ok().filter(|c| {
                c.execute_batch(
                    "CREATE INDEX IF NOT EXISTS file_at ON file (at); CREATE INDEX IF NOT EXISTS moved_at ON moved (at);",
                )
                .is_ok()
                    && c.query_row("PRAGMA quick_check(1)", [], |r| r.get(0)) == Ok("ok".to_string())
            }),
            _ => None,
        };
        List { file, c }
    }

    fn judge(&self, at: &str, is: &Hash) -> Result<Verdict> {
        let Some(c) = &self.c else { return Ok(Verdict::Unknown) };
        // A hash of nothing but zeros stands for a file that the server had not put there.
        let (right, wrong): (bool, bool) = c
            .prepare_cached(
                "WITH known(hash, moving) AS (
                   SELECT hash, EXISTS (SELECT 1 FROM moved m WHERE m.hash=file.hash) FROM file WHERE at=?1
                   UNION ALL SELECT hash, 0 FROM older WHERE at=?1
                   UNION ALL SELECT hash, 0 FROM moved WHERE at=?1)
                 SELECT ifnull(max(hash=?2),0), ifnull(min(moving=0),0) FROM known WHERE hash<>zeroblob(32)",
            )?
            .query_row(params![at, is.as_bytes()], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(match (right, wrong) {
            (true, _) => Verdict::Right,
            (false, true) => Verdict::Wrong,
            (false, false) => Verdict::Unknown,
        })
    }
}

impl Drop for List {
    fn drop(&mut self) {
        self.c = None;
        let _ = fs::remove_file(&self.file);
    }
}

/// Where files go that are not what the list says.
const DOUBTFUL: &str = "Doubtful";

/// Lists the files with `text` in their path, or copies them to a directory.
pub fn read_backup(data: &Path, from: Option<&Path>, to: Option<&Path>, text: &str) -> Result<()> {
    let place = match from {
        Some(dir) => at(data, dir)?,
        None => own(data)?,
    };
    let text = name::key(text);
    let mut list = match to {
        Some(to) => {
            fs::create_dir_all(to)?;
            Some(List::fetch(&place, to))
        }
        None => None,
    };
    let (mut n, mut unknown, mut bad) = (0u64, 0u64, 0u64);
    let (mut unsure, mut doubtful) = (0u64, 0u64);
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
                let (Some(to), Some(list)) = (to, &mut list) else {
                    writeln!(io::stdout(), "{path}  ({size} bytes)")?;
                    continue;
                };
                match copy(&place, list, &at, &path, to) {
                    Ok(Verdict::Wrong) => {
                        eprintln!("{path}: this is not what the backup's list says");
                        doubtful += 1;
                    }
                    Ok(v) => {
                        unsure += u64::from(matches!(v, Verdict::Unknown));
                        writeln!(io::stdout(), "{path}")?;
                    }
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
    if unsure > 0 {
        eprintln!(
            "{unsure} of {n} files are not on the backup's list, so nothing could check whether they are the right ones."
        );
    }
    if n == 0 {
        return Err(ApiError::invalid("No file in the backup matches."));
    }
    let mut faults = Vec::new();
    if bad > 0 {
        faults.push(format!("{bad} of {n} files are damaged and were not copied."));
    }
    if doubtful > 0 {
        faults.push(format!(
            "{doubtful} of {n} files are in the directory {DOUBTFUL}: they are damaged, or somebody put another file in their place."
        ));
    }
    if faults.is_empty() { Ok(()) } else { Err(ApiError::invalid(faults.join("\n"))) }
}

fn copy(place: &Place, list: &mut List, at: &str, path: &str, to: &Path) -> io::Result<Verdict> {
    if !path.split('/').all(name::windows_ok) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "This name cannot be used"));
    }
    // Nothing that is there is replaced.
    let free = |to: PathBuf| match to.exists() {
        true => Err(failed(format!("{} is there already", to.display()))),
        false => Ok(to),
    };
    let good = free(to.join(path))?;
    let mut from = place.get(at)?.ok_or_else(|| failed("It is not there any more"))?;
    // Under another name until it is whole.
    let part = to.join(id::new(".trove-part-", now_ms()));
    let mut f = fs::File::create_new(&part)?;
    let done = (|| {
        io::copy(&mut from, &mut f)?;
        f.sync_all()?;
        let is = Content::read(fs::File::open(&part)?)?.hash;
        let judge = |list: &List| list.judge(at, &is).map_err(|e| failed(e.message));
        let mut v = judge(list)?;
        if matches!(v, Verdict::Wrong) {
            // A backup may have been made in the meantime.
            *list = List::fetch(place, to);
            v = judge(list)?;
        }
        let to = match v {
            Verdict::Wrong => free(to.join(DOUBTFUL).join(path))?,
            _ => good,
        };
        fs::create_dir_all(to.parent().ok_or_else(|| failed("No directory was named"))?)?;
        fs::rename(&part, &to)?;
        Ok(v)
    })();
    if done.is_err() {
        let _ = fs::remove_file(&part);
    }
    done
}
