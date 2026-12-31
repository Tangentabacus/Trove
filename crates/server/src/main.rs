use std::{path::PathBuf, process::ExitCode};
use trove_server::{
    backup::read,
    error::{ApiError, Result},
    server::{self, Settings},
};

const HELP: &str = "\
Trove keeps folders of ordinary files in step between computers.

  trove-server                        run the server
  trove-server recover-super-admin    make a new key for the super admin, when the
                                      key or the phone with its codes is lost
  trove-server add-library PATH       allow folders to live in PATH as well
  trove-server restore [--library PATH]...
                                      go back to the last database snapshot
  trove-server read-backup [--from DIR] [--to DIR] [TEXT]
                                      list files of the backup with TEXT in their
                                      path, or copy them to a directory
  trove-server healthcheck            exit with 0 if the running server is well
  trove-server version

Environment: TROVE_DATA, TROVE_LISTEN, TROVE_SETUP_CODE, TROVE_PLAIN_HTTP,
TROVE_BACKUP.
Everything else is set in the browser.
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{}", e.message);
            if let Some(h) = e.hint {
                eprintln!("{h}");
            }
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[String]) -> Result<()> {
    let s = Settings::from_env()?;
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words[..] {
        [] | ["run"] => server::run(&s),
        // The second is what it was called before 0.7.
        ["recover-super-admin"] | ["new-admin-key", ..] => recover(&s),
        ["add-library", path] => {
            println!("Folders can now live in {}.", server::add_library(&s, path.as_ref())?.display());
            Ok(())
        }
        ["restore", ref rest @ ..] => {
            let mut libraries = Vec::new();
            for pair in rest.chunks(2) {
                match pair {
                    ["--library", path] => libraries.push(PathBuf::from(path)),
                    _ => return Err(ApiError::invalid(HELP)),
                }
            }
            for line in server::restore(&s, &libraries)? {
                println!("{line}");
            }
            println!("Restored. Start the server now. Devices compare their files with it by themselves.");
            Ok(())
        }
        ["read-backup", ref rest @ ..] => {
            let (mut from, mut to, mut text) = (None, None, None);
            let mut rest = rest.iter();
            while let Some(w) = rest.next() {
                match *w {
                    "--from" => {
                        from = Some(PathBuf::from(rest.next().ok_or_else(|| ApiError::invalid(HELP))?))
                    }
                    "--to" => to = Some(PathBuf::from(rest.next().ok_or_else(|| ApiError::invalid(HELP))?)),
                    w if text.is_none() && !w.starts_with("--") => text = Some(w),
                    _ => return Err(ApiError::invalid(HELP)),
                }
            }
            read::read_backup(&s.data, from.as_deref(), to.as_deref(), text.unwrap_or_default())
        }
        ["healthcheck"] => server::healthcheck(&s),
        ["version" | "--version" | "-V"] => {
            println!("{}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        ["help" | "--help" | "-h"] => {
            print!("{HELP}");
            Ok(())
        }
        _ => Err(ApiError::invalid(HELP)),
    }
}

fn recover(s: &Settings) -> Result<()> {
    println!(
        "{}\n
This is the new key of the super admin. It is shown only now, so save it, and sign in with it on the web page.
The old key and the codes from the old phone have ended. You set up new codes when you sign in.
Files, other users and their computers are as they were.",
        server::recover_super_admin(s)?
    );
    Ok(())
}
