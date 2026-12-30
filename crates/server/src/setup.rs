//! First run (docs/keys.md §6, docs/platforms.md §1).

use crate::{
    app::App,
    config::{Config, default_min_free, split_address},
    db::Tx,
    error::{ApiError, Code, Result},
    folders,
    keys::{clean_label, insert_key, key_json_by_id, with_secret},
    machine,
    ops::Call,
    status::space,
};
use rusqlite::Connection;
use serde_json::{Map, Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
};
use trove_core::time::now_ms;

/// What was found, in the words of somebody who does not run servers for a living.
fn checks(app: &App) -> Vec<Value> {
    let mut out = Vec::new();
    let mut add = |name: &str, result: &str, text: String, fix: Option<&str>| {
        out.push(json!({"name": name, "result": result, "text": text, "fix": fix}));
    };
    match machine::risky_for_database(&app.data) {
        Some("FUSE") if machine::host() == "unraid" => add(
            "Trove's own data",
            "warning",
            format!("{} goes through Unraid's /mnt/user, which is slow for a database.", app.data.display()),
            Some(
                "Change the data path in the container's settings to the pool itself, such as /mnt/cache/appdata/trove.",
            ),
        ),
        Some(kind) => add(
            "Trove's own data",
            if kind == "NFS" || kind == "SMB" { "problem" } else { "warning" },
            format!(
                "{} is on {kind}, which does not lock files reliably. The database could be damaged.",
                app.data.display()
            ),
            Some("Put Trove's data on a disk of this server. The files themselves can be anywhere."),
        ),
        None => add("Trove's own data", "ok", format!("{} is on a local disk.", app.data.display()), None),
    }
    let (free, total) = space(&app.data).unwrap_or((0, 0));
    if free < 1 << 30 {
        add(
            "Space for the database",
            "warning",
            format!("Only {} is free.", size(free)),
            Some("Free some space, or choose another disk."),
        );
    } else {
        add("Space for the database", "ok", format!("{} of {} is free.", size(free), size(total)), None);
    }
    // A certificate from the future is refused, and versions would expire at the wrong time.
    if now_ms() < 1_767_225_600_000 {
        add(
            "Clock",
            "problem",
            "The clock of this machine is wrong.".into(),
            Some("Set the date and time, or turn on network time."),
        );
    } else {
        add("Clock", "ok", "The clock looks right.".into(), None);
    }
    let m = &app.machine;
    if m.memory < 400 << 20 {
        add(
            "Memory",
            "warning",
            format!("{} is less than Trove was tested with.", size(m.memory)),
            Some("It should work, but give it 512 MB if you can."),
        );
    } else {
        let s = if m.cores == 1 { "" } else { "s" };
        add(
            "Machine",
            "ok",
            format!("{} processor core{s} and {} of memory.", m.cores, size(m.memory)),
            None,
        );
    }
    if let Err(e) = writable(&app.data.join("files")) {
        add(
            "Writing files",
            "problem",
            format!("Trove cannot write to {}: {e}", app.data.join("files").display()),
            Some("Give the user that Trove runs as permission to write there."),
        );
    }
    out
}

pub fn size(n: u64) -> String {
    let (mut v, mut unit) = (n as f64, "B");
    for u in ["KB", "MB", "GB", "TB", "PB"] {
        if v < 1000.0 {
            break;
        }
        (v, unit) = (v / 1000.0, u);
    }
    if v < 10.0 && unit != "B" { format!("{v:.1} {unit}") } else { format!("{v:.0} {unit}") }
}

fn writable(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let probe = dir.join(".trove-probe");
    fs::write(&probe, "")?;
    fs::remove_file(probe)
}

/// Places where files could live, the best first.
fn places(app: &App) -> Vec<Value> {
    let own = app.data.join("files");
    let mut dirs: Vec<PathBuf> = vec![own.clone()];
    dirs.extend(mounts_for_files().into_iter().filter(|m| {
        // Below /data only files/ can hold folders. The disk for the backup is no place for the files.
        !m.starts_with(&app.data) && !app.data.starts_with(m) && m != Path::new("/backup")
    }));
    let mut out: Vec<(bool, u64, Value)> = Vec::new();
    for d in dirs {
        let w = writable(&d);
        let Some((free, total)) = space(&d) else { continue };
        let note = match (&w, machine::risky_for_database(&d)) {
            (Err(e), _) => Some(format!("Trove cannot write here: {e}")),
            (_, Some("NFS" | "SMB")) => Some(
                "A network share. It works, and changes made by others are noticed within 10 minutes.".into(),
            ),
            _ => None,
        };
        let own = d == own;
        // Its own place is best, unless another disk has far more room.
        out.push((w.is_ok(), if own { free.saturating_mul(4) } else { free }, json!({
            "path": d, "free_bytes": free, "total_bytes": total, "note": note, "usable": w.is_ok(), "own": own,
            "spinning": machine::rotational(&d),
        })));
    }
    out.sort_by_key(|(ok, score, _)| std::cmp::Reverse((*ok, *score)));
    let mut seen: Vec<Value> = Vec::new();
    for (.., v) in out {
        if !seen.iter().any(|s| s["path"] == v["path"]) {
            seen.push(v);
        }
    }
    seen
}

/// Disks and shares that were mounted for keeping files.
pub fn mounts_for_files() -> Vec<PathBuf> {
    let system =
        ["/", "/boot", "/etc", "/proc", "/sys", "/dev", "/run", "/tmp", "/var/lib", "/usr", "/snap", "/nix"];
    // In a container, files such as /etc/hosts are mounted too. Systems mount what is plugged in below /run/media.
    let fits = |m: &Path| {
        m.starts_with("/run/media")
            || !system.iter().any(|s| m == Path::new(s) || (*s != "/" && m.starts_with(s)))
    };
    mounts().into_iter().filter(|m| m.is_dir() && fits(m)).collect()
}

fn mounts() -> Vec<PathBuf> {
    let text = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let mut out = Vec::new();
    for line in text.lines() {
        let Some((left, right)) = line.split_once(" - ") else { continue };
        let kind = right.split(' ').next().unwrap_or("");
        let real = [
            "ext2",
            "ext3",
            "ext4",
            "xfs",
            "btrfs",
            "zfs",
            "f2fs",
            "bcachefs",
            "ntfs3",
            "exfat",
            "nfs",
            "nfs4",
            "cifs",
            "smb3",
            "fuse.shfs",
            "fuseblk",
            "fuse.mergerfs",
            "9p",
            "virtiofs",
            "jfs",
            "reiserfs",
        ];
        if let Some(at) = left.split(' ').nth(4).filter(|_| real.contains(&kind)) {
            out.push(PathBuf::from(at.replace("\\040", " ").replace("\\134", "\\")));
        }
    }
    out
}

fn suggested(app: &App, places: &[Value]) -> Value {
    let best = places
        .first()
        .and_then(|p| p["path"].as_str())
        .map(PathBuf::from)
        .unwrap_or_else(|| app.data.join("files"));
    let host = machine::hostname();
    // Docker names containers by their ID, which says nothing to anybody.
    let random = host.len() == 12 && host.bytes().all(|b| b.is_ascii_hexdigit());
    let total = space(&best).map_or(0, |s| s.1);
    json!({
        "server_name": if random || host.is_empty() || host == "localhost" { "Trove".into() } else { host },
        "address": if machine::in_container() { Value::Null } else { machine::address().into() },
        "label": "Me",
        "library": best,
        "folder": {"name": "Files"},
        "retention_days": 30,
        "min_free_bytes": default_min_free(total),
    })
}

pub fn open(app: &App, code: &str) -> Result<()> {
    if !app.open_setup() {
        return Err(ApiError::of(Code::SetupDone));
    }
    app.check_code(code)
}

pub fn check_setup(call: &Call, c: &Connection) -> Result<Value> {
    open(&call.app, call.need("code"))?;
    let app = &call.app;
    let places = places(app);
    let suggested = suggested(app, &places);
    let checks = checks(app);
    let ok = !checks.iter().any(|c| c["result"] == "problem");
    Ok(json!({
        "ok": ok, "checks": checks, "places": places, "directories": folders::unsynced(app, c)?, "suggested": suggested,
        "host": machine::host(), "container": machine::in_container(), "data": app.data,
        "encrypted": app.tls.is_some(), "port": app.port, "version": env!("CARGO_PKG_VERSION"),
    }))
}

pub fn run_setup(call: &Call, tx: &mut Tx) -> Result<Value> {
    open(&call.app, call.need("code"))?;
    let app = &call.app;
    if checks(app).iter().any(|c| c["result"] == "problem") {
        return Err(ApiError::invalid("A check found a problem that would lose data. See check_setup."));
    }
    let label = clean_label("label", call.need("label"))?;
    let guess = suggested(app, &places(app));

    let mut settings = Map::new();
    for name in ["server_name", "address", "retention_days", "min_free_bytes"] {
        match call.args.get(name) {
            Some(v) => drop(settings.insert(name.into(), v.clone())),
            // What follows from the machine goes on following it. Only names are written down.
            None if matches!(name, "server_name" | "address") && !guess[name].is_null() => {
                settings.insert(name.into(), guess[name].clone());
            }
            None => {}
        }
    }
    if let Some(a) = settings.get("address").and_then(Value::as_str)
        && split_address(a).is_none()
    {
        return Err(ApiError::invalid(
            "address must look like nas.local or 192.168.1.20, with a port if needed",
        ));
    }
    let (before, after) = Config::update(tx.c, &settings)?;

    let library = call
        .text("library")
        .or(guess["library"].as_str())
        .map(PathBuf::from)
        .unwrap_or_else(|| app.data.join("files"));
    if library != app.data.join("files") {
        writable(&library)
            .map_err(|e| ApiError::invalid(format!("Trove cannot write to {}: {e}", library.display())))?;
        folders::add_root(&app.data, tx.c, &library, true)?;
    }
    let want = call.args.get("folder").unwrap_or(&guess["folder"]);
    let adopt = want["directory"].as_str();
    let name = want["name"].as_str().or_else(|| Path::new(adopt?).file_name()?.to_str()).unwrap_or("Files");
    let f = folders::add(tx, app, name, adopt)?;

    let (key, secret) = insert_key(tx, &label, &["admin".into()], &[(f.id.clone(), "owner".into())])?;
    folders::announce(tx, &f, adopt.is_some())?;
    if !after.is_empty() {
        crate::status::config_event(tx, before, after)?;
    }
    tx.fx.config = true;
    let mut v = with_secret(app, key_json_by_id(tx.c, &key)?, &secret);
    // The link has to carry the address that was just chosen, which is not in force before the commit.
    v["pairing_link"] = app.pairing_link_with(&Config::load(tx.c)?, &secret).into();
    Ok(v)
}
