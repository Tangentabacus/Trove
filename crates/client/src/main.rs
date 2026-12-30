//! `trove-engine run` is the background program. The other commands talk to the one that is running.
#![cfg_attr(windows, windows_subsystem = "windows")]

use serde_json::{Value, json};
use trove_client::{Result, VERSION, cloud, config, control::Remote, engine::Engine, system};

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
  sync                       check everything now
  autostart on|off           start by itself
  disconnect                 forget the server; all files stay, except those that are online only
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
    system::console();
    let full = |p: &str| std::path::absolute(p).unwrap_or_else(|_| p.into());
    let ask = match a[..] {
        ["ask", what] => match serde_json::from_str(what) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("error: that is not JSON: {e}");
                std::process::exit(1);
            }
        },
        ["status" | "health" | "resume" | "sync" | "disconnect" | "quit" | "places"] => json!({"do": a[0]}),
        ["pair", link] => json!({"do": "pair", "link": link}),
        ["add", id, path] => json!({"do": "add_folder", "folder_id": id, "path": full(path)}),
        ["create", name, path] => json!({"do": "add_folder", "create": name, "path": full(path)}),
        ["remove", id] => json!({"do": "remove_folder", "folder_id": id}),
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
                if let Err(e) = cloud::detach(&f.path, &f.folder_id) {
                    eprintln!("error: {}: {e}", f.path.display());
                }
            }
            cloud::detach_others(&[]);
            return;
        }
        ["--version" | "version"] => return println!("trove-engine {VERSION}"),
        _ => return println!("{HELP}"),
    };
    let answer = || -> Result<Value> { Remote::open(&home)?.ask(&ask) };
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
