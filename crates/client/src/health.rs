//! How it goes, in one answer for the icon, the window and the notifications (docs/client.md §6).
//!
//! It says what is going on in plain words. If something is wrong it says what, and which buttons settle
//! it. Everything here is worked out from what the engine knows, so it can be tested without a window.

use crate::{
    folder::{Pair, Question, View},
    transfer::SERVER_FULL,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use trove_core::name;
use trove_engine::Issue;

const MINUTE: i64 = 60_000;
/// A connection that is gone for a moment is nothing to worry anybody with.
const PATIENCE: i64 = 20_000;
/// A file that is in use is no problem before then.
const IN_USE: i64 = 10 * MINUTE;
const FROM_HERE: &str = "Set up access from here";
/// Single files that are shown, before the rest is only counted.
const MOST: usize = 50;

/// What the engine knows.
pub struct Facts<'a> {
    pub now: i64,
    pub server: Option<Server<'a>>,
    pub paused: bool,
    pub paused_until: Option<i64>,
    pub online: bool,
    /// Why there is no connection, as a code and in words.
    pub problem: (&'a str, &'a str),
    /// Whether this computer is on any network. Only asked for without a connection.
    pub network: bool,
    pub folders: Vec<Folder<'a>>,
    pub ignored: &'a BTreeSet<String>,
    pub away: Away,
    /// Bytes per second.
    pub speed: u64,
    /// When a file last arrived or left, in ms.
    pub moved_at: i64,
}
pub struct Server<'a> {
    pub name: &'a str,
    pub address: &'a str,
    /// Whether it is known by its own key, so that it can be found again at another address.
    pub pinned: bool,
}
/// The way to the server from other networks (docs/away.md).
#[derive(Clone, Copy, Default)]
pub struct Away {
    /// The server has one, and this computer could use it.
    pub there: bool,
    pub on: bool,
    /// Somebody has to sign in to Tailscale.
    pub sign_in: bool,
    /// When that will be so, in ms since 1970, or 0.
    pub expires: i64,
    /// The server is being reached that way right now.
    pub used: bool,
}
pub struct Folder<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub path: String,
    /// Whether the disk that it should be on is there.
    pub disk: bool,
    pub view: &'a View,
}

/// Remembers since when something is so.
#[derive(Default)]
pub struct Since(HashMap<String, (i64, bool)>);

impl Since {
    fn age(&mut self, what: &str, now: i64) -> i64 {
        let e = self.0.entry(what.into()).or_insert((now, true));
        e.1 = true;
        now - e.0
    }
    /// Forgets what was not asked about since the last time.
    fn sweep(&mut self) {
        self.0.retain(|_, e| std::mem::take(&mut e.1));
    }
}

/// The name under which a file's problem is ignored.
pub fn ignored(folder: &str, i: &Issue) -> String {
    format!("{folder}|{}|{}", i.issue, i.path)
}

/// One thing that needs the user.
#[derive(Clone, Debug, Default)]
struct Problem {
    /// The same for as long as it is the same problem.
    id: String,
    title: String,
    text: String,
    paths: Vec<String>,
    count: usize,
    /// For a conflict, the two versions.
    versions: Vec<Value>,
    /// The first one is what most people want.
    actions: Vec<Value>,
    /// Whether it is worth a notification.
    alert: bool,
}

impl Problem {
    fn json(&self) -> Value {
        json!({
            "id": self.id, "title": self.title, "text": self.text, "paths": self.paths, "count": self.count,
            "versions": self.versions, "actions": self.actions, "alert": self.alert,
        })
    }
}

/// A button that has the engine do something.
fn ask(label: &str, ask: Value) -> Value {
    json!({"label": label, "ask": ask})
}
/// A button that leads to a page of the window, or to a question that it asks first.
fn view(label: &str, view: &str) -> Value {
    json!({"label": label, "view": view})
}
fn again() -> Value {
    ask("Try again", json!({"do": "sync"}))
}

pub fn count(n: usize, one: &str) -> String {
    let digits = n.to_string();
    let mut s = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            s.push(',');
        }
        s.push(c);
    }
    format!("{s} {one}{}", if n == 1 { "" } else { "s" })
}
fn size(n: u64) -> String {
    let (mut v, mut i) = (n as f64, 0);
    while v >= 999.5 && i < 5 {
        (v, i) = (v / 1000.0, i + 1);
    }
    let unit = ["bytes", "KB", "MB", "GB", "TB", "PB"][i];
    if i > 0 && v < 9.95 { format!("{v:.1} {unit}") } else { format!("{v:.0} {unit}") }
}
fn time_left(bytes: u64, speed: u64) -> Option<String> {
    // Without a steady speed any number would be made up.
    let s = bytes.checked_div(speed).filter(|_| speed > 1000)?;
    Some(match s {
        0..15 => "a few seconds left".into(),
        15..90 => "about a minute left".into(),
        90..5400 => format!("about {} minutes left", (s + 30) / 60),
        5400..172_800 => format!("about {} hours left", (s + 1800) / 3600),
        _ => format!("about {} days left", (s + 43_200) / 86_400),
    })
}

pub fn look(f: &Facts, since: &mut Since) -> Value {
    let mut v = work_out(f, since);
    v["away"] = f.away.used.into();
    since.sweep();
    v
}

/// The same on a computer that IT looks after. Only buttons that work there stay, and nothing disturbs the
/// people at it that they cannot settle.
pub fn locked(mut v: Value) -> Value {
    v["managed"] = true.into();
    for p in v["problems"].as_array_mut().into_iter().flatten() {
        // Nobody there has a key.
        if p["id"] == "chip_wrong" {
            p["title"] = "The security chip of this computer is another one".into();
            p["text"] = "So your server does not accept this computer. That happens after a repair, or when the disk moved to another computer. The files are still here.".into();
        }
        let mut theirs = !p["versions"].as_array().is_none_or(Vec::is_empty);
        let all = p["actions"].as_array().cloned().unwrap_or_default();
        let kept: Vec<Value> = all
            .iter()
            .filter(|a| {
                let settles = matches!(a["view"].as_str(), Some("rename" | "space"))
                    || matches!(a["ask"]["do"].as_str(), Some("rename" | "settle" | "mend"));
                theirs |= settles;
                settles || matches!(a["ask"]["do"].as_str(), Some("sync" | "reveal" | "settings"))
            })
            .cloned()
            .collect();
        p["actions"] = kept.into();
        if !theirs {
            p["alert"] = false.into();
            p["text"] = format!("{} Your IT team can settle this.", p["text"].as_str().unwrap_or("")).into();
        }
    }
    v
}

/// Joins how it goes for the user with how it goes for everybody on the computer. What a button asks of the
/// other engine is marked with `everyone`.
pub fn combine(mine: Value, theirs: &Value) -> Value {
    let rank = |v: &Value| match v["state"].as_str().unwrap_or("") {
        "attention" => 5,
        "connecting" => 4,
        "syncing" => 3,
        "ok" => 2,
        "empty" => 1,
        _ => 0,
    };
    let list = |v: &Value| v["problems"].as_array().cloned().unwrap_or_default();
    // Whoever pauses wants to hear nothing.
    if mine["state"] == "paused" || rank(theirs) == 0 {
        return mine;
    }
    // The service for everyone has no way through Tailscale, so for it the server is gone when away from home.
    let left = mine["away"] == true && list(theirs).iter().any(|p| p["id"] == "offline");
    let mut problems = list(&mine);
    let known: Vec<Value> = problems.iter().map(|p| p["id"].clone()).collect();
    // A server that is gone is gone for both.
    problems.extend(list(theirs).into_iter().filter(|p| !known.contains(&p["id"])).map(|p| {
        if left && p["id"] == "offline" {
            at_home_only(p)
        } else {
            for_everyone(p, theirs["managed"] == true)
        }
    }));
    let more = [&mine, theirs].iter().filter_map(|v| v["more"].as_u64()).sum::<u64>() as usize;
    let ignored = [&mine, theirs].iter().filter_map(|v| v["ignored"].as_u64()).sum::<u64>();
    let mut v = if rank(theirs) > rank(&mine) { theirs.clone() } else { mine.clone() };
    v["notify"] = mine["notify"].clone();
    v["away"] = mine["away"].clone();
    if left && rank(theirs) > rank(&mine) {
        v["line"] = AT_HOME_ONLY.into();
        v["detail"] = "Your own folders go on syncing.".into();
    }
    let n = problems.len() + more;
    if n > 1 {
        v["title"] = format!("{} need your attention", count(n, "thing")).into();
        v["line"] = v["title"].clone();
    }
    v["problem_count"] = json!(n);
    v["more"] = json!(more);
    v["ignored"] = json!(ignored);
    v["problems"] = problems.into();
    v
}

const AT_HOME_ONLY: &str = "Folders for everyone wait until you are home";

fn at_home_only(mut p: Value) -> Value {
    p["title"] = AT_HOME_ONLY.into();
    p["text"] = "The folders for everyone on this computer sync only on the server's own network. You can go on working in them, but files that are online only cannot be opened until then. Syncing goes on by itself once this computer is back.".into();
    p["actions"] = json!([]);
    p
}

fn for_everyone(mut p: Value, managed: bool) -> Value {
    let mark = |v: &mut Value| {
        if v.is_object() {
            v["everyone"] = true.into();
        }
    };
    if !managed && matches!(p["id"].as_str(), Some("unauthorized" | "chip_wrong" | "stranger")) {
        // The user's own connection can bring the shared one back.
        p["actions"] = json!([ask("Connect again", json!({"do": "pair"}))]);
        p["title"] = "The folders for everyone have to be connected again".into();
    }
    for a in p["actions"].as_array_mut().into_iter().flatten() {
        mark(&mut a["ask"]);
        mark(a);
    }
    for v in p["versions"].as_array_mut().into_iter().flatten() {
        mark(&mut v["keep"]);
        mark(&mut v["show"]);
    }
    p
}

fn work_out(f: &Facts, since: &mut Since) -> Value {
    let answer = |state: &str, title: &str, detail: &str, line: &str| json!({"state": state, "title": title, "detail": detail, "line": line, "problems": [], "problem_count": 0, "ignored": 0});
    let Some(server) = &f.server else {
        return answer(
            "setup",
            "Not connected yet",
            "Connect Trove to your server to begin.",
            "not connected yet",
        );
    };
    if f.paused {
        // The window knows how to write the time in the user's way.
        let mut v = answer("paused", "Paused", "Nothing is synced until you resume.", "paused");
        v["until"] = json!(f.paused_until);
        return v;
    }

    let mut problems: Vec<Problem> = Vec::new();
    // Problems beyond those that are shown one by one.
    let mut more = 0;
    let mut settled = 0;
    let mut waiting: Vec<String> = Vec::new();
    let mut connecting = false;
    problems.extend(away(f, since));
    if !f.online {
        let gone = since.age("offline", f.now);
        match connection(f, server, gone) {
            Some(p) => problems.push(p),
            None => connecting = true,
        }
    }
    for d in &f.folders {
        problems.extend(stopped(d));
        problems.extend(d.view.questions.iter().map(|q| question(d, q)));
        let (few, rest) = conflicts(d);
        problems.extend(few);
        more += rest;
        let live = d.view.issues.iter().filter(|i| {
            let out = f.ignored.contains(&ignored(d.id, i));
            settled += usize::from(out);
            !out
        });
        let mut busy = Vec::new();
        let mut rest = Vec::new();
        for i in live {
            if i.issue == "file_busy" {
                if since.age(&ignored(d.id, i), f.now) < IN_USE {
                    waiting.push(i.path.clone());
                } else {
                    busy.push(i);
                }
            } else {
                rest.push(i);
            }
        }
        rest.extend(busy);
        let (few, rest) = files(d, &rest);
        problems.extend(few);
        more += rest;
    }

    let moving: usize = f.folders.iter().map(|d| (d.view.progress.up + d.view.progress.down) as usize).sum();
    let bytes: u64 = f.folders.iter().map(|d| d.view.progress.up_bytes + d.view.progress.down_bytes).sum();
    let reading: usize = f.folders.iter().map(|d| d.view.reading as usize).sum();
    let mut comparing = false;
    for d in f.folders.iter().filter(|d| matches!(d.view.state, "syncing" | "starting")) {
        // Every few minutes there is a quick look for news, which is not worth showing.
        comparing |= since.age(&format!("syncing {}", d.id), f.now) >= 3000;
    }
    let just_now = f.now - f.moved_at < 2500;

    let mut v = if !problems.is_empty() || more > 0 {
        let n = problems.len() + more;
        let title = if n == 1 {
            "Something needs your attention".into()
        } else {
            format!("{} need your attention", count(n, "thing"))
        };
        let detail = if !f.online {
            "Your files are safe. Syncing goes on when the server answers."
        } else if moving > 0 {
            "Everything else goes on syncing."
        } else {
            "Everything else is up to date."
        };
        let line = if n == 1 { problems[0].title.clone() } else { title.clone() };
        answer("attention", &title, detail, &line)
    } else if connecting {
        answer("connecting", "Connecting…", server.name, "connecting")
    } else if f.folders.is_empty() {
        answer("empty", "Connected", "No folder is synced yet. Add one to begin.", "no folder is synced yet")
    } else if moving > 0 {
        let mut detail = format!("{} left", count(moving, "file"));
        if bytes > 0 {
            detail += &format!(", {}", size(bytes));
        }
        let line = format!("syncing, {detail}");
        if let Some(t) = time_left(bytes, f.speed) {
            detail += &format!(" · {}/s · {t}", size(f.speed));
        }
        answer("syncing", "Syncing", &detail, &line)
    } else if reading > 0 {
        let detail = format!("Reading {}", count(reading, "large file"));
        answer("syncing", "Syncing", &detail, "syncing")
    } else if comparing || just_now {
        answer("syncing", "Syncing", "Checking for changes", "syncing")
    } else if let Some(first) = waiting.first() {
        let (title, detail) = if waiting.len() == 1 {
            let n = last(first);
            (
                "Waiting for a file".into(),
                format!("{n} is in use. It syncs as soon as the program using it is done."),
            )
        } else {
            let n = count(waiting.len(), "file");
            (
                format!("Waiting for {n}"),
                "They are in use. They sync as soon as the programs using them are done.".into(),
            )
        };
        let line = format!("waiting for {} in use", count(waiting.len(), "file"));
        answer("syncing", &title, &detail, &line)
    } else {
        let detail = format!("Connected to {}", server.name);
        answer("ok", "Everything is up to date", &detail, "everything is up to date")
    };
    v["problem_count"] = json!(problems.len() + more);
    v["more"] = json!(more);
    v["problems"] = problems.iter().map(Problem::json).collect();
    v["ignored"] = json!(settled);
    v
}

fn away(f: &Facts, since: &mut Since) -> Option<Problem> {
    let a = f.away;
    let actions = |label| {
        vec![
            ask(label, json!({"do": "away_sign_in"})),
            ask("Turn it off here", json!({"do": "away", "on": false})),
        ]
    };
    // Right after turning it on, somebody is about to sign in.
    if a.on && a.sign_in && since.age("away", f.now) >= if f.online { IN_USE } else { 3 * PATIENCE } {
        return Some(Problem {
            id: "away".into(),
            title: "Sign in to Tailscale".into(),
            text: "This computer reaches your server from other networks through Tailscale, which wants you to sign in. Until then, it syncs only where your server is.".into(),
            actions: actions("Sign in"),
            alert: true,
            ..Problem::default()
        });
    }
    let left = a.expires - f.now;
    (a.on && a.expires > 0 && left < 7 * 24 * 60 * MINUTE).then(|| Problem {
        id: "away_ends".into(),
        title: "Tailscale wants you to sign in again soon".into(),
        text: "The sign-in with which this computer reaches your server from other networks runs out within a week. Renew it now, and nothing is interrupted.".into(),
        actions: actions("Renew it"),
        alert: true,
        ..Problem::default()
    })
}

fn connection(f: &Facts, server: &Server, gone: i64) -> Option<Problem> {
    let p = |id: &str, title: &str, text: String, actions: Vec<Value>, alert: bool| {
        Some(Problem { id: id.into(), title: title.into(), text, actions, alert, ..Problem::default() })
    };
    let (code, words) = f.problem;
    // It can be joined from here too, not only at home.
    let join = f.away.there && !f.away.on;
    match code {
        // Another network can have something else at the same address. The other way takes a moment.
        "stranger" if f.away.on && gone < PATIENCE => None,
        "connecting" if gone < PATIENCE => None,
        "unauthorized" => p(
            "unauthorized",
            "This computer has to be connected again",
            "Your server does not accept it any more. That happens when it was cut off there, or when the server was set up anew. Your files are still here.".into(),
            vec![view("Connect again", "connect")],
            true,
        ),
        // The chip may need a moment after the computer was switched on.
        "chip_wrong" if gone < PATIENCE => None,
        "chip_wrong" => p(
            "chip_wrong",
            "Trove needs your key again",
            "The security chip in this computer is not the one it was connected with. That happens after a repair, or when the disk moved to another computer. Connect again with your key. Or ask whoever runs your server to reset the chip there, and Trove goes on by itself. Your files are still here.".into(),
            vec![view("Connect again", "connect"), again()],
            true,
        ),
        "stranger" => p(
            "stranger",
            "A different server answers",
            format!("What answers at {} is not the server that this computer was connected to, so Trove sent it nothing. If you set your server up again, connect again. If not, check that you are on your own network.", server.address),
            if join { vec![view(FROM_HERE, "away"), again(), view("Connect again", "connect")] } else { vec![again(), view("Connect again", "connect")] },
            true,
        ),
        "unsupported_version" => p(
            "unsupported_version",
            "Trove on this computer needs an update",
            "Your server runs a newer Trove that no longer understands this one. Your files are safe. Update Trove here, and syncing goes on.".into(),
            vec![ask("Update Trove", json!({"do": "update"})), again()],
            true,
        ),
        "offline" | "connecting" if gone < PATIENCE => None,
        "offline" | "connecting" if !f.network => p(
            "no_network",
            "This computer is offline",
            "You can go on working. Trove catches up by itself as soon as there is a network.".into(),
            vec![ask("Open network settings", json!({"do": "settings", "page": "network"})), again()],
            false,
        ),
        "offline" | "connecting" => {
            let moved = if server.pinned { "address" } else { "connect" };
            let (hint, mut actions) = if join {
                (" If you are away from home, Trove can reach it through Tailscale.", vec![view(FROM_HERE, "away")])
            } else {
                ("", vec![])
            };
            actions.extend([again(), view("Its address has changed", moved)]);
            p(
                "offline",
                "Your server cannot be reached",
                format!("{} does not answer at {}. Check that it is switched on, and that this computer is on the right network. You can go on working, and Trove catches up by itself.{hint}", server.name, server.address),
                actions,
                gone >= IN_USE,
            )
        }
        _ if gone < PATIENCE => None,
        _ => p(
            "server",
            "Your server reports a problem",
            format!("{}. Trove goes on trying by itself.", words.trim_end_matches('.')),
            vec![again(), ask("Open the server", json!({"do": "open_web"}))],
            gone >= IN_USE,
        ),
    }
}

fn stopped(d: &Folder) -> Option<Problem> {
    let v = d.view;
    if v.state != "stopped" {
        return None;
    }
    let stop = json!({"label": "Stop syncing it", "view": "stop", "folder_id": d.id, "name": d.name});
    let (title, text, actions) = match v.cause {
        "missing" if !d.disk => (
            format!("The disk of {} is not connected", d.name),
            format!("The folder is at {}. Connect that disk, and Trove goes on. Nothing is deleted meanwhile.", d.path),
            vec![again(), stop],
        ),
        "missing" => (
            format!("The folder {} is not where it was", d.name),
            format!("Trove looks for it at {}. If you moved or renamed it, show Trove where it is now. If it is gone, Trove can download it again. Nothing was deleted from the server.", d.path),
            vec![
                json!({"label": "Find it…", "view": "locate", "folder_id": d.id, "name": d.name}),
                ask("Download it again", json!({"do": "download_again", "folder_id": d.id})),
                stop,
            ],
        ),
        "gone" => (
            format!("{} was deleted on the server", d.name),
            format!("It may have been deleted on another computer or in the browser. The files in {} stay as they are, and nothing there is synced until this is settled.", d.path),
            vec![ask("Put it back", json!({"do": "put_back", "folder_id": d.id})), stop],
        ),
        "no_access" => (
            format!("You no longer have access to {}", d.name),
            "The person who runs the server took it away, or removed the folder there. The files on this computer stay. If access comes back, Trove goes on by itself.".into(),
            vec![json!({"label": "Stop syncing it", "view": "stop", "folder_id": d.id, "name": d.name}), again()],
        ),
        _ => (
            format!("{} had a problem and starts over", d.name),
            format!("Trove tries again by itself every 30 seconds. What went wrong: {}", v.reason),
            vec![again()],
        ),
    };
    let id = format!("stopped|{}|{}", d.id, v.cause);
    // The last kind usually passes by itself.
    Some(Problem { id, title, text, actions, alert: !matches!(v.cause, "error" | ""), ..Problem::default() })
}

/// Changes that the server holds back until the user says whether they are meant.
fn question(d: &Folder, q: &Question) -> Problem {
    let n = count(q.files, "file");
    let (title, text, no, yes) = match q.kind.as_str() {
        "damaged" => (
            format!("{n} in {} became unreadable at once", d.name),
            "That is what ransomware does to files. Trove stopped passing it on, so the good files are still on your server and your other computers. If you did not do this yourself, switch this computer off and have it checked before you put the files back. If you did, for example by encrypting them, keep the changes.",
            "Put the files back",
            "Keep the changes",
        ),
        "deleted" => (
            format!("Did you mean to delete {n} from {}?", d.name),
            "They were deleted on this computer all at once. Your server and your other computers still have them.",
            "Put them back",
            "Delete them everywhere",
        ),
        _ => (
            format!("Did you mean to change {n} in {}?", d.name),
            "They were changed on this computer all at once. Your server and your other computers still have them as they were.",
            "Put the files back",
            "Keep the changes",
        ),
    };
    let answer =
        |allow: bool| json!({"do": "answer", "folder_id": d.id, "hold_id": q.hold_id, "allow": allow});
    Problem {
        id: format!("held|{}", q.hold_id),
        title,
        text: text.into(),
        paths: q.paths.clone(),
        count: q.files,
        actions: vec![ask(no, answer(false)), ask(yes, answer(true))],
        alert: true,
        ..Problem::default()
    }
}

fn last(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}
fn reveal(d: &Folder, path: &str) -> Value {
    ask("Show in folder", json!({"do": "reveal", "folder_id": d.id, "path": path}))
}

/// Gives the conflicts to show one by one, and how many more there are.
fn conflicts(d: &Folder) -> (Vec<Problem>, usize) {
    let all = &d.view.conflicts;
    let settle = |c: Option<&Pair>, keep: &str| json!({"do": "settle", "folder_id": d.id, "copy": c.map(|c| &c.copy_id), "keep": keep});
    if all.len() > 5 {
        let p = Problem {
            id: format!("conflicts|{}", d.id),
            title: format!("{} in {} have two versions", count(all.len(), "file"), d.name),
            text: "They were changed in two places before Trove could sync them, so it kept both versions of each. The second one has “conflict copy” in its name. Keep everything, or look at them in the folder and delete what you do not need.".into(),
            paths: all.iter().take(20).map(|c| c.path.clone()).collect(),
            count: all.len(),
            actions: vec![ask("Keep all of them", settle(None, "both")), reveal(d, &all[0].copy_path)],
            alert: true,
            ..Problem::default()
        };
        return (vec![p], 0);
    }
    let one = |c: &Pair| {
        let id = format!("conflict|{}|{}", d.id, c.copy_id);
        let n = last(&c.path);
        if !c.files {
            return Problem {
                id,
                title: format!("Two things are called {n}"),
                text:
                    "One of them is a folder. Trove kept both, and can give the second one a name of its own."
                        .into(),
                paths: vec![c.path.clone(), c.copy_path.clone()],
                count: 1,
                actions: vec![ask("Keep both", settle(Some(c), "both")), reveal(d, &c.copy_path)],
                alert: true,
                ..Problem::default()
            };
        }
        let version = |(at, size): (i64, u64), path: &str, keep: &str| {
            json!({"at": at, "size": size, "path": path, "newer": at == c.current.0.max(c.copy.0) && c.current.0 != c.copy.0,
                "keep": settle(Some(c), keep), "show": {"do": "reveal", "folder_id": d.id, "path": path}})
        };
        Problem {
            id,
            title: format!("There are two versions of {n}"),
            text: "It was changed in two places before Trove could sync it, so both were kept. Which one do you want? The other goes to Deleted files on the server, where you can get it back.".into(),
            paths: vec![c.path.clone()],
            count: 1,
            versions: vec![version(c.current, &c.path, "current"), version(c.copy, &c.copy_path, "copy")],
            actions: vec![ask("Keep both", settle(Some(c), "both"))],
            alert: true,
        }
    };
    (all.iter().map(one).collect(), 0)
}

/// Gives the problems with files, and how many more there are.
fn files(d: &Folder, issues: &[&Issue]) -> (Vec<Problem>, usize) {
    let mut out = Vec::new();
    // What has the same cause and the same way out is one problem, however many files it has.
    let mut groups: BTreeMap<(&str, &str), Vec<&Issue>> = BTreeMap::new();
    let mut more = 0;
    for &i in issues {
        if matches!(i.issue, "name_invalid" | "name_unsupported" | "name_clash" | "name_skipped") {
            if out.len() < MOST {
                out.push(bad_name(d, i));
            } else {
                more += 1;
            }
        } else {
            // The words of the system say little, and may differ from file to file.
            let detail =
                if i.issue == "no_permission" || i.issue == "file_busy" { "" } else { i.detail.as_str() };
            groups.entry((i.issue, detail)).or_default().push(i);
        }
    }
    out.extend(groups.into_iter().map(|((issue, detail), all)| group(d, issue, detail, &all)));
    (out, more)
}

fn ignore(d: &Folder, all: &[&Issue]) -> Value {
    // One file by its name. Several are found again by what they have in common.
    let path = if let [one] = all { Some(&one.path) } else { None };
    let detail =
        if matches!(all[0].issue, "no_permission" | "file_busy") { None } else { Some(&all[0].detail) };
    ask(
        "Ignore",
        json!({"do": "ignore", "folder_id": d.id, "issue": all[0].issue, "path": path, "detail": detail}),
    )
}

fn bad_name(d: &Folder, i: &Issue) -> Problem {
    let old = last(&i.path);
    let new = match i.issue {
        "name_clash" => name::numbered(old, 2, false),
        "name_skipped" => name::numbered(old, 2, true),
        _ => name::tidy(old),
    };
    let (title, text) = match i.issue {
        "name_unsupported" => (
            format!("This computer cannot store a file called {old}"),
            "It is on the server, but not on this computer. With another name it can be on both.".to_string(),
        ),
        "name_skipped" => (
            format!("The folder {old} stays on this computer only"),
            format!(
                "You chose not to sync {old} from the server here, but there is a folder of that name on this computer. To sync what is in it, give it another name, or sync {old} here again. If you do not need it, delete it."
            ),
        ),
        "name_clash" => {
            (format!("{old} is there twice"), format!("{}. Give it another name, and both sync.", i.detail))
        }
        _ => {
            (format!("{old} cannot sync with this name"), format!("{}. With another name it can.", i.detail))
        }
    };
    let rename = json!({"do": "rename", "folder_id": d.id, "path": i.path, "name": new});
    let mut actions = Vec::new();
    if new != old {
        actions.push(ask(&format!("Rename to {new}"), rename.clone()));
        actions.push(json!({"label": "Other name…", "view": "rename", "ask": rename}));
    }
    if i.issue == "name_skipped" {
        actions.push(
            json!({"label": "Choose subfolders…", "view": "subfolders", "folder_id": d.id, "name": d.name}),
        );
    }
    if i.issue != "name_unsupported" {
        actions.push(reveal(d, &i.path));
    }
    actions.push(ignore(d, &[i]));
    let id = ignored(d.id, i);
    Problem {
        id,
        title,
        text,
        paths: vec![i.path.clone()],
        count: 1,
        actions,
        alert: true,
        ..Problem::default()
    }
}

fn group(d: &Folder, issue: &str, detail: &str, all: &[&Issue]) -> Problem {
    let n = all.len();
    // "plan.txt" or "12 files", for the start of a sentence.
    let who = if n == 1 { last(&all[0].path).to_string() } else { count(n, "file") };
    let is = |one: &'static str, many: &'static str| if n == 1 { one } else { many };
    let show = reveal(d, &all[0].path);
    let ignore = ignore(d, all);
    let ending =
        |s: &str| if s.is_empty() || s.ends_with(['.', '!']) { s.to_string() } else { format!("{s}.") };
    let (title, text, actions, alert) = match issue {
        "disk_full" if detail == SERVER_FULL => (
            "Your server’s disk is full".to_string(),
            format!(
                "{who} {} to wait. Delete something on the server or give it a larger disk, and Trove goes on by itself.",
                is("has", "have")
            ),
            vec![ask("Open the server", json!({"do": "open_web"})), again()],
            true,
        ),
        "disk_full" => (
            "This computer’s disk is nearly full".to_string(),
            format!("There is no room for {who}. Free some space, and Trove goes on by itself."),
            vec![view("Free up space…", "space"), again()],
            true,
        ),
        "file_busy" => (
            format!("{who} {} still in use", is("is", "are")),
            format!(
                "Another program has kept {} open or changing for more than 10 minutes. Close it there, and Trove syncs {} by itself.",
                is("it", "them"),
                is("it", "them")
            ),
            vec![again(), show, ignore],
            false,
        ),
        "no_permission" => (
            format!("Trove may not open {who}"),
            format!(
                "This computer does not let your account read or change {}. That is often a file of another user or of a program. ({})",
                is("it", "them"),
                all[0].detail
            ),
            vec![again(), show, ignore],
            true,
        ),
        "read_only" => (
            format!("{who} {} only on this computer", is("is", "are")),
            format!(
                "You may look at {}, but not change it, so nothing you add there is sent. Move {} to a folder of your own to sync {}.",
                d.name,
                is("it", "them"),
                is("it", "them")
            ),
            vec![show, ignore],
            true,
        ),
        "cloud_only" => (
            format!("{who} {} not really on this computer", is("is", "are")),
            format!(
                "Another cloud service keeps {} online. Make {} available offline there, and Trove syncs {}.",
                is("it", "them"),
                is("it", "them"),
                is("it", "them")
            ),
            vec![again(), show, ignore],
            true,
        ),
        "link_skipped" => (
            format!("{who} {}", is("is a link, which does not sync", "are links, which do not sync")),
            "A link only points to something elsewhere, so there is nothing in it to send.".to_string(),
            vec![ignore, show],
            false,
        ),
        "damaged" => {
            let mend = |label, theirs: bool| {
                let path = if n == 1 { Some(&all[0].path) } else { None };
                ask(label, json!({"do": "mend", "folder_id": d.id, "path": path, "theirs": theirs}))
            };
            (
                format!("{who} may be damaged on this computer"),
                format!(
                    "What is in {} changed although no program saved {}, which happens when a disk begins to fail. Your server has {} as {} should be. If a program of yours changes files without a trace, as some encrypted containers do, keep what is here.",
                    is("it", "them"),
                    is("it", "them"),
                    is("it", "them"),
                    is("it", "they")
                ),
                vec![mend("Get it from the server", true), mend("Keep what is here", false), show],
                true,
            )
        }
        "too_large" => {
            (format!("{who} {} too large to sync", is("is", "are")), ending(detail), vec![ignore, show], true)
        }
        _ => (
            format!("{who} cannot sync at the moment"),
            format!("{} Trove tries again by itself from time to time.", ending(detail)).trim().to_string(),
            vec![again(), show, ignore],
            false,
        ),
    };
    let id = if n == 1 { ignored(d.id, all[0]) } else { format!("{}|{issue}|{detail}", d.id) };
    let paths = all.iter().take(20).map(|i| i.path.clone()).collect();
    Problem { id, title, text, paths, count: n, actions, alert, ..Problem::default() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transfer::Progress;
    use std::sync::Arc;

    fn facts<'a>(now: i64, view: &'a View, ignored: &'a BTreeSet<String>) -> Facts<'a> {
        let folder = Folder { id: "f", name: "Files", path: "C:\\Files".into(), disk: true, view };
        Facts {
            now,
            server: Some(Server { name: "Home", address: "nas:8443", pinned: true }),
            paused: false,
            paused_until: None,
            online: true,
            problem: ("", ""),
            network: true,
            folders: vec![folder],
            ignored,
            away: Away::default(),
            speed: 0,
            moved_at: -60_000,
        }
    }
    fn file(issue: &'static str, path: &str, detail: &str) -> Issue {
        Issue::new(issue, path, detail)
    }

    #[test]
    fn quiet_busy_and_paused() {
        let (none, mut since) = (BTreeSet::new(), Since::default());
        let mut v = View { state: "ok", ..View::default() };
        assert_eq!(look(&facts(10_000, &v, &none), &mut since)["state"], "ok");
        // A file that came and went between two looks is still seen.
        let just = Facts { moved_at: 9_000, ..facts(10_000, &v, &none) };
        assert_eq!(look(&just, &mut since)["state"], "syncing");
        // The regular look for news does not make the icon flicker.
        v.state = "syncing";
        assert_eq!(look(&facts(20_000, &v, &none), &mut since)["state"], "ok");
        assert_eq!(look(&facts(24_000, &v, &none), &mut since)["state"], "syncing");
        v.progress = Progress { down: 1200, down_bytes: 3_400_000_000, ..Progress::default() };
        let h = look(&Facts { speed: 20_000_000, ..facts(25_000, &v, &none) }, &mut since);
        assert_eq!(h["detail"], "1,200 files left, 3.4 GB · 20 MB/s · about 3 minutes left");
        assert_eq!(h["line"], "syncing, 1,200 files left, 3.4 GB");
        let h = look(&Facts { paused: true, paused_until: Some(5), ..facts(1, &v, &none) }, &mut since);
        assert_eq!((&h["state"], &h["until"]), (&json!("paused"), &json!(5)));
        let h = look(&Facts { server: None, ..facts(1, &v, &none) }, &mut since);
        assert_eq!(h["state"], "setup");
    }

    #[test]
    fn mine_and_everyones() {
        let state = |s: &str, problems: Value| json!({"state": s, "title": s, "line": s, "problems": problems, "problem_count": 1, "more": 0, "ignored": 1, "notify": false});
        let p = |id: &str| json!({"id": id, "title": id, "actions": [{"label": "x", "ask": {"do": "sync"}}], "versions": [{"keep": {"do": "settle"}}]});
        let none = || json!([]);
        assert_eq!(combine(state("ok", none()), &Value::Null), state("ok", none()));
        assert_eq!(combine(state("ok", none()), &state("syncing", none()))["state"], "syncing");
        assert_eq!(combine(state("setup", none()), &state("ok", none()))["state"], "ok");
        assert_eq!(combine(state("paused", none()), &state("attention", json!([p("a")])))["state"], "paused");
        let v = combine(state("ok", none()), &state("attention", json!([p("a")])));
        assert_eq!(
            (&v["state"], &v["title"], &v["ignored"]),
            (&json!("attention"), &json!("attention"), &json!(2))
        );
        assert_eq!(v["problems"][0]["actions"][0]["ask"], json!({"do": "sync", "everyone": true}));
        assert_eq!(v["problems"][0]["versions"][0]["keep"]["everyone"], true);
        // The server is gone for both, and that is one problem.
        let both = combine(
            state("attention", json!([p("offline")])),
            &state("attention", json!([p("offline"), p("b")])),
        );
        assert_eq!(
            (both["problems"].as_array().unwrap().len(), &both["title"]),
            (2, &json!("2 things need your attention"))
        );
        assert!(both["problems"][0]["actions"][0]["ask"]["everyone"].is_null());
        let lost = combine(state("ok", none()), &state("attention", json!([p("unauthorized")])));
        assert_eq!(lost["problems"][0]["actions"][0]["ask"], json!({"do": "pair", "everyone": true}));
        // Not where IT looks after the computer.
        let theirs = locked(state("attention", json!([p("unauthorized"), p("held|1")])));
        let v = combine(state("ok", none()), &theirs);
        assert_eq!(v["problems"][0]["actions"][0]["ask"], json!({"do": "sync", "everyone": true}));
        let theirs = locked(state("attention", json!([p("chip_wrong")])));
        let v = combine(state("ok", none()), &theirs);
        assert!(!v["problems"].to_string().contains("\"pair\""), "{v}");
        assert_eq!(v["problems"][0]["title"], "The security chip of this computer is another one");
        // Away from home, only the user's own folders reach the server.
        let mut mine = state("ok", none());
        mine["away"] = true.into();
        let v = combine(mine, &state("attention", json!([p("offline")])));
        assert_eq!((&v["line"], &v["problems"][0]["title"]), (&json!(AT_HOME_ONLY), &json!(AT_HOME_ONLY)));
        assert_eq!((&v["problems"][0]["actions"], &v["notify"]), (&none(), &json!(false)));
    }

    #[test]
    fn buttons_on_a_managed_computer() {
        let p = |id: &str, a: Value| json!({"id": id, "text": "So it is.", "alert": true, "versions": [], "actions": a});
        let v = locked(json!({"problems": [
            p("held|1", json!([ask("No", json!({"do": "answer"})), again()])),
            p("name", json!([ask("Rename", json!({"do": "rename"})), ask("Ignore", json!({"do": "ignore"}))])),
            p("gone", json!([view("Find it…", "locate"), view("Stop syncing it", "stop"), view("Connect", "connect")])),
        ]}));
        let left = |i: usize| -> Vec<&str> {
            v["problems"][i]["actions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a["label"].as_str().unwrap())
                .collect()
        };
        assert_eq!((left(0), left(1), left(2)), (vec!["Try again"], vec!["Rename"], vec![]));
        let alert = |i: usize| v["problems"][i]["alert"] == true;
        assert_eq!((alert(0), alert(1), alert(2)), (false, true, false));
        assert_eq!(v["problems"][2]["text"], "So it is. Your IT team can settle this.");
    }

    #[test]
    fn away_from_home() {
        let (none, mut since) = (BTreeSet::new(), Since::default());
        let v = View { state: "ok", ..View::default() };
        let at = |now, away| Facts { away, ..facts(now, &v, &none) };
        let ids = |h: &Value| -> Vec<String> {
            h["problems"].as_array().unwrap().iter().map(|p| p["id"].as_str().unwrap().into()).collect()
        };
        // Somebody who has just turned it on gets time to sign in.
        let new = Away { there: true, on: true, sign_in: true, expires: 0, used: false };
        assert!(ids(&look(&at(0, new), &mut since)).is_empty());
        assert_eq!(ids(&look(&at(IN_USE, new), &mut since)), ["away"]);
        let soon = |days: i64| Away { sign_in: false, expires: IN_USE + days * 24 * 60 * MINUTE, ..new };
        assert_eq!(ids(&look(&at(IN_USE, soon(6)), &mut since)), ["away_ends"]);
        assert!(ids(&look(&at(IN_USE, soon(8)), &mut since)).is_empty());
        // The offer to join from where the computer is, first and only if it has not joined.
        let gone = |away, code| {
            let mut since = Since::default();
            let mut look =
                |now| look(&Facts { online: false, problem: (code, ""), ..at(now, away) }, &mut since);
            (look(0), look(30_000)).1["problems"][0]["actions"][0]["label"].clone()
        };
        let there = Away { there: true, ..Away::default() };
        for code in ["offline", "stranger"] {
            assert_eq!(gone(there, code), FROM_HERE);
            assert_eq!(gone(soon(90), code), "Try again");
            assert_eq!(gone(Away::default(), code), "Try again");
        }
        // Something else has the server's address on another network, for the moment it takes to notice.
        let h = |away| {
            look(&Facts { online: false, problem: ("stranger", ""), ..at(0, away) }, &mut Since::default())
        };
        assert!(ids(&h(soon(90))).is_empty());
        assert_eq!(ids(&h(there)), ["stranger"]);
    }

    #[test]
    fn connections() {
        let (none, mut since) = (BTreeSet::new(), Since::default());
        let v = View { state: "offline", ..View::default() };
        let mut at = |now, code, network, pinned| {
            let mut f =
                Facts { online: false, problem: (code, "Error 500"), network, ..facts(now, &v, &none) };
            f.server.as_mut().unwrap().pinned = pinned;
            look(&f, &mut since)
        };
        assert_eq!(at(0, "offline", true, true)["state"], "connecting");
        let h = at(30_000, "offline", true, true);
        assert_eq!((&h["state"], &h["line"]), (&json!("attention"), &json!("Your server cannot be reached")));
        let p = &h["problems"][0];
        assert_eq!((&p["alert"], &p["actions"][1]["view"]), (&json!(false), &json!("address")));
        // Somebody hears about it only when it lasts.
        assert_eq!(at(700_000, "offline", true, true)["problems"][0]["alert"], true);
        assert_eq!(at(700_000, "offline", true, false)["problems"][0]["actions"][1]["view"], "connect");
        assert_eq!(at(700_000, "offline", false, true)["problems"][0]["title"], "This computer is offline");
        assert_eq!(at(700_000, "refused", true, true)["problems"][0]["id"], "server");
        let h = at(0, "unauthorized", true, true);
        assert_eq!(h["problems"][0]["actions"][0]["label"], "Connect again");
        assert_eq!(at(0, "chip_wrong", true, true)["state"], "connecting");
        let h = at(30_000, "chip_wrong", true, true);
        assert_eq!(h["problems"][0]["actions"][0]["view"], "connect");
        let h = at(0, "unsupported_version", true, true);
        assert_eq!(h["problems"][0]["actions"][0]["ask"]["do"], "update");
    }

    #[test]
    fn files_with_problems() {
        let (mut none, mut since) = (BTreeSet::new(), Since::default());
        let mut v =
            View { state: "ok", issues: vec![file("file_busy", "a/x.docx", "locked")], ..View::default() };
        let h = look(&facts(0, &v, &none), &mut since);
        assert_eq!((&h["state"], &h["title"]), (&json!("syncing"), &json!("Waiting for a file")));
        let h = look(&facts(IN_USE, &v, &none), &mut since);
        assert_eq!(h["problems"][0]["title"], "x.docx is still in use");

        v.issues =
            (0..1500).map(|i| file("no_permission", &format!("p{i}"), &format!("os error {i}"))).collect();
        v.issues.push(file("disk_full", "big1", "This computer's disk is nearly full"));
        v.issues.push(file("disk_full", "big2", "This computer's disk is nearly full"));
        v.issues.push(file("disk_full", "up", SERVER_FULL));
        v.issues.push(file(
            "name_unsupported",
            "d/aux.txt",
            "This computer cannot store a file with this name",
        ));
        v.issues.push(file("something_new", "q", "A reason"));
        let h = look(&facts(0, &v, &none), &mut since);
        let titles: Vec<&str> =
            h["problems"].as_array().unwrap().iter().map(|p| p["title"].as_str().unwrap()).collect();
        assert_eq!(
            titles,
            [
                "This computer cannot store a file called aux.txt",
                "Your server’s disk is full",
                "This computer’s disk is nearly full",
                "Trove may not open 1,500 files",
                "q cannot sync at the moment"
            ]
        );
        assert_eq!(h["problems"][0]["actions"][0]["label"], "Rename to aux_.txt");
        for i in &v.issues {
            none.insert(ignored("f", i));
        }
        let h = look(&facts(0, &v, &none), &mut since);
        assert_eq!((&h["state"], &h["ignored"]), (&json!("ok"), &json!(1505)));

        // Every problem has a button, a stable name and no empty words.
        v.issues = [
            "name_invalid",
            "name_clash",
            "name_skipped",
            "link_skipped",
            "cloud_only",
            "server_refused",
            "too_large",
            "read_only",
            "damaged",
        ]
        .map(|i| file(i, "x:y.txt", "Why"))
        .into();
        v.conflicts = Arc::new(
            (0..3)
                .map(|i| Pair {
                    copy_id: format!("c{i}"),
                    path: format!("{i}.txt"),
                    copy_path: format!("{i} (conflict copy).txt"),
                    current: (2, 2),
                    copy: (1, 1),
                    files: i > 0,
                })
                .collect(),
        );
        v.questions = ["damaged", "deleted", "changed"]
            .map(|k| Question { hold_id: k.into(), kind: k.into(), files: 1200, paths: vec![] })
            .into();
        (v.state, v.cause) = ("stopped", "missing");
        let none = BTreeSet::new();
        let h = look(&facts(0, &v, &none), &mut since);
        let all = h["problems"].as_array().unwrap();
        assert_eq!((all.len(), &h["title"]), (16, &json!("16 things need your attention")));
        assert_eq!(all[2]["title"], "Did you mean to delete 1,200 files from Files?");
        let ids: BTreeSet<&str> = all.iter().map(|p| p["id"].as_str().unwrap()).collect();
        assert_eq!(ids.len(), 16);
        for p in all {
            assert!(!p["actions"].as_array().unwrap().is_empty(), "{p:#}");
            assert!(
                p["title"].as_str().unwrap().len() > 5 && !p["text"].as_str().unwrap().is_empty(),
                "{p:#}"
            );
        }
    }
}
