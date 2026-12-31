//! `trove-engine run` is the background program. The other commands talk to the one that is running.
#![cfg_attr(windows, windows_subsystem = "windows")]

use serde_json::{Value, json};
use trove_client::{Result, VERSION, cloud, config, control::Remote, engine::Engine, shared, system};

const HELP: &str = "trove-engine keeps folders of this computer in sync with a Trove server.

  run                        run in the background, which is what the system does at sign-in
  status                     show how it goes, as JSON
  health                     the same in short: what is wrong, and what settles it
  ask JSON                   do what a button of the window does, as `health` describes it
  pair LINK                  connect this computer to a server
  places                     what could be synced, and where
  add FOLDER_ID PATH         sync a folder of the server with a directory here
  create NAME PATH           make a new folder on the server and sync it with a directory here
  remove FOLDER_ID           stop syncing a folder; its files stay
  pause [MINUTES], resume
  sync                       compare everything now, and try again what failed
  check                      the same, and read every file here to see whether it is as on the server
  space                      how much space could be freed, by how many days files were not used
  free DAYS                  make files online only that were not used for so many days
  autostart on|off           start by itself
  disconnect                 forget the server; all files stay, except those that are online only
  everyone status            how it goes with the folders for everybody on this computer
  everyone JSON              change something about them, as an administrator: share, remove_folder,
                             pause, resume, uninstall and what `ask` knows
  detach                     make on-demand folders ordinary ones again, before Trove is uninstalled
  quit";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let home = config::home();
    if a[..] == ["run"] {
        match Engine::start(&home) {
            Ok(Some(e)) => {
                e.wait();
                e.stop();
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!("error: {e}");
                let _ = std::fs::write(home.join("last-error.txt"), e.to_string());
                std::process::exit(1);
            }
        }
        std::process::exit(0);
    }
    match a[..] {
        // These are for Windows and for the window, see `trove_client::shared`.
        ["shared", "service"] => return shared::run_service(),
        ["shared", "for", port, secret] => return shared::serve_request(&format!("{port} {secret}")),
        // What the package for IT runs.
        ["shared", "deploy", link] => {
            system::console();
            if let Err(e) = shared::deploy(link) {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
            return;
        }
        ["shared", "remove"] => {
            let a = shared::act(&json!({"do": "uninstall"}));
            std::process::exit(i32::from(a["error"].is_object()));
        }
        ["shared", "uninstall"] => {
            shared::elevated(&json!({"do": "uninstall"}));
            return;
        }
        _ => {}
    }
    system::console();
    let full = |p: &str| std::path::absolute(p).unwrap_or_else(|_| p.into());
    let for_all = a.first() == Some(&"everyone");
    let ask = match a[..] {
        ["everyone", "status"] => json!({"do": "status"}),
        ["ask" | "everyone", what] => match serde_json::from_str(what) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("error: that is not JSON: {e}");
                std::process::exit(1);
            }
        },
        ["status" | "health" | "resume" | "sync" | "check" | "space" | "disconnect" | "quit" | "places"] => {
            json!({"do": a[0]})
        }
        ["pair", link] => json!({"do": "pair", "link": link}),
        ["add", id, path] => json!({"do": "add_folder", "folder_id": id, "path": full(path)}),
        ["add", id, path, into] => {
            json!({"do": "add_folder", "folder_id": id, "path": full(path), "into": {"path": into}})
        }
        ["create", name, path] => json!({"do": "add_folder", "create": name, "path": full(path)}),
        ["remove", id] => json!({"do": "remove_folder", "folder_id": id}),
        ["free", days] => json!({"do": "free_up", "unused_days": days.parse::<i64>().ok()}),
        ["pause"] => json!({"do": "pause"}),
        ["pause", m] => json!({"do": "pause", "minutes": m.parse::<i64>().unwrap_or(60)}),
        ["autostart", on @ ("on" | "off")] => {
            // Works without an engine, because the installer needs it before the first start.
            if let Err(e) = system::autostart(on == "on") {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
            return;
        }
        ["detach"] => {
            // Works without an engine, because the engine must not be running.
            for f in config::Config::load(&home).unwrap_or_default().folders {
                if let Err(e) = cloud::detach(&f.path, &f.key()) {
                    eprintln!("error: {}: {e}", f.path.display());
                }
            }
            cloud::detach_others(&[]);
            #[cfg(windows)]
            {
                let _ = trove_client::menu::put_back();
                let _ = trove_client::menu::hide();
            }
            return;
        }
        ["--version" | "version"] => return println!("trove-engine {VERSION}"),
        _ => return println!("{HELP}"),
    };
    let answer = || -> Result<Value> {
        if !for_all {
            return Remote::open(&home)?.ask(&ask);
        }
        if a[1] != "status" {
            return Ok(shared::elevated(&ask));
        }
        Remote::open(&shared::dir().ok_or("there is no such thing here")?)?.ask(&ask)
    };
    match answer() {
        Ok(v) if v["error"].is_null() => {
            println!("{}", serde_json::to_string_pretty(&v["ok"]).unwrap_or_default());
        }
        Ok(v) => {
            eprintln!("error: {}", v["error"]["message"].as_str().unwrap_or(""));
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("error: Trove is not running here ({e})");
            std::process::exit(2);
        }
    }
}
