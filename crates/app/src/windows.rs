use crate::update::Updater;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    ptr::{null, null_mut},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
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
use trove_client::{Result, config, control::Remote, health, lock, menu, pairing, shared};
use windows_sys::Win32::{
    Foundation::GlobalFree,
    System::{
        DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData},
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
        Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject},
    },
    UI::{
        Shell::ShellExecuteW,
        WindowsAndMessaging::{
            ASFW_ANY, AllowSetForegroundWindow, GetForegroundWindow, MB_ICONERROR, MessageBoxW, SW_SHOWNORMAL,
        },
    },
};
use wry::{WebContext, WebView, WebViewBuilder};

/// The states that have a sign on the icon. Icon 2 of the program is the first one with Trove's own icon
/// under it, and icon 6 the first one alone.
const SIGNS: [&str; 4] = ["ok", "syncing", "attention", "paused"];

/// The name that Windows knows Trove's notifications by. The installer registers it.
const NOTIFIER: &str = "Trove.App";

enum Do {
    /// Show the window. With a link, offer to connect with it, and with a file, show its older versions.
    Show(Option<String>),
    /// The page asked for something: a number for the answer, and the question.
    Ask(u64, Value),
    Answer(u64, Value),
    /// How it goes, as the engine sees it.
    Health(Box<Value>),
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

/// Opens File Explorer with a file selected in it.
fn reveal(path: &Path) -> Result<()> {
    // A name with a quotation mark cannot be there, and nothing else ends the argument.
    let what = path.display().to_string().replace('/', "\\");
    if what.contains('"') || fs::symlink_metadata(path).is_err() {
        return Err("It is not there any more".into());
    }
    Command::new("explorer.exe").raw_arg(format!("/select,\"{what}\"")).spawn()?;
    Ok(())
}

/// Shows a notification with a button that opens the window, where the problem is on top.
fn notify(title: &str, text: &str) -> windows::core::Result<()> {
    use windows::{
        Data::Xml::Dom::XmlDocument,
        UI::Notifications::{ToastNotification, ToastNotificationManager},
        core::HSTRING,
    };
    let esc = |s: &str| {
        let s: String = s.chars().filter(|c| !c.is_control()).collect();
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
    };
    let x = XmlDocument::new()?;
    x.LoadXml(&HSTRING::from(format!(
        r#"<toast activationType="protocol" launch="trove:show"><visual><binding template="ToastGeneric"><text>{}</text><text>{}</text></binding></visual><actions><action content="Fix it" activationType="protocol" arguments="trove:show"/><action content="Not now" activationType="system" arguments="dismiss"/></actions></toast>"#,
        esc(title),
        esc(text)
    )))?;
    let toast = ToastNotification::CreateToastNotification(&x)?;
    // A newer one takes the place of the last.
    toast.SetTag(&HSTRING::from("problem"))?;
    ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(NOTIFIER))?.Show(&toast)
}
/// Takes notifications away that are not true any more.
fn unnotify() {
    use windows::{UI::Notifications::ToastNotificationManager, core::HSTRING};
    let _ = ToastNotificationManager::History().and_then(|h| h.ClearWithId(&HSTRING::from(NOTIFIER)));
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
    /// Set to look at once how it goes.
    hurry: (Mutex<bool>, Condvar),
    /// Whether the window is open.
    pub visible: AtomicBool,
    updater: Updater,
    /// The folders whose files have older versions, for the right-click menu.
    roots: Mutex<Vec<String>>,
    /// Whether that is in Windows 11's first menu, as [`menu::first`] said the last time.
    first_menu: Mutex<Option<bool>>,
}

impl App {
    fn post(&self, d: Do) {
        let _ = lock(&self.proxy).send_event(d);
    }

    fn hurry(&self) {
        *lock(&self.hurry.0) = true;
        self.hurry.1.notify_all();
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

    /// One of the settings that the background program keeps. `None` if nobody ever chose, or if
    /// it does not answer.
    pub fn setting(&self, name: &str) -> Option<bool> {
        self.engine(&json!({"do": "status"}))["ok"]["settings"][name].as_bool()
    }
    pub fn settle(&self, name: &str, on: bool) -> Result<()> {
        let a = self.engine(&json!({"do": "set", "name": name, "on": on}));
        a["error"]["message"].as_str().map_or(Ok(()), |e| Err(e.into()))
    }

    /// Asks the service that works for everybody on this computer. `None` if there is none, or if it does not
    /// answer.
    fn everyone(ask: &Value) -> Option<Value> {
        Remote::open(&shared::dir()?).ok()?.ask(ask).ok()
    }

    /// Does something about the folders for everybody. What needs an administrator is asked for by Windows.
    fn ask_everyone(&self, v: &Value) -> Value {
        let mut v = v.clone();
        let what = v["do"].as_str().unwrap_or("").to_string();
        if matches!(
            what.as_str(),
            "sync"
                | "check"
                | "space"
                | "free_up"
                | "mend"
                | "rename"
                | "settle"
                | "answer"
                | "ignore"
                | "ignore_nothing"
                | "update"
        ) {
            let silent = json!({"error": {"code": "engine", "message": "Trove's service for everyone on this computer does not answer"}});
            return App::everyone(&v).unwrap_or(silent);
        }
        let server = App::everyone(&json!({"do": "status"})).unwrap_or_default()["ok"]["server"].clone();
        if what == "pair" || (what == "share" && server.is_null()) {
            // It gets a connection of its own, which this user's connection vouches for.
            let a = self.engine(&json!({"do": "invite", "kind": "sync"}));
            if a["ok"]["link"].is_null() {
                return a;
            }
            v["link"] = a["ok"]["link"].clone();
        }
        shared::elevated(&v)
    }

    /// The user's own engine and the one for everybody, as one.
    fn status(&self) -> Value {
        let ask = json!({"do": "status"});
        let mut s = self.engine(&ask);
        let Some(all) = App::everyone(&ask).map(|a| a["ok"].clone()).filter(Value::is_object) else {
            return s;
        };
        let mine = &mut s["ok"];
        if !mine.is_object() {
            return s;
        }
        for list in ["folders", "moving", "news"] {
            let theirs = all[list].as_array().cloned().unwrap_or_default();
            let theirs = theirs.into_iter().map(|mut f| {
                f["everyone"] = true.into();
                // IT looks after them, so the page offers nothing that would be refused.
                f["managed"] = all["managed"].clone();
                f
            });
            if let Some(l) = mine[list].as_array_mut() {
                l.extend(theirs);
            }
        }
        if let Some(l) = mine["news"].as_array_mut() {
            l.sort_by_key(|n| std::cmp::Reverse(n["at"].as_i64()));
        }
        mine["managed"] = all["managed"].clone();
        mine["health"] = health::combine(mine["health"].take(), &all["health"]);
        s
    }

    /// Whether nothing is on its way at the moment.
    pub fn idle(&self) -> bool {
        let s = self.engine(&json!({"do": "status"}));
        s["ok"]["folders"]
            .as_array()
            .is_some_and(|all| all.iter().all(|f| f["state"] != "syncing" && f["up"] == 0 && f["down"] == 0))
    }

    /// Keeps the right-click menu to the files that have older versions.
    fn mind_menu(&self, roots: Vec<String>) {
        let mut now = lock(&self.roots);
        if *now != roots && self.show_menu(&roots) {
            *now = roots;
        }
    }
    fn show_menu(&self, roots: &[String]) -> bool {
        *lock(&self.first_menu) = menu::first();
        std::env::current_exe().is_ok_and(|e| menu::show(&e, roots).is_ok())
    }
    /// Puts it into the first menu of Windows 11, which an administrator has to allow, or takes it out.
    fn set_first_menu(&self, on: bool) -> Result<()> {
        if on {
            let a = shared::elevated(&json!({"do": "first_menu"}));
            if let Some(e) = a["error"]["message"].as_str() {
                return Err(e.into());
            }
        } else {
            menu::put_back()?;
        }
        self.show_menu(&lock(&self.roots));
        if *lock(&self.first_menu) == Some(on) {
            return Ok(());
        }
        Err(if on {
            "Windows added it for the administrator and not for you. This only works if your own account may allow it"
        } else {
            "Windows kept it"
        }
        .into())
    }

    /// Asks the user's own engine about a file, and the one for everybody if it is in none of the user's folders.
    fn ask_about_file(&self, v: &Value) -> Value {
        let a = self.engine(v);
        if a["error"]["code"] != "not_here" {
            return a;
        }
        let Some(mut b) = App::everyone(v) else { return a };
        if b["ok"].is_object() {
            b["ok"]["everyone"] = true.into();
        }
        b
    }

    /// What the page can ask for beyond what the engine does.
    fn ask(&self, v: &Value) -> Value {
        let done = |r: Result<()>| match r {
            Ok(()) => json!({"ok": {}}),
            Err(e) => json!({"error": {"code": "failed", "message": e.to_string()}}),
        };
        // Where a folder is, among the user's own or those for everybody.
        let place = || {
            let s = self.status();
            let all = s["ok"]["folders"].as_array().cloned().unwrap_or_default();
            let same = |f: &&Value| f["folder_id"] == v["folder_id"] && f["everyone"] == v["everyone"];
            all.iter().find(same).and_then(|f| f["path"].as_str()).map(PathBuf::from)
        };
        match v["do"].as_str().unwrap_or("") {
            "open_folder" => {
                let path = place().filter(|p| p.is_dir());
                done(
                    path.ok_or("The folder is not there".into()).and_then(|p| open(&p.display().to_string())),
                )
            }
            "reveal" => {
                let inside = v["path"].as_str().filter(|p| !p.split(['/', '\\']).any(|p| p == ".."));
                let path = inside.and_then(|i| Some(place()?.join(i)));
                done(path.ok_or("The folder is not there".into()).and_then(|p| reveal(&p)))
            }
            "versions" | "restore_version" => {
                let a = self.ask_about_file(v);
                self.hurry();
                a
            }
            "open_version" => {
                let mut ask = v.clone();
                ask["do"] = "copy_version".into();
                let a = self.engine(&ask);
                match a["ok"]["path"].as_str() {
                    Some(p) => done(open(p)),
                    None => a,
                }
            }
            "first_menu" => done(self.set_first_menu(v["on"] == true)),
            "settings" => done(match v["page"].as_str() {
                Some("network") => open("ms-settings:network-status"),
                Some("storage") => open("ms-settings:storagesense"),
                // This one has the button that runs it.
                Some("storage_sense") => open("ms-settings:storagepolicies"),
                _ => Err("There is no such page".into()),
            }),
            "open_web" => {
                let a = self.engine(&json!({"do": "invite", "kind": "browser"}));
                let Some(link) = a["ok"]["link"].as_str() else { return a };
                // Never anything else than a web page, whatever the server says.
                let web = link.starts_with("https://") || link.starts_with("http://");
                done(if web { open(link) } else { Err("The server gave no web address".into()) })
            }
            "away_sign_in" => {
                let a = self.engine(v);
                self.hurry();
                match a["ok"]["url"].as_str() {
                    // Never anything else than a web page, whatever was said.
                    Some(u) if u.starts_with("https://") || u.starts_with("http://") => done(open(u)),
                    _ => a,
                }
            }
            "open_server" => {
                let text = |k: &str| v[k].as_str().unwrap_or("");
                match pairing::page(text("address"), text("name")) {
                    Ok((address, url)) => match open(&url) {
                        Ok(()) => json!({"ok": {"address": address}}),
                        Err(e) => done(Err(e)),
                    },
                    Err(e) => done(Err(e.into())),
                }
            }
            "status" => {
                let mut s = self.status();
                if s["ok"].is_object() {
                    s["ok"]["update"] = self.updater.json();
                    s["ok"]["first_menu"] = json!(*lock(&self.first_menu));
                }
                s
            }
            // What is for the program around the page comes first, whichever folder it is about.
            "ignore_nothing" => {
                App::everyone(v);
                let a = self.engine(v);
                self.hurry();
                a
            }
            "sync" | "check" if v["everyone"].is_null() => {
                App::everyone(v);
                let a = self.engine(v);
                self.hurry();
                a
            }
            _ if v["everyone"] == true => {
                let a = self.ask_everyone(v);
                self.hurry();
                a
            }
            "update" => done(self.updater.install(self, false)),
            "always_update" => done(self.updater.always(self, v["on"] == true)),
            "copy" => done(copy(v["text"].as_str().unwrap_or(""))),
            _ => {
                let a = self.engine(v);
                self.hurry();
                a
            }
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
fn hand_over(home: &Path, what: Option<&str>) {
    if let Some(l) = what {
        let _ = config::write_whole(&home.join("open"), l.as_bytes());
    }
    // Windows lets only the program that somebody just started come to the front.
    unsafe { AllowSetForegroundWindow(ASFW_ANY) };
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
    // Anything else that starts with trove: only opens the window, as notifications do.
    let link = args.iter().find(|a| a.starts_with("trove://")).cloned();
    // A file from the right-click menu.
    let link = args.iter().position(|a| a == "--versions").and_then(|i| args.get(i + 1).cloned()).or(link);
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
        hurry: Default::default(),
        visible: AtomicBool::new(false),
        updater: Updater::default(),
        roots: Mutex::default(),
        first_menu: Mutex::default(),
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
        let ask = json!({"do": "health"});
        let mut line: Option<Remote> = None;
        let (mut shared_line, mut shared_at) = (None::<Remote>, None::<Instant>);
        loop {
            // One connection serves for all the questions, until it breaks.
            let answer = match line.as_mut().map(|l| l.ask(&ask)) {
                Some(Ok(v)) => v,
                _ => {
                    line = None;
                    let v = a.engine(&ask);
                    if v["error"].is_null() {
                        line = Remote::open(&a.home).ok();
                    }
                    v
                }
            };
            let mut answer = answer;
            let roots = |v: &Value| -> Vec<String> {
                let all = v["ok"]["roots"].as_array().into_iter().flatten();
                all.filter_map(|p| p.as_str().map(String::from)).collect()
            };
            let mut folders = answer["ok"].is_object().then(|| roots(&answer));
            // Most computers have no such service, so it is looked for less often.
            if shared_line.is_none() && shared_at.is_none_or(|t| t.elapsed() > Duration::from_secs(10)) {
                shared_at = Some(Instant::now());
                shared_line = shared::dir().and_then(|d| Remote::open(&d).ok());
            }
            if let Some(l) = &mut shared_line {
                match l.ask(&ask) {
                    Ok(v) if answer["ok"].is_object() => {
                        folders.iter_mut().for_each(|f| f.extend(roots(&v)));
                        answer["ok"] = health::combine(answer["ok"].take(), &v["ok"]);
                    }
                    Ok(_) => {}
                    Err(_) => shared_line = None,
                }
            }
            if let Some(f) = folders {
                a.mind_menu(f);
            }
            a.post(Do::Health(Box::new(answer)));
            let (now, news) = &a.hurry;
            let wait = news.wait_timeout_while(lock(now), Duration::from_secs(1), |h| !*h);
            *wait.unwrap_or_else(|e| e.into_inner()).0 = false;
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
    let normal = icon(1)?;
    let signed = [icon(2)?, icon(3)?, icon(4)?, icon(5)?];
    let signs: Vec<Option<Icon>> = (6..10).map(|n| Icon::from_resource(n, None).ok()).collect();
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
    let (mut now, mut told) = (String::new(), HashSet::<String>::new());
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
                "open" | "line" => show = Some(None),
                id => {
                    let ask = match id {
                        "sync" => json!({"do": "check"}),
                        _ if is_paused => json!({"do": "resume"}),
                        _ => json!({"do": "pause", "minutes": 60}),
                    };
                    let a = app.clone();
                    std::thread::spawn(move || {
                        a.engine(&ask);
                        a.hurry();
                    });
                }
            },
            Event::UserEvent(Do::Ask(id, v)) => {
                if v["do"] == "choose_folder" {
                    // This one belongs to the window's thread.
                    let many = v["many"] == true;
                    let title = if many { "Choose one or more folders" } else { "Choose a folder" };
                    let mut d = rfd::FileDialog::new().set_title(title);
                    if let Some(from) =
                        Path::new(v["from"].as_str().unwrap_or("")).ancestors().find(|p| p.is_dir())
                    {
                        d = d.set_directory(from);
                    }
                    if let Some(s) = &shown {
                        d = d.set_parent(&s.window);
                    }
                    app.post(Do::Answer(
                        id,
                        if many { json!({"ok": d.pick_folders()}) } else { json!({"ok": d.pick_folder()}) },
                    ));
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
            Event::UserEvent(Do::Health(v)) => {
                let h = &v["ok"];
                let state = h["state"].as_str().unwrap_or("attention");
                let words = h["line"].as_str().unwrap_or("the background program does not run");
                is_paused = state == "paused";
                line.set_text(capital(words));
                // It leads to where the problem can be solved.
                line.set_enabled(state == "attention");
                pause.set_text(if is_paused { "Resume" } else { "Pause for 1 hour" });
                if let Some(t) = &tray {
                    let tip: String = format!("Trove: {words}").chars().take(120).collect();
                    let _ = t.set_tooltip(Some(tip));
                    if now != state {
                        let _ = t.set_icon(Some(sign(state).map_or(&normal, |i| &signed[i]).clone()));
                        if let Some(s) = &shown {
                            s.window.set_overlay_icon(sign(state).and_then(|i| signs[i].as_ref()));
                        }
                        now = state.into();
                    }
                }
                tell(h, &mut told, shown.as_ref());
                // A computer that was never connected gets asked once per sign-in at most.
                if !std::mem::replace(&mut greeted, true) && state == "setup" && shown.is_none() {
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
                s.window.set_overlay_icon(sign(&now).and_then(|i| signs[i].as_ref()));
                s.window.set_minimized(false);
                s.window.set_visible(true);
                app.visible.store(true, Ordering::Relaxed);
                s.window.set_focus();
                unsafe {
                    windows_sys::Win32::UI::WindowsAndMessaging::SetForegroundWindow(s.window.hwnd() as _)
                };
                if let Some(l) = link {
                    let what = if l.starts_with("trove://") { "pairWith" } else { "versionsOf" };
                    let l = Value::from(l);
                    // The page may not be there yet, so this waits for it.
                    let js =
                        format!("(f => f(f))(f => window.{what} ? {what}({l}) : setTimeout(() => f(f), 50))");
                    let _ = s.page.evaluate_script(&js);
                }
            }
        }
    });
}

/// The place of a state in [`SIGNS`].
fn sign(state: &str) -> Option<usize> {
    SIGNS.iter().position(|s| *s == state)
}

fn capital(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

/// Notifies about problems that are new and need somebody. Each is told once for as long as it lasts.
fn tell(h: &Value, told: &mut HashSet<String>, shown: Option<&Shown>) {
    // Without an answer nothing is known, and while paused nothing is asked for.
    let Some(all) = h["problems"].as_array().filter(|_| h["state"] != "paused") else { return };
    let here: Vec<&Value> = all.iter().filter(|p| p["alert"] == true).collect();
    let id = |p: &Value| p["id"].as_str().unwrap_or("").to_string();
    let new: Vec<&&Value> = here.iter().filter(|p| !told.contains(&id(p))).collect();
    let looking = shown.is_some_and(|s| unsafe { GetForegroundWindow() } as isize == s.window.hwnd());
    if let (Some(p), false, true) = (new.first(), looking, h["notify"] != false) {
        let title = match new.len() {
            1 => p["title"].as_str().unwrap_or("").to_string(),
            n => format!("{n} things need your attention"),
        };
        let text = p[if new.len() == 1 { "text" } else { "title" }].as_str().unwrap_or("").to_string();
        std::thread::spawn(move || notify(&title, &text));
    } else if here.is_empty() && !told.is_empty() {
        std::thread::spawn(unnotify);
    }
    *told = here.into_iter().map(id).collect();
}
