use crate::update::Updater;
use serde_json::{Value, json};
use std::{
    fs,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    ptr::{null, null_mut},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tao::{
    dpi::LogicalSize,
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget},
    platform::windows::{IconExtWindows, WindowBuilderExtWindows, WindowExtWindows},
    window::{Icon, Window, WindowBuilder},
};
use tray_icon::{
    MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent,
    menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
};
use trove_client::{Result, config, control::Remote, lock};
use windows_sys::Win32::{
    Foundation::GlobalFree,
    System::{
        DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData},
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
        Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject},
    },
    UI::{
        Shell::ShellExecuteW,
        WindowsAndMessaging::{MB_ICONERROR, MessageBoxW, SW_SHOWNORMAL},
    },
};
use wry::{WebContext, WebView, WebViewBuilder};

enum Do {
    /// Show the window. With a link, offer to connect with it.
    Show(Option<String>),
    /// The page asked for something: a number for the answer, and the question.
    Ask(u64, Value),
    Answer(u64, Value),
    Status(Box<Value>),
    Menu(String),
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// Opens a directory or a web page the way a double click does.
fn open(what: &str) -> Result<()> {
    let (verb, what) = (wide("open"), wide(what));
    let r = unsafe { ShellExecuteW(null_mut(), verb.as_ptr(), what.as_ptr(), null(), null(), SW_SHOWNORMAL) };
    if r as isize > 32 {
        Ok(())
    } else {
        Err(format!("Windows could not open it (error {})", r as isize).into())
    }
}

fn copy(text: &str) -> Result<()> {
    const UNICODE_TEXT: u32 = 13;
    let text = wide(text);
    unsafe {
        if OpenClipboard(null_mut()) == 0 {
            return Err("Another program is using the clipboard. Try again".into());
        }
        EmptyClipboard();
        let m = GlobalAlloc(GMEM_MOVEABLE, text.len() * 2);
        let p = if m.is_null() { null_mut() } else { GlobalLock(m) };
        if !p.is_null() {
            std::ptr::copy_nonoverlapping(text.as_ptr(), p.cast(), text.len());
            GlobalUnlock(m);
            // From here on it belongs to Windows, unless this fails.
            if SetClipboardData(UNICODE_TEXT, m).is_null() {
                GlobalFree(m);
            }
        }
        CloseClipboard();
    }
    Ok(())
}

/// Starts the background program if it is not running.
fn engine(home: &Path) -> Result<Remote> {
    if let Ok(r) = Remote::open(home) {
        return Ok(r);
    }
    let exe = std::env::current_exe()?.with_file_name("trove-engine.exe");
    let mut child = Command::new(&exe).arg("run").creation_flags(0x0800_0000).spawn()?;
    for _ in 0..50 {
        std::thread::sleep(Duration::from_millis(200));
        if let Ok(r) = Remote::open(home) {
            return Ok(r);
        }
        if child.try_wait()?.is_some_and(|s| !s.success()) {
            let why = fs::read_to_string(home.join("last-error.txt")).unwrap_or_default();
            return Err(format!("The background program cannot start. {why}").into());
        }
    }
    Err("The background program does not answer".into())
}

pub struct App {
    pub home: PathBuf,
    proxy: Mutex<EventLoopProxy<Do>>,
    /// Only one thread at a time starts the engine.
    starting: Mutex<()>,
    pub visible: AtomicBool,
    updater: Updater,
}

impl App {
    fn post(&self, d: Do) {
        let _ = lock(&self.proxy).send_event(d);
    }

    fn engine(&self, ask: &Value) -> Value {
        let r = {
            let _one = lock(&self.starting);
            engine(&self.home)
        };
        match r.and_then(|mut r| r.ask(ask)) {
            Ok(v) => v,
            Err(e) => json!({"error": {"code": "engine", "message": e.to_string()}}),
        }
    }

    /// Whether nothing is on its way at the moment.
    pub fn idle(&self) -> bool {
        let s = self.engine(&json!({"do": "status"}));
        s["ok"]["folders"]
            .as_array()
            .is_some_and(|all| all.iter().all(|f| f["state"] != "syncing" && f["up"] == 0 && f["down"] == 0))
    }

    /// What the page can ask for beyond what the engine does.
    fn ask(&self, v: &Value) -> Value {
        let done = |r: Result<()>| match r {
            Ok(()) => json!({"ok": {}}),
            Err(e) => json!({"error": {"code": "failed", "message": e.to_string()}}),
        };
        let status = || self.engine(&json!({"do": "status"}))["ok"].clone();
        match v["do"].as_str().unwrap_or("") {
            "open_folder" => {
                let s = status();
                let f =
                    s["folders"].as_array().into_iter().flatten().find(|f| f["folder_id"] == v["folder_id"]);
                let path = f.and_then(|f| f["path"].as_str()).filter(|p| Path::new(p).is_dir());
                done(path.ok_or("The folder is not there".into()).and_then(open))
            }
            "open_web" => {
                let a = self.engine(&json!({"do": "invite", "kind": "browser"}));
                let Some(link) = a["ok"]["link"].as_str() else { return a };
                // Never anything else than a web page, whatever the server says.
                let web = link.starts_with("https://") || link.starts_with("http://");
                done(if web { open(link) } else { Err("The server gave no web address".into()) })
            }
            "status" => {
                let mut s = self.engine(v);
                if s["ok"].is_object() {
                    s["ok"]["update"] = self.updater.json();
                }
                s
            }
            "update" => done(self.updater.install(self, false)),
            "always_update" => done(self.updater.always(self, v["on"] == true)),
            "copy" => done(copy(v["text"].as_str().unwrap_or(""))),
            _ => self.engine(v),
        }
    }
}

struct Shown {
    // The page has to go before its window does.
    page: WebView,
    window: Window,
}

fn window(app: &Arc<App>, target: &EventLoopWindowTarget<Do>, web: &mut WebContext) -> Result<Shown> {
    let small = Icon::from_resource(1, None).ok();
    let window = WindowBuilder::new()
        .with_title("Trove")
        .with_inner_size(LogicalSize::new(620.0, 760.0))
        .with_min_inner_size(LogicalSize::new(420.0, 420.0))
        .with_window_icon(small.clone())
        .with_taskbar_icon(small)
        .build(target)?;
    let a = app.clone();
    let page = WebViewBuilder::new_with_web_context(web)
        .with_html(include_str!("window.html"))
        .with_devtools(false)
        // The page is all there is. Nothing in it leads anywhere else.
        .with_navigation_handler(|url| url.starts_with("about:") || url.starts_with("data:text/html"))
        .with_ipc_handler(move |r| {
            if let Ok(v) = serde_json::from_str::<Value>(r.body()) {
                a.post(Do::Ask(v["id"].as_u64().unwrap_or(0), v["ask"].clone()));
            }
        })
        .build(&window)?;
    Ok(Shown { page, window })
}

/// Tells the instance that is running already what this one was started for.
fn hand_over(home: &Path, link: Option<&str>) {
    if let Some(l) = link {
        let _ = config::write_whole(&home.join("open"), l.as_bytes());
    }
    unsafe { SetEvent(wake_event()) };
}
fn wake_event() -> *mut core::ffi::c_void {
    let name = wide("Local\\TroveShowWindow");
    unsafe { CreateEventW(null(), 0, 0, name.as_ptr()) }
}

pub fn complain(what: &str) {
    let (text, title) = (wide(what), wide("Trove"));
    unsafe { MessageBoxW(null_mut(), text.as_ptr(), title.as_ptr(), MB_ICONERROR) };
}

pub fn main() {
    if let Err(e) = run() {
        complain(&format!("Trove cannot start: {e}"));
    }
}

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let quiet = args.iter().any(|a| a == "--background");
    let link = args.iter().find(|a| a.starts_with("trove:")).cloned();
    let home = config::home();
    config::private_dir(&home)?;
    let alone =
        fs::OpenOptions::new().create(true).write(true).truncate(false).open(home.join("window.lock"))?;
    if alone.try_lock().is_err() {
        if !quiet {
            hand_over(&home, link.as_deref());
        }
        return Ok(());
    }
    let _ = fs::remove_file(home.join("open"));

    let events = EventLoopBuilder::<Do>::with_user_event().build();
    let app = Arc::new(App {
        home: home.clone(),
        proxy: Mutex::new(events.create_proxy()),
        starting: Mutex::new(()),
        visible: AtomicBool::new(false),
        updater: Updater::default(),
    });
    let reopen = app.updater.begin(&app);
    let a = app.clone();
    std::thread::spawn(move || a.updater.watch(&a));

    let a = app.clone();
    std::thread::spawn(move || {
        let e = wake_event() as usize;
        while !(e as *mut core::ffi::c_void).is_null()
            && unsafe { WaitForSingleObject(e as *mut core::ffi::c_void, INFINITE) } == 0
        {
            let link = fs::read_to_string(a.home.join("open")).ok();
            let _ = fs::remove_file(a.home.join("open"));
            a.post(Do::Show(link));
        }
    });
    // Keeps the icon right, and the engine running.
    let a = app.clone();
    std::thread::spawn(move || {
        loop {
            let s = a.engine(&json!({"do": "status"}));
            a.post(Do::Status(Box::new(s)));
            std::thread::sleep(Duration::from_secs(if a.visible.load(Ordering::Relaxed) { 3 } else { 10 }));
        }
    });

    let menu = Menu::new();
    let line = MenuItem::with_id("line", "Starting", false, None);
    let pause = MenuItem::with_id("pause", "Pause for 1 hour", true, None);
    menu.append_items(&[
        &line,
        &PredefinedMenuItem::separator(),
        &MenuItem::with_id("open", "Open Trove", true, None),
        &MenuItem::with_id("sync", "Check everything now", true, None),
        &pause,
    ])?;
    let icon = |n: u16| tray_icon::Icon::from_resource(n, None);
    let (normal, paused, trouble) = (icon(1)?, icon(2)?, icon(3)?);
    let a = app.clone();
    MenuEvent::set_event_handler(Some(Arc::new(move |e: MenuEvent| a.post(Do::Menu(e.id.0)))));
    let a = app.clone();
    TrayIconEvent::set_event_handler(Some(move |e| {
        let click = matches!(
            e,
            TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. }
        );
        if click {
            a.post(Do::Show(None));
        }
    }));

    let mut web = WebContext::new(Some(home.join("window")));
    let (mut tray, mut shown, mut is_paused, mut greeted) = (None, None::<Shown>, false, quiet);
    let mut show = (!quiet || reopen).then_some(link);
    events.run(move |event, target, flow| {
        *flow = ControlFlow::Wait;
        let _held = &alone;
        if tray.is_none() && matches!(event, Event::NewEvents(_)) {
            tray = TrayIconBuilder::new()
                .with_menu(Box::new(menu.clone()))
                .with_menu_on_left_click(false)
                .with_tooltip("Trove")
                .with_icon(normal.clone())
                .build()
                .ok();
        }
        match event {
            Event::UserEvent(Do::Show(link)) => show = Some(link),
            Event::UserEvent(Do::Menu(id)) => match id.as_str() {
                "open" => show = Some(None),
                id => {
                    let ask = match id {
                        "sync" => json!({"do": "sync"}),
                        _ if is_paused => json!({"do": "resume"}),
                        _ => json!({"do": "pause", "minutes": 60}),
                    };
                    let a = app.clone();
                    std::thread::spawn(move || {
                        a.engine(&ask);
                        a.post(Do::Status(Box::new(a.engine(&json!({"do": "status"})))));
                    });
                }
            },
            Event::UserEvent(Do::Ask(id, v)) => {
                if v["do"] == "choose_folder" {
                    // This one belongs to the window's thread.
                    let mut d = rfd::FileDialog::new().set_title("Choose a folder");
                    if let Some(from) =
                        Path::new(v["from"].as_str().unwrap_or("")).ancestors().find(|p| p.is_dir())
                    {
                        d = d.set_directory(from);
                    }
                    if let Some(s) = &shown {
                        d = d.set_parent(&s.window);
                    }
                    app.post(Do::Answer(id, json!({"ok": d.pick_folder()})));
                } else {
                    let a = app.clone();
                    std::thread::spawn(move || a.post(Do::Answer(id, a.ask(&v))));
                }
            }
            Event::UserEvent(Do::Answer(id, v)) => {
                if let Some(s) = &shown {
                    let _ = s.page.evaluate_script(&format!("answer({id}, {v})"));
                }
            }
            Event::UserEvent(Do::Status(v)) => {
                let (words, bad) = summary(&v);
                let s = &v["ok"];
                is_paused = s["paused"] == true;
                line.set_text(&words);
                pause.set_text(if is_paused { "Resume" } else { "Pause for 1 hour" });
                if let Some(t) = &tray {
                    let _ = t.set_tooltip(Some(format!("Trove: {words}")));
                    let i = if is_paused {
                        &paused
                    } else if bad {
                        &trouble
                    } else {
                        &normal
                    };
                    let _ = t.set_icon(Some(i.clone()));
                }
                // A computer that was never connected gets asked once per sign-in at most.
                if !std::mem::replace(&mut greeted, true) && s["server"].is_null() && shown.is_none() {
                    show = Some(None);
                }
            }
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => {
                // Gives back the memory too. The icon stays.
                shown = None;
                app.visible.store(false, Ordering::Relaxed);
            }
            _ => {}
        }
        if let Some(link) = show.take() {
            if shown.is_none() {
                match window(&app, target, &mut web) {
                    Ok(s) => shown = Some(s),
                    Err(e) => {
                        let text =
                            wide(&format!("The window cannot open: {e}. Syncing goes on in the background."));
                        let title = wide("Trove");
                        unsafe { MessageBoxW(null_mut(), text.as_ptr(), title.as_ptr(), MB_ICONERROR) };
                    }
                }
            }
            if let Some(s) = &shown {
                app.visible.store(true, Ordering::Relaxed);
                s.window.set_minimized(false);
                s.window.set_visible(true);
                s.window.set_focus();
                unsafe {
                    windows_sys::Win32::UI::WindowsAndMessaging::SetForegroundWindow(s.window.hwnd() as _)
                };
                if let Some(l) = link {
                    let l = Value::from(l);
                    // The page may not be there yet, so this waits for it.
                    let js = format!(
                        "(f => f(f))(f => window.pairWith ? pairWith({l}) : setTimeout(() => f(f), 50))"
                    );
                    let _ = s.page.evaluate_script(&js);
                }
            }
        }
    });
}

/// One line for the icon, and whether something needs the user.
fn summary(v: &Value) -> (String, bool) {
    let s = &v["ok"];
    if s.is_null() {
        return ("not running".into(), true);
    }
    let folders = || s["folders"].as_array().into_iter().flatten();
    let sum = |k: &str| folders().filter_map(|f| f[k].as_u64()).sum::<u64>();
    let is = |state: &str| folders().any(|f| f["state"] == state);
    let (left, issues) = (sum("up") + sum("down"), sum("issue_count"));
    match s["connection"]["state"].as_str().unwrap_or("") {
        _ if s["server"].is_null() => ("not connected yet".into(), false),
        _ if s["paused"] == true => ("paused".into(), false),
        "unauthorized" | "stranger" => ("has to be connected again".into(), true),
        "offline" => ("the server cannot be reached".into(), false),
        _ if is("stopped") => ("a folder cannot sync".into(), true),
        _ if left > 0 => (format!("syncing, {left} files left"), false),
        _ if is("syncing") => ("syncing".into(), false),
        _ if issues > 0 => (format!("up to date, except for {issues} files"), true),
        _ => ("everything is up to date".into(), false),
    }
}
