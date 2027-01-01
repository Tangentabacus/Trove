//! What is wrong with this server right now (docs/alerts.md). `get_status` lists it, the overview page shows
//! it, and `alerts` tells people about it.
//!
//! To add a kind of problem, write a function that returns it for as long as it lasts, and put the function
//! in `SOURCES`. Everything else follows by itself.

use crate::{
    app::App,
    config::DAY,
    db::meta,
    error::Result,
    status::{disks, silent},
};
use rusqlite::Connection;
use serde_json::Value;

pub struct Problem {
    /// Together with `about` this says which problem it is, so neither may change while it lasts.
    pub kind: &'static str,
    /// The ID or path of what has the problem, or nothing if there can be only one.
    pub about: String,
    /// Files are in danger or syncing has stopped. People are reminded of it while it lasts.
    pub serious: bool,
    /// How long it has to last before anybody is told, in minutes.
    pub wait: i64,
    /// A few words, for the subject of an email.
    pub title: &'static str,
    /// What is wrong and what to do, in plain English. It passes through mail servers and push services, so
    /// it must not contain names of files or directories.
    pub text: String,
    /// More that is only shown in Trove itself.
    pub detail: Option<String>,
}

impl Problem {
    pub fn id(&self) -> String {
        format!("{}:{}", self.kind, self.about)
    }
}

/// Looks for one kind of problem at the given time. It runs once a minute and for every `get_status`, so it
/// has to be quick. It must read with the connection it gets and not ask `App` for another.
pub type Source = fn(&App, &Connection, i64) -> Result<Vec<Problem>>;

pub const SOURCES: &[Source] = &[
    crate::guard::problems,
    missing_folders,
    full_disks,
    damaged_files,
    stopped_folders,
    silent_computers,
    old_snapshot,
    crate::backup::problems,
    lost_alerts,
    crate::superadmin::news,
    away,
    crate::meter::problems,
];

pub fn current(app: &App, c: &Connection, now: i64) -> Result<Vec<Problem>> {
    let mut out = Vec::new();
    for s in SOURCES {
        out.extend(s(app, c, now)?);
    }
    Ok(out)
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn missing_folders(app: &App, c: &Connection, _: i64) -> Result<Vec<Problem>> {
    let (_, missing) = disks(app, c)?;
    Ok(missing
        .iter()
        .map(|f| Problem {
            kind: "folder_missing",
            about: text(&f["folder_id"]).into(),
            serious: true,
            // Disks can take a while to appear after a restart.
            wait: 10,
            title: "Disk not found",
            text: format!(
                "The disk of {} is not there, so it has stopped syncing. It goes on by itself when the disk is back.",
                text(&f["name"])
            ),
            detail: Some(text(&f["directory"]).into()),
        })
        .collect())
}

fn full_disks(app: &App, c: &Connection, _: i64) -> Result<Vec<Problem>> {
    let (disks, _) = disks(app, c)?;
    let gb = |v: &Value| format!("{:.1} GB", v.as_u64().unwrap_or(0) as f64 / 1e9);
    let low = disks.iter().filter(|d| d["low"] == true);
    Ok(low
        .map(|d| {
            let holds: Vec<&str> = d["holds"].as_array().into_iter().flatten().map(text).collect();
            Problem {
                kind: "disk_low",
                about: text(&d["path"]).into(),
                serious: true,
                wait: 10,
                title: "Disk nearly full",
                text: format!(
                    "The disk that holds {} is nearly full: {} left. New files are refused until there is more than {}.",
                    listed(&holds),
                    gb(&d["free_bytes"]),
                    gb(&d["min_free_bytes"])
                ),
                detail: Some(text(&d["path"]).into()),
            }
        })
        .collect())
}

fn listed(names: &[&str]) -> String {
    match names {
        [] => "Trove".into(),
        [a] => (*a).into(),
        [a, b] => format!("{a} and {b}"),
        [a, rest @ ..] => format!("{a} and {} others", rest.len()),
    }
}

fn damaged_files(_: &App, c: &Connection, _: i64) -> Result<Vec<Problem>> {
    let n: i64 = c.query_row("SELECT count(*) FROM library WHERE damaged=1", [], |r| r.get(0))?;
    let (files, they) = if n == 1 { ("file", "is") } else { ("files", "are") };
    let p = Problem {
        kind: "files_damaged",
        about: String::new(),
        serious: true,
        // A computer that is connected repairs them within minutes. A failing disk is worth a message anyway.
        wait: 0,
        title: "Damaged files",
        text: format!(
            "{n} {files} on the server's disk {they} damaged. Trove repairs what it can as soon as a computer with a good copy connects. The disk may be failing, so check it."
        ),
        detail: None,
    };
    Ok(if n > 0 { vec![p] } else { vec![] })
}

/// Computers that gave up on a folder and wait for their user.
fn stopped_folders(_: &App, c: &Connection, _: i64) -> Result<Vec<Problem>> {
    let mut q = c.prepare_cached(
        "SELECT device_id, folder_id, d.name, f.name, s.status FROM device_folder s
         JOIN device d USING (device_id) JOIN folder f USING (folder_id)
         WHERE d.revoked_at IS NULL AND f.removed_at IS NULL AND s.status LIKE '%\"stopped\"%'",
    )?;
    type Row = (String, String, String, String, String);
    let rows = q
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
        .collect::<rusqlite::Result<Vec<Row>>>()?;
    let mut out = Vec::new();
    for (device, folder, computer, name, status) in rows {
        let v: Value = serde_json::from_str(&status).unwrap_or_default();
        if v["state"] == "stopped" {
            out.push(Problem {
                kind: "sync_stopped",
                about: format!("{device}/{folder}"),
                serious: true,
                wait: 60,
                title: "Syncing has stopped",
                text: format!(
                    "{computer} has stopped syncing {name}. Open Trove on that computer to settle it."
                ),
                detail: v["reason"].as_str().map(String::from),
            });
        }
    }
    Ok(out)
}

fn silent_computers(app: &App, c: &Connection, now: i64) -> Result<Vec<Problem>> {
    Ok(silent(c, now - app.config().silent_after_days * DAY)?
        .into_iter()
        .map(|d| {
            let days = d.last_seen_at.map_or(0, |t| (now - t) / DAY);
            Problem {
                kind: "device_silent",
                about: d.device_id,
                // It may well be switched off on purpose.
                serious: false,
                // After a long stop of the server, everybody has been silent for a moment.
                wait: 60,
                title: "Computer not connecting",
                text: format!(
                    "{} ({}) has not connected for {days} day{}. Changes made on it are not on the server. If it is not used any more, cut it off in Trove.",
                    d.name,
                    d.key_label,
                    if days == 1 { "" } else { "s" }
                ),
                detail: None,
            }
        })
        .collect())
}

fn old_snapshot(app: &App, c: &Connection, now: i64) -> Result<Vec<Problem>> {
    let last = meta(c, "snapshot_at")?.and_then(|t| t.parse().ok()).unwrap_or(app.started);
    let p = Problem {
        kind: "snapshot_old",
        about: String::new(),
        serious: true,
        // A server that was off for days writes one soon after it starts.
        wait: 60,
        title: "Database copy failing",
        text: format!(
            "Trove could not write its nightly copy of its own database for {} days. Its log says why.",
            (now - last) / DAY
        ),
        detail: None,
    };
    Ok(if now - last > 3 * DAY { vec![p] } else { vec![] })
}

/// The way for computers on other networks. Nobody notices at home that it has ended.
fn away(app: &App, c: &Connection, now: i64) -> Result<Vec<Problem>> {
    let (state, expires) = crate::away::standing(app, c)?;
    let problem = |kind, wait, title, text| Problem {
        kind,
        about: String::new(),
        serious: false,
        wait,
        title,
        text,
        detail: None,
    };
    if state == "sign_in" {
        // Somebody who has just turned it on is about to do it.
        let text = "Computers cannot reach this server away from home until it is signed in to Tailscale. Do it in Trove's settings.";
        return Ok(vec![problem("away_sign_in", 60, "Sign in to Tailscale", text.into())]);
    }
    let days = expires.map_or(i64::MAX, |t| (t - now) / DAY);
    let text = format!(
        "Access away from home ends in {days} day{}, when the server's sign-in to Tailscale runs out. Renew it in Trove's settings.",
        if days == 1 { "" } else { "s" }
    );
    Ok(if days < 14 {
        vec![problem("away_ends", 0, "Access away from home ends soon", text)]
    } else {
        vec![]
    })
}

fn lost_alerts(app: &App, _: &Connection, _: i64) -> Result<Vec<Problem>> {
    Ok(app
        .alerts
        .failures()
        .into_iter()
        .map(|(way, why)| Problem {
            kind: crate::alerts::LOST,
            about: way.clone(),
            serious: false,
            wait: 0,
            title: "Alerts do not arrive",
            text: format!("Alerts by {way} do not arrive. Check them in Trove's settings."),
            detail: Some(why),
        })
        .collect())
}
