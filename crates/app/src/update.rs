//! Keeps Trove itself up to date. It asks one question per new version, or none if the user prefers that
//! (docs/client.md §11).

use crate::windows::{App, wide};
use serde_json::{Value, json};
use std::{
    os::windows::process::CommandExt,
    process::Command,
    ptr::null_mut,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use trove_client::{
    Result, VERSION, lock,
    update::{self, Settings, Source, Update},
};
use trove_core::time::{self, now_ms};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, S_OK, WPARAM},
    UI::{
        Controls::{
            TASKDIALOG_BUTTON, TASKDIALOGCONFIG, TDF_ALLOW_DIALOG_CANCELLATION, TDF_USE_HICON_MAIN,
            TDN_CREATED, TaskDialogIndirect,
        },
        Shell::{
            QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
        },
        WindowsAndMessaging::{
            HWND_TOPMOST, IDCANCEL, LoadIconW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos,
        },
    },
};

const MINUTE: i64 = 60_000;
const DAY: i64 = 24 * 60 * MINUTE;

#[derive(Default)]
pub struct Updater {
    /// The new version, once its installer is here.
    found: Mutex<Option<Update>>,
    settings: Mutex<Settings>,
    installing: AtomicBool,
    finding: Mutex<()>,
}

impl Updater {
    /// What the window shows.
    pub fn json(&self) -> Value {
        json!({
            "version": lock(&self.found).as_ref().map(|u| u.version.clone()),
            "always": lock(&self.settings).always,
        })
    }

    fn change(&self, app: &App, change: impl FnOnce(&mut Settings)) -> Result<()> {
        let mut s = lock(&self.settings);
        let mut new = s.clone();
        change(&mut new);
        new.save(&app.home)?;
        *s = new;
        Ok(())
    }
    pub fn always(&self, app: &App, on: bool) -> Result<()> {
        app.settle("auto_update", on)?;
        self.change(app, |s| s.always = on)
    }
    /// Does as the user said on another computer. The background program keeps that in step.
    fn agree(&self, app: &App) {
        let (mine, all) = (lock(&self.settings).always, app.setting("auto_update"));
        let done = match all {
            Some(on) if on != mine => self.change(app, |s| s.always = on),
            // From before it was shared.
            None if mine => app.settle("auto_update", true),
            _ => Ok(()),
        };
        if let Err(e) = done {
            log(app, &format!("cannot keep the choice about updates: {e}"));
        }
    }

    /// Starts the installer, which stops this program and starts the new one. So this only returns if
    /// something went wrong.
    pub fn install(&self, app: &App, quiet: bool) -> Result<()> {
        if self.installing.swap(true, Ordering::Relaxed) {
            return Err("Trove is being updated already".into());
        }
        let r = self.run(app, quiet);
        self.installing.store(false, Ordering::Relaxed);
        if let Err(e) = &r {
            log(app, &format!("the update failed: {e}"));
        }
        r
    }
    /// Looks for a newer version and downloads its installer. One at a time, because both would write the
    /// same file.
    fn find(&self, app: &App) -> Result<Option<Update>> {
        let _one = lock(&self.finding);
        let s = Source::new()?;
        let u = s.look()?;
        if let Some(u) = &u {
            s.fetch(u, &app.home)?;
        }
        Ok(u)
    }
    fn run(&self, app: &App, quiet: bool) -> Result<()> {
        let found = lock(&self.found).clone();
        let u = match found {
            Some(u) => u,
            // Somebody who asks for it does not want to wait for the next look.
            None => self.find(app)?.ok_or("There is no newer version yet")?,
        };
        let installer = update::ready(&u, &app.home).inspect_err(|_| {
            // It is offered again once it was downloaded again.
            *lock(&self.found) = None;
        })?;
        log(app, &format!("updating from {VERSION} to {}", u.version));
        self.change(app, |s| {
            s.trying = Some(u.version.clone());
            s.reopen = app.visible.load(Ordering::Relaxed);
        })?;
        let look = if quiet { "/VERYSILENT" } else { "/SILENT" };
        let end = Command::new(installer)
            .args([look, "/SUPPRESSMSGBOXES", "/NORESTART", "/SP-"])
            .spawn()
            .and_then(|mut c| c.wait());
        self.change(app, |s| {
            s.trying = None;
            s.reopen = false;
            s.later = Some((u.version, now_ms() + DAY));
        })?;
        Err(match end {
            Ok(s) => format!("The installer ended early ({s}). Trove tries again tomorrow").into(),
            Err(e) => format!("Windows did not start the installer: {e}").into(),
        })
    }

    /// Looks at how the last update went. Returns whether the window was open before it.
    pub fn begin(&self, app: &App) -> bool {
        let mut s = Settings::load(&app.home);
        let reopen = std::mem::take(&mut s.reopen);
        if let Some(v) = s.trying.take() {
            let failed = update::newer(&v, VERSION);
            if failed {
                s.later = Some((v.clone(), now_ms() + DAY));
            }
            // First of all, because whatever ends this program now would make it look like a failure.
            if let Err(e) = s.save(&app.home) {
                log(app, &format!("cannot save how the update went: {e}"));
            }
            if failed {
                log(app, &format!("the update to {v} did not work"));
            } else {
                log(app, &format!("updated to {VERSION}"));
                update::tidy(&app.home);
            }
            // An installer that was cut off may have left the background program without this.
            let engine = std::env::current_exe().map(|e| e.with_file_name("trove-engine.exe"));
            if let Ok(e) = engine {
                let _ = Command::new(e).args(["autostart", "on"]).creation_flags(0x0800_0000).status();
            }
        }
        *lock(&self.settings) = s;
        reopen
    }

    /// Runs for as long as the program does.
    pub fn watch(&self, app: &Arc<App>) {
        // Signing in is busy enough.
        std::thread::sleep(Duration::from_secs(30));
        // By the clock on the wall, so that time asleep counts.
        let (mut next, mut since, mut said, mut fails) = (0, 0, String::new(), 0);
        let service = trove_client::shared::Nudge::default();
        loop {
            // Whoever updated the app wants the same version for everybody on this computer.
            service.look();
            self.agree(app);
            let now = now_ms();
            // The second part is for a clock that was set back.
            if now >= next || next > now + DAY {
                let found = self.find(app);
                let words = match &found {
                    Ok(None) => format!("{VERSION} is the latest version"),
                    Ok(Some(u)) => format!("{} is ready to install", u.version),
                    Err(e) => format!("cannot look for updates: {e}"),
                };
                if words != said {
                    log(app, &words);
                    said = words;
                }
                fails = if found.is_ok() { 0 } else { fails + 1 };
                // Often it is over in a moment, such as a network that is not up yet.
                next = now
                    + match fails {
                        0 => 6 * 60 * MINUTE,
                        1 => MINUTE,
                        2 => 5 * MINUTE,
                        _ => 60 * MINUTE,
                    };
                if let Ok(u) = found {
                    let mut old = lock(&self.found);
                    if *old != u {
                        since = now;
                        *old = u;
                    }
                }
            }
            let ready = lock(&self.found).clone();
            if let Some(u) = ready {
                let s = lock(&self.settings).clone();
                let wait = s.later.is_some_and(|(v, until)| v == u.version && now < until);
                if wait || self.installing.load(Ordering::Relaxed) {
                } else if s.always {
                    // Not under the user's hands, and between transfers if there is a pause within a day.
                    if !app.visible.load(Ordering::Relaxed) && (app.idle() || now > since + DAY) {
                        let _ = self.install(app, true);
                    }
                } else if !disturbs() {
                    self.offer(app, &u);
                }
            }
            std::thread::sleep(Duration::from_secs(10));
        }
    }

    fn offer(&self, app: &App, u: &Update) {
        let Some((yes, always)) = question(&u.version) else { return };
        if always && let Err(e) = app.settle("auto_update", true) {
            log(app, &format!("cannot tell the other computers: {e}"));
        }
        let saved = self.change(app, |s| {
            s.always |= always;
            if !yes {
                s.later = Some((u.version.clone(), now_ms() + 7 * DAY));
            }
        });
        if let Err(e) = saved {
            log(app, &format!("cannot save what was chosen: {e}"));
            // Without this, the question would come back at once.
            lock(&self.settings).later = Some((u.version.clone(), now_ms() + DAY));
        }
        if yes && let Err(e) = self.install(app, false) {
            crate::windows::complain(&format!("Trove could not be updated. {e}."));
        }
    }
}

fn log(app: &App, what: &str) {
    use std::io::Write;
    let f = std::fs::OpenOptions::new().create(true).append(true).open(app.home.join("update.log"));
    if let Ok(mut f) = f {
        let _ = writeln!(f, "{} {what}", time::format(now_ms()));
    }
}

/// Whether the user is giving a presentation, playing or watching something on the whole screen.
fn disturbs() -> bool {
    let mut s = 0;
    let known = unsafe { SHQueryUserNotificationState(&mut s) } == S_OK;
    known && [QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN].contains(&s)
}

/// In front of other windows, but without taking the keyboard from somebody who is typing.
unsafe extern "system" fn in_front(w: HWND, what: u32, _: WPARAM, _: LPARAM, _: isize) -> i32 {
    if what == TDN_CREATED as u32 {
        unsafe { SetWindowPos(w, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE) };
    }
    S_OK
}

/// Asks whether to update, and whether to ever ask again. `None` if Windows cannot show it.
fn question(version: &str) -> Option<(bool, bool)> {
    const UPDATE: i32 = 100;
    let title = wide("Trove");
    let main = wide("There’s a new version of Trove. Do you want to update?");
    let more = wide(&format!(
        "This takes a few seconds, and then Trove goes on syncing. You have {VERSION}, the new one is {version}."
    ));
    let always = wide("Always automatically update Trove");
    let (yes, no) = (wide("Update"), wide("Not now"));
    let buttons = [
        TASKDIALOG_BUTTON { nButtonID: UPDATE, pszButtonText: yes.as_ptr() },
        TASKDIALOG_BUTTON { nButtonID: IDCANCEL, pszButtonText: no.as_ptr() },
    ];
    unsafe {
        let mut c: TASKDIALOGCONFIG = std::mem::zeroed();
        let me = windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null());
        c.cbSize = size_of::<TASKDIALOGCONFIG>() as u32;
        c.hInstance = me;
        c.dwFlags = TDF_ALLOW_DIALOG_CANCELLATION | TDF_USE_HICON_MAIN;
        c.pszWindowTitle = title.as_ptr();
        c.Anonymous1.hMainIcon = LoadIconW(me, 1 as _);
        c.pszMainInstruction = main.as_ptr();
        c.pszContent = more.as_ptr();
        c.cButtons = buttons.len() as u32;
        c.pButtons = buttons.as_ptr();
        c.nDefaultButton = UPDATE;
        c.pszVerificationText = always.as_ptr();
        c.pfCallback = Some(in_front);
        let (mut pressed, mut ticked) = (0, 0);
        let r = TaskDialogIndirect(&c, &mut pressed, null_mut(), &mut ticked);
        (r == S_OK).then_some((pressed == UPDATE, ticked != 0))
    }
}
