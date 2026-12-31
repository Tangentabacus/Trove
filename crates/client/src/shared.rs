//! Folders for everybody who uses this computer (docs/client.md §3): the service that syncs them, and what
//! an administrator does to set it up. Only on Windows so far.
//!
//! Three programs take part. The window runs as whoever is signed in and may only look. The service does
//! the syncing, under an account of its own with few rights. In between, [`elevated`] starts this program once
//! more, as an administrator, for one request that Windows asks the user about.

use crate::{Result, control::Remote, engine::Engine, lock, update};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{Mutex, TryLockError},
};

/// Where the service keeps its own things. Nobody else can look into it.
pub fn home_in(dir: &Path) -> PathBuf {
    dir.join("data")
}

#[cfg(windows)]
use windows_side::make;
#[cfg(windows)]
pub use windows_side::{
    act, default_place, deploy, dir, elevated, is_private, remove, run_service, serve_request,
};

#[cfg(not(windows))]
mod other {
    use super::*;

    pub fn dir() -> Option<PathBuf> {
        None
    }
    pub fn default_place(_: &str) -> Option<PathBuf> {
        None
    }
    pub fn is_private(_: &Path) -> bool {
        false
    }
    fn no() -> Value {
        json!({"error": {"code": "unsupported", "message": "Folders for everybody on a computer are only there on Windows so far"}})
    }
    pub fn elevated(_: &Value) -> Value {
        no()
    }
    pub fn act(_: &Value) -> Value {
        no()
    }
    pub fn make(path: &Path) -> Result<Value> {
        std::fs::create_dir_all(path)?;
        Ok(json!(trove_engine::realfs::RealFs::open(path)?.place()?))
    }
    pub fn run_service() {}
    pub fn deploy(_: &str) -> Result<()> {
        Err(no()["error"]["message"].as_str().unwrap_or("").into())
    }
    pub fn remove() -> Result<()> {
        deploy("")
    }
    pub fn serve_request(_: &str) {}
}
#[cfg(not(windows))]
use other::make;
#[cfg(not(windows))]
pub use other::{act, default_place, deploy, dir, elevated, is_private, remove, run_service, serve_request};

/// Makes a directory for everybody inside one that an administrator has prepared for that, and returns which one
/// it is. The service can do this by itself, because nobody else can write in there.
pub fn prepare_inside(root: &Path, place: (u64, u64), path: &Path) -> Result<Value> {
    if path.parent() != Some(root) || trove_engine::realfs::RealFs::open(root)?.place()? != place {
        return Err(format!("{} is not the folder that Trove was given", root.display()).into());
    }
    make(path)
}

/// Whether a folder is on this computer for everybody.
pub fn has(folder: &str) -> bool {
    let ask = |d: PathBuf| Remote::open(&d).ok()?.ask(&json!({"do": "status"})).ok();
    let Some(s) = dir().and_then(ask) else { return false };
    s["ok"]["folders"].as_array().into_iter().flatten().any(|f| f["folder_id"] == folder)
}

/// Puts a newer version of this program in its own place, and ends it so that Windows starts the new one.
/// Anybody may ask for that, because only what the makers of Trove have signed is taken.
pub fn update_self(engine: &Engine) -> Result<()> {
    static ONE: Mutex<()> = Mutex::new(());
    let _one = match ONE.try_lock() {
        Ok(l) => l,
        Err(TryLockError::Poisoned(e)) => e.into_inner(),
        Err(TryLockError::WouldBlock) => return Err("Trove is being updated already".into()),
    };
    let source = update::Source::new()?;
    let Some(u) = source.look()? else { return Ok(()) };
    let new = source.fetch_engine(&u, engine.home())?;
    let me = std::env::current_exe()?;
    let old = me.with_extension("old");
    let _ = std::fs::remove_file(&old);
    // Windows does not replace a program that runs, but it renames it.
    std::fs::rename(&me, &old)?;
    if let Err(e) = std::fs::rename(&new, &me) {
        std::fs::rename(&old, &me)?;
        return Err(e.into());
    }
    engine.shared.log(format_args!("updated to {}", u.version));
    engine.leave_for_update();
    Ok(())
}

/// Remembers how the last request to update went, so that it is not made all the time.
#[derive(Default)]
pub struct Nudge(Mutex<Option<std::time::Instant>>);

impl Nudge {
    /// Has the service update itself if it is older than this program.
    pub fn look(&self) {
        let Some(Ok(mut r)) = dir().map(|d| crate::control::Remote::open(&d)) else { return };
        let version = r.ask(&json!({"do": "status"})).unwrap_or_default()["ok"]["version"].clone();
        let mut last = lock(&self.0);
        if !update::newer(crate::VERSION, version.as_str().unwrap_or(""))
            || last.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(3600))
        {
            return;
        }
        *last = Some(std::time::Instant::now());
        drop(last);
        let _ = r.ask(&json!({"do": "update"}));
    }
}

#[cfg(windows)]
mod windows_side {
    use super::*;
    use crate::{control::Remote, folder};
    use std::{
        ffi::OsString,
        fs,
        io::{self, BufRead, BufReader, Read, Write},
        mem::zeroed,
        net::{Ipv4Addr, TcpListener, TcpStream},
        os::windows::{
            ffi::{OsStrExt, OsStringExt},
            fs::OpenOptionsExt,
            io::AsRawHandle,
        },
        ptr::{null, null_mut},
        sync::{Arc, OnceLock},
        time::{Duration, Instant},
    };
    use trove_core::{hash::block_hash, secret};
    use trove_engine::access::{Access, Restoring};
    use windows_sys::Win32::{
        Foundation::{
            CloseHandle, ERROR_CANCELLED, ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_DOES_NOT_EXIST,
            ERROR_SERVICE_EXISTS, ERROR_SERVICE_SPECIFIC_ERROR, LocalFree,
        },
        Security::{
            Authentication::Identity as lsa, Authorization::ConvertSidToStringSidW, LookupAccountNameW,
        },
        Storage::FileSystem as win,
        System::{
            Com::CoTaskMemFree,
            Registry::{HKEY_LOCAL_MACHINE, REG_DWORD, REG_SZ, RegDeleteTreeW, RegSetKeyValueW},
            Services as sv,
            Threading::WaitForSingleObject,
        },
        UI::{
            Shell::{
                FOLDERID_ProgramData, FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX86, FOLDERID_Public,
                FOLDERID_UserProfiles, FOLDERID_Windows, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
                SHGetKnownFolderPath, ShellExecuteExW,
            },
            WindowsAndMessaging::SW_HIDE,
        },
    };

    const NAME: &str = "TroveShared";
    const EXE: &str = "trove-engine.exe";
    const UNINSTALL: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\TroveShared";
    /// Where whoever looks after many computers finds why one could not be set up.
    const DEPLOY: &str = r"SOFTWARE\Trove";
    /// Stands for the directory that holds all folders of a managed computer.
    const MANAGED: &str = "managed";
    const SPACES: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\Desktop\NameSpace";

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }
    fn wide_path(p: &Path) -> Vec<u16> {
        p.as_os_str().encode_wide().chain([0]).collect()
    }
    fn ok(r: i32) -> io::Result<()> {
        if r == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }
    fn code(e: &io::Error) -> u32 {
        e.raw_os_error().unwrap_or(0) as u32
    }
    unsafe fn text(p: *const u16) -> OsString {
        unsafe {
            let len = (0..).take_while(|i| *p.add(*i) != 0).count();
            OsString::from_wide(std::slice::from_raw_parts(p, len))
        }
    }

    /// A directory of Windows. Not from the environment, which every user can change for the programs that
    /// they start, also for those that then run as an administrator.
    fn known(id: windows_sys::core::GUID) -> Option<PathBuf> {
        unsafe {
            let mut p = null_mut();
            let found = SHGetKnownFolderPath(&id, 0, null_mut(), &mut p) == 0 && !p.is_null();
            let path = found.then(|| PathBuf::from(text(p)));
            CoTaskMemFree(p.cast());
            path
        }
    }

    /// Where the service is, whether it is there or not.
    pub fn dir() -> Option<PathBuf> {
        Some(known(FOLDERID_ProgramFiles)?.join("Trove"))
    }

    fn lower(p: &Path) -> PathBuf {
        p.to_string_lossy().to_lowercase().replace('/', "\\").into()
    }

    /// `C:\Trove\<name>`, on the disk that Windows is on.
    pub fn default_place(name: &str) -> Option<PathBuf> {
        Some(known(FOLDERID_Windows)?.ancestors().last()?.join("Trove").join(name))
    }

    /// Whether a place belongs to one user, to Windows or to programs.
    pub fn is_private(path: &Path) -> bool {
        let here = lower(path);
        let inside = |id| known(id).is_some_and(|d| here.starts_with(lower(&d)));
        let around = |id| known(id).is_some_and(|d| lower(&d).starts_with(&here));
        let ours = [FOLDERID_Windows, FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX86, FOLDERID_ProgramData];
        ours.into_iter().any(|id| inside(id) || around(id))
            || around(FOLDERID_UserProfiles)
            || (inside(FOLDERID_UserProfiles) && !inside(FOLDERID_Public))
    }

    // ---- The service

    type Status = sv::SERVICE_STATUS_HANDLE;
    static ENGINE: OnceLock<Arc<Engine>> = OnceLock::new();

    fn say(h: Status, state: u32, error: u32) {
        let s = sv::SERVICE_STATUS {
            dwServiceType: sv::SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: if state == sv::SERVICE_RUNNING {
                sv::SERVICE_ACCEPT_STOP | sv::SERVICE_ACCEPT_SHUTDOWN
            } else {
                0
            },
            dwWin32ExitCode: if error == 0 { 0 } else { ERROR_SERVICE_SPECIFIC_ERROR },
            dwServiceSpecificExitCode: error,
            dwCheckPoint: 0,
            dwWaitHint: 60_000,
        };
        unsafe { sv::SetServiceStatus(h, &s) };
    }

    unsafe extern "system" fn control(what: u32) {
        if matches!(what, sv::SERVICE_CONTROL_STOP | sv::SERVICE_CONTROL_SHUTDOWN)
            && let Some(e) = ENGINE.get()
        {
            e.leave();
        }
    }

    unsafe extern "system" fn service_main(_: u32, _: *mut *mut u16) {
        let h = unsafe { sv::RegisterServiceCtrlHandlerW(wide(NAME).as_ptr(), Some(control)) };
        say(h, sv::SERVICE_START_PENDING, 0);
        let begin = || -> Result<Option<Arc<Engine>>> {
            let dir = dir().ok_or("Windows does not say where programs are")?;
            let _ = fs::remove_file(dir.join(EXE).with_extension("old"));
            Engine::start_for_everyone(&home_in(&dir), &dir)
        };
        match begin() {
            Ok(Some(e)) => {
                let _ = ENGINE.set(e.clone());
                say(h, sv::SERVICE_RUNNING, 0);
                e.wait();
                say(h, sv::SERVICE_STOP_PENDING, 0);
                e.stop();
                // An error is what makes Windows start it again.
                say(h, sv::SERVICE_STOPPED, u32::from(e.is_updated()));
            }
            Ok(None) => say(h, sv::SERVICE_STOPPED, 0),
            Err(e) => {
                if let Some(d) = dir() {
                    let _ = fs::write(home_in(&d).join("last-error.txt"), e.to_string());
                }
                say(h, sv::SERVICE_STOPPED, 2);
            }
        }
    }

    /// What Windows starts at boot.
    pub fn run_service() {
        let name = wide(NAME);
        let table = [
            sv::SERVICE_TABLE_ENTRYW {
                lpServiceName: name.as_ptr().cast_mut(),
                lpServiceProc: Some(service_main),
            },
            unsafe { zeroed() },
        ];
        unsafe { sv::StartServiceCtrlDispatcherW(table.as_ptr()) };
    }

    // ---- Setting it up, as an administrator

    struct Service(sv::SC_HANDLE);
    impl Drop for Service {
        fn drop(&mut self) {
            unsafe { sv::CloseServiceHandle(self.0) };
        }
    }
    fn some(h: sv::SC_HANDLE) -> io::Result<Service> {
        if h.is_null() { Err(io::Error::last_os_error()) } else { Ok(Service(h)) }
    }
    fn manager() -> io::Result<Service> {
        some(unsafe { sv::OpenSCManagerW(null(), null(), sv::SC_MANAGER_ALL_ACCESS) })
    }
    fn service() -> io::Result<Option<Service>> {
        let m = manager()?;
        match some(unsafe { sv::OpenServiceW(m.0, wide(NAME).as_ptr(), sv::SERVICE_ALL_ACCESS) }) {
            Ok(s) => Ok(Some(s)),
            Err(e) if code(&e) == ERROR_SERVICE_DOES_NOT_EXIST => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn stop(s: &Service) -> Result<()> {
        unsafe {
            let mut now: sv::SERVICE_STATUS = zeroed();
            sv::ControlService(s.0, sv::SERVICE_CONTROL_STOP, &mut now);
            let end = Instant::now() + Duration::from_secs(60);
            loop {
                ok(sv::QueryServiceStatus(s.0, &mut now))?;
                if now.dwCurrentState == sv::SERVICE_STOPPED {
                    return Ok(());
                }
                if Instant::now() > end {
                    return Err("Trove's service does not stop. Restart the computer and try again".into());
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }

    /// The service's own account, in Windows' two notations.
    fn account() -> io::Result<(Vec<u64>, String)> {
        let name = wide(&format!("NT SERVICE\\{NAME}"));
        let (mut sid, mut domain) = (vec![0u64; 16], vec![0u16; 300]);
        let (mut n, mut d, mut kind) = (128, 300, 0);
        unsafe {
            let p = sid.as_mut_ptr().cast();
            ok(LookupAccountNameW(null(), name.as_ptr(), p, &mut n, domain.as_mut_ptr(), &mut d, &mut kind))?;
            let mut s = null_mut();
            ok(ConvertSidToStringSidW(p, &mut s))?;
            let out = text(s).to_string_lossy().into_owned();
            LocalFree(s.cast());
            Ok((sid, out))
        }
    }

    /// Lets the service change the permissions of files that people move into a shared folder, or takes that
    /// away again. It has this privilege only on while it does so ([`trove_engine::access`]).
    fn may_restore(yes: bool) -> io::Result<()> {
        let (mut sid, _) = account()?;
        let mut name = wide("SeRestorePrivilege");
        let bytes = ((name.len() - 1) * 2) as u16;
        unsafe {
            let about: lsa::LSA_OBJECT_ATTRIBUTES = zeroed();
            let mut policy = zeroed();
            let access = (lsa::POLICY_CREATE_ACCOUNT | lsa::POLICY_LOOKUP_NAMES) as u32;
            let done = |status| match lsa::LsaNtStatusToWinError(status) {
                0 => Ok(()),
                e => Err(io::Error::from_raw_os_error(e as i32)),
            };
            done(lsa::LsaOpenPolicy(null(), &about, access, &mut policy))?;
            let right = lsa::LSA_UNICODE_STRING {
                Length: bytes,
                MaximumLength: bytes + 2,
                Buffer: name.as_mut_ptr(),
            };
            let sid = sid.as_mut_ptr().cast();
            let r = if yes {
                lsa::LsaAddAccountRights(policy, sid, &right, 1)
            } else {
                lsa::LsaRemoveAccountRights(policy, sid, false, &right, 1)
            };
            lsa::LsaClose(policy);
            done(r)
        }
    }

    /// Opens a directory itself, also if it is a link, to change who may use it.
    fn open_dir(p: &Path) -> io::Result<fs::File> {
        fs::OpenOptions::new()
            .access_mode(win::FILE_READ_ATTRIBUTES | win::READ_CONTROL | win::WRITE_DAC | win::WRITE_OWNER)
            .share_mode(win::FILE_SHARE_READ | win::FILE_SHARE_WRITE | win::FILE_SHARE_DELETE)
            .custom_flags(win::FILE_FLAG_BACKUP_SEMANTICS | win::FILE_FLAG_OPEN_REPARSE_POINT)
            .open(p)
    }
    /// Gives a directory to the administrators, with these permissions. Fails for a link.
    fn close_off(p: &Path, access: &str) -> Result<()> {
        let _on = Restoring::begin()?;
        put_access(&ordinary(p)?, access)
    }
    /// The same for a directory in a place that others may have had control over. Nothing is changed if a
    /// link further up leads somewhere else: its permissions would change there. Returns how it was.
    fn close_off_here(p: &Path, access: &str) -> Result<Before> {
        let _on = Restoring::begin()?;
        let f = right_here(p)?;
        let (was, protected) = Access::of(&f)?;
        let before = Before { f, was, protected };
        if let Err(e) = put_access(&before.f, access) {
            // The owner may have changed already.
            let _ = before.again();
            return Err(e);
        }
        Ok(before)
    }
    /// The permissions that a directory had.
    struct Before {
        f: fs::File,
        was: Access,
        protected: bool,
    }
    impl Before {
        fn again(&self) -> Result<()> {
            let _on = Restoring::begin()?;
            self.was.put(&self.f, self.protected)?;
            self.was.own(&self.f)?;
            Ok(())
        }
    }
    /// Gives directories back the permissions they had, unless it is told that they stay as they are now.
    #[derive(Default)]
    struct Undo(Vec<Before>);
    impl Drop for Undo {
        fn drop(&mut self) {
            for b in self.0.iter().rev() {
                // There is nobody to tell, and the reason for undoing it matters more.
                let _ = b.again();
            }
        }
    }
    fn put_access(f: &fs::File, access: &str) -> Result<()> {
        let all = Access::parse(&format!("O:BAD:P{access}"))?;
        all.own(f)?;
        all.put(f, true)?;
        Ok(())
    }
    /// Opens a directory that is where its path says, with no link on the way.
    fn right_here(p: &Path) -> Result<fs::File> {
        let f = ordinary(p)?;
        let mut buf = vec![0u16; 1 << 15];
        let n = unsafe {
            win::GetFinalPathNameByHandleW(f.as_raw_handle() as _, buf.as_mut_ptr(), buf.len() as u32, 0)
        } as usize;
        if n == 0 || n >= buf.len() {
            return Err(io::Error::last_os_error().into());
        }
        let real = PathBuf::from(OsString::from_wide(&buf[..n]));
        let asked = PathBuf::from(format!(r"\\?\{}", p.display()));
        if lower(&real).components().ne(lower(&asked).components()) {
            return Err(
                format!("{} leads somewhere else. Choose the folder that it leads to", p.display()).into()
            );
        }
        Ok(f)
    }
    fn ordinary(p: &Path) -> Result<fs::File> {
        let f = open_dir(p)?;
        let m = f.metadata()?;
        use std::os::windows::fs::MetadataExt;
        if !m.is_dir() || m.file_attributes() & win::FILE_ATTRIBUTE_REPARSE_POINT != 0 && is_link(&f)? {
            return Err(format!("{} is not an ordinary folder", p.display()).into());
        }
        Ok(f)
    }
    /// An on-demand folder is a reparse point too, but not one that leads elsewhere.
    fn is_link(f: &fs::File) -> io::Result<bool> {
        unsafe {
            let mut t: win::FILE_ATTRIBUTE_TAG_INFO = zeroed();
            let size = size_of::<win::FILE_ATTRIBUTE_TAG_INFO>() as u32;
            let h = f.as_raw_handle() as _;
            ok(win::GetFileInformationByHandleEx(h, win::FileAttributeTagInfo, (&raw mut t).cast(), size))?;
            Ok(t.ReparseTag & 0x2000_0000 != 0)
        }
    }

    const KEEPERS: &str = "(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
    const LOOK: &str = "(A;OICI;0x1200a9;;;BU)";

    /// Puts the service where only administrators can change it, and starts it.
    fn install() -> Result<PathBuf> {
        let dir = dir().ok_or("Windows does not say where programs are")?;
        let exe = dir.join(EXE);
        let old = service()?;
        if let Some(s) = &old {
            stop(s)?;
        }
        fs::create_dir_all(home_in(&dir))?;
        let m = manager()?;
        let command = wide(&format!("\"{}\" shared service", exe.display()));
        let (name, title) = (wide(NAME), wide("Trove for everyone on this computer"));
        let user = wide(&format!("NT SERVICE\\{NAME}"));
        let made = some(unsafe {
            sv::CreateServiceW(
                m.0,
                name.as_ptr(),
                title.as_ptr(),
                sv::SERVICE_ALL_ACCESS,
                sv::SERVICE_WIN32_OWN_PROCESS,
                sv::SERVICE_AUTO_START,
                sv::SERVICE_ERROR_NORMAL,
                command.as_ptr(),
                null(),
                null_mut(),
                null(),
                user.as_ptr(),
                null(),
            )
        });
        let s = match made {
            Err(e) if code(&e) == ERROR_SERVICE_EXISTS => old.ok_or(e)?,
            s => s?,
        };
        unsafe {
            let mut about =
                wide("Keeps the folders that everyone on this computer uses in sync with your Trove server.");
            let d = sv::SERVICE_DESCRIPTIONW { lpDescription: about.as_mut_ptr() };
            ok(sv::ChangeServiceConfig2W(s.0, sv::SERVICE_CONFIG_DESCRIPTION, (&raw const d).cast()))?;
            let again = |ms| sv::SC_ACTION { Type: sv::SC_ACTION_RESTART, Delay: ms };
            let mut steps = [again(1000), again(5000), again(60_000)];
            let f = sv::SERVICE_FAILURE_ACTIONSW {
                dwResetPeriod: 3600,
                lpRebootMsg: null_mut(),
                lpCommand: null_mut(),
                cActions: 3,
                lpsaActions: steps.as_mut_ptr(),
            };
            ok(sv::ChangeServiceConfig2W(s.0, sv::SERVICE_CONFIG_FAILURE_ACTIONS, (&raw const f).cast()))?;
            let f = sv::SERVICE_FAILURE_ACTIONS_FLAG { fFailureActionsOnNonCrashFailures: 1 };
            ok(sv::ChangeServiceConfig2W(
                s.0,
                sv::SERVICE_CONFIG_FAILURE_ACTIONS_FLAG,
                (&raw const f).cast(),
            ))?;
        }
        // It keeps itself up to date, so it may change what is in here, and nothing else.
        let (_, me) = account()?;
        close_off(&dir, &format!("{KEEPERS}(A;OICI;0x1301bf;;;{me}){LOOK}"))?;
        close_off(&home_in(&dir), &format!("{KEEPERS}(A;OICI;0x1301bf;;;{me})"))?;
        may_restore(true)?;
        let aside = exe.with_extension("old");
        let _ = fs::remove_file(&aside);
        if exe.exists() {
            fs::rename(&exe, &aside)?;
        }
        fs::copy(std::env::current_exe()?, &exe)?;
        fs::write(dir.join("trove.ico"), include_bytes!("../../app/icons/trove.ico"))?;
        for (n, v) in [
            ("DisplayName", "Trove for everyone on this computer".into()),
            ("DisplayIcon", dir.join("trove.ico").display().to_string()),
            ("DisplayVersion", crate::VERSION.into()),
            ("Publisher", "Trove".into()),
            ("UninstallString", format!("\"{}\" shared uninstall", exe.display())),
        ] {
            write(UNINSTALL, n, &v)?;
        }
        if let Err(e) = ok(unsafe { sv::StartServiceW(s.0, 0, null()) })
            && code(&e) != ERROR_SERVICE_ALREADY_RUNNING
        {
            return Err(e.into());
        }
        Ok(dir)
    }

    /// What the package for IT runs when it is removed.
    pub fn remove() -> Result<()> {
        uninstall()
    }
    fn uninstall() -> Result<()> {
        let dir = dir().ok_or("Windows does not say where programs are")?;
        if let Some(s) = service()? {
            if let Ok(mut r) = Remote::open(&home_in(&dir)) {
                let folders = r.ask(&json!({"do": "status"}))?["ok"]["folders"].clone();
                // This makes its folders ordinary ones, and tells the server.
                r.ask(&json!({"do": "disconnect"}))?;
                for f in folders.as_array().into_iter().flatten() {
                    sidebar(f["folder_id"].as_str().unwrap_or(""), None)?;
                }
            }
            sidebar(MANAGED, None)?;
            stop(&s)?;
            may_restore(false)?;
            ok(unsafe { sv::DeleteService(s.0) })?;
        }
        unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, wide(UNINSTALL).as_ptr()) };
        // A program that runs, as this one may, can only be renamed.
        let me = std::env::current_exe()?;
        if lower(&me).starts_with(lower(&dir)) {
            let aside = std::env::temp_dir().join(format!("trove-{}.old", std::process::id()));
            if fs::rename(&me, &aside).is_ok() {
                unsafe {
                    win::MoveFileExW(wide_path(&aside).as_ptr(), null(), win::MOVEFILE_DELAY_UNTIL_REBOOT)
                };
            }
        }
        // Windows takes a moment to let go of a program that has just ended.
        for _ in 0..20 {
            if fs::remove_dir_all(&dir).is_ok() || !dir.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        Ok(())
    }

    fn write(key: &str, name: &str, v: &str) -> io::Result<()> {
        let (key, name, v) = (wide(key), wide(name), wide(v));
        let bytes = (v.len() * 2) as u32;
        reg(unsafe {
            RegSetKeyValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), name.as_ptr(), REG_SZ, v.as_ptr().cast(), bytes)
        })
    }
    fn number(key: &str, name: &str, v: u32) -> io::Result<()> {
        let (key, name) = (wide(key), wide(name));
        let p = (&raw const v).cast();
        reg(unsafe { RegSetKeyValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), name.as_ptr(), REG_DWORD, p, 4) })
    }
    fn reg(r: u32) -> io::Result<()> {
        if r == 0 { Ok(()) } else { Err(io::Error::from_raw_os_error(r as i32)) }
    }

    /// Puts a folder into Explorer's sidebar for every user, under this name and at this place, or takes it out.
    /// See <https://learn.microsoft.com/windows/win32/shell/integrate-cloud-storage>.
    fn sidebar(folder: &str, there: Option<(&str, &Path)>) -> io::Result<()> {
        let h = block_hash(format!("sidebar {folder}").as_bytes()).to_string();
        let id = format!("{{{}-{}-{}-{}-{}}}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32]);
        let (class, space) = (format!(r"SOFTWARE\Classes\CLSID\{id}"), format!(r"{SPACES}\{id}"));
        let Some((name, path)) = there else {
            for k in [class, space] {
                unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, wide(&k).as_ptr()) };
            }
            return Ok(());
        };
        let title = if name.is_empty() { "Trove".into() } else { format!("Trove - {name}") };
        write(&class, "", &title)?;
        number(&class, "System.IsPinnedToNameSpaceTree", 1)?;
        number(&class, "SortOrderIndex", 0x42)?;
        let icon = dir().map(|d| d.join("trove.ico").display().to_string());
        write(&format!(r"{class}\DefaultIcon"), "", &icon.unwrap_or_default())?;
        let shell = known(FOLDERID_Windows).unwrap_or_default().join(r"System32\shell32.dll");
        write(&format!(r"{class}\InProcServer32"), "", &shell.display().to_string())?;
        write(&format!(r"{class}\Instance"), "CLSID", "{0E5AAE11-A475-4c5b-AB00-C66DE400274E}")?;
        let bag = format!(r"{class}\Instance\InitPropertyBag");
        number(&bag, "Attributes", 0x11)?;
        write(&bag, "TargetFolderPath", &path.display().to_string())?;
        number(&format!(r"{class}\ShellFolder"), "FolderValueFlags", 0x28)?;
        number(&format!(r"{class}\ShellFolder"), "Attributes", 0xF080_004D)?;
        write(&space, "", &title)?;
        let hide = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\HideDesktopIcons\NewStartPanel";
        number(hide, &id, 1)
    }

    /// Makes a directory ready for everybody, and returns which one it is. The service does the rest. If it
    /// refuses, `undo` gives back the permissions: the directory may be in use, also by Trove itself.
    fn prepare(path: &Path, undo: &mut Undo) -> Result<Value> {
        if !path.is_absolute() || path.parent().is_none() {
            return Err("Choose a folder on this computer".into());
        }
        if is_private(path) {
            return Err("That belongs to one user or to programs. Choose a place for everybody".into());
        }
        let (_, me) = account()?;
        // What is made on the way there is for looking only, so that nobody can put another folder in its place.
        let missing: Vec<&Path> = path.ancestors().take_while(|p| !p.exists()).collect();
        for p in missing.into_iter().rev() {
            if let Some(above) = p.parent() {
                let _on = Restoring::begin()?;
                right_here(above)?;
            }
            fs::create_dir(p)?;
            close_off_here(p, &format!("{KEEPERS}{LOOK}"))?;
        }
        undo.0.push(close_off_here(path, &format!("{KEEPERS}(A;OICI;FA;;;{me}){LOOK}"))?);
        // Left from an earlier time, or put there by somebody.
        for own in [".trove", ".trove\\staging"].map(|d| path.join(d)) {
            if fs::symlink_metadata(&own).is_ok() {
                undo.0.push(close_off_here(&own, &format!("{KEEPERS}(A;OICI;FA;;;{me})"))?);
            }
        }
        Ok(json!(trove_engine::realfs::RealFs::open(path)?.place()?))
    }

    /// [`prepare`] for the service itself.
    pub fn make(path: &Path) -> Result<Value> {
        let mut undo = Undo::default();
        let place = prepare(path, &mut undo)?;
        undo.0.clear();
        Ok(place)
    }

    /// What the package for IT runs, as the system: sets this computer up with a link from the server. The
    /// reason of a failure is also in the registry, because nobody sees what a package prints.
    pub fn deploy(link: &str) -> Result<()> {
        let done = deploy_with(link);
        if let Err(e) = &done {
            let _ = write(DEPLOY, "Problem", &e.to_string());
        } else {
            unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, wide(DEPLOY).as_ptr()) };
        }
        done
    }
    fn deploy_with(link: &str) -> Result<()> {
        let o = crate::engine::managed::order(link)?;
        let usual = || Some(known(FOLDERID_Windows)?.ancestors().last()?.join("Trove"));
        let root = o.root.or_else(usual).ok_or("Windows does not say where it is")?;
        if folder::owner(&root).is_some() {
            return Err(
                format!("{} is a folder that Trove syncs already. Choose another", root.display()).into()
            );
        }
        let there = service()?.is_some();
        // A newer one, which has updated itself, stays.
        let version =
            |mut r: Remote| Ok::<_, crate::Error>(r.ask(&json!({"do": "status"}))?["ok"]["version"].clone());
        let old = if there { remote(30).and_then(version).ok() } else { None };
        if !old
            .is_some_and(|v| v == crate::VERSION || update::newer(v.as_str().unwrap_or(""), crate::VERSION))
        {
            let made = install();
            if made.is_err() && !there {
                let _ = uninstall();
            }
            made?;
        }
        let mut undo = Undo::default();
        let go = |undo: &mut Undo| -> Result<Value> {
            let place = prepare(&root, undo)?;
            let what = json!({"do": "manage", "link": o.link, "root": root, "place": place, "free_after": o.free_after});
            remote(30)?.ask(&what)
        };
        let done = match go(&mut undo) {
            Ok(a) if a["error"].is_object() => Err(a["error"]["message"].as_str().unwrap_or("").into()),
            Ok(_) => Ok(()),
            Err(e) => Err(e),
        };
        if let Err(e) = done {
            drop(undo);
            if !there {
                let _ = uninstall();
            }
            return Err(e);
        }
        undo.0.clear();
        // The package is what stands in Windows' list of apps.
        number(UNINSTALL, "SystemComponent", 1)?;
        sidebar(MANAGED, Some(("", &root)))?;
        Ok(())
    }

    fn remote(patience: u64) -> Result<Remote> {
        let home = home_in(&dir().ok_or("Windows does not say where programs are")?);
        let end = Instant::now() + Duration::from_secs(patience);
        loop {
            match Remote::open(&home) {
                Ok(r) => return Ok(r),
                Err(e) if Instant::now() > end => {
                    let why = fs::read_to_string(home.join("last-error.txt")).unwrap_or_default();
                    return Err(format!("Trove's service does not answer ({e}). {why}").into());
                }
                Err(_) => std::thread::sleep(Duration::from_millis(200)),
            }
        }
    }

    /// Does what an administrator asked for. This process has to be one already.
    pub fn act(v: &Value) -> Value {
        act_on(v).unwrap_or_else(|e| json!({"error": {"code": "failed", "message": e.to_string()}}))
    }
    fn act_on(v: &Value) -> Result<Value> {
        let mut v = v.clone();
        let what = v["do"].as_str().unwrap_or("").to_string();
        // The service refuses the rest by itself.
        if matches!(what.as_str(), "uninstall" | "disconnect")
            && service()?.is_some()
            && remote(5)
                .and_then(|mut r| r.ask(&json!({"do": "status"})))
                .is_ok_and(|a| a["ok"]["managed"] == true)
        {
            return Err(
                "Your IT team looks after Trove on this computer. Remove the package that installed it"
                    .into(),
            );
        }
        if what == "uninstall" {
            uninstall()?;
            return Ok(json!({"ok": {}}));
        }
        if what == "first_menu" {
            crate::menu::put_first()?;
            return Ok(json!({"ok": {}}));
        }
        let mut fresh = false;
        if what == "share" && service()?.is_none() {
            fresh = true;
            if let Err(e) = install() {
                let _ = uninstall();
                return Err(e);
            }
        }
        let mut r = remote(if fresh { 30 } else { 5 })?;
        if matches!(what.as_str(), "share" | "pair")
            && let Some(link) = v["link"].as_str().map(String::from)
        {
            let name = format!("{} (everyone)", crate::system::computer_name());
            let a = r.ask(&json!({"do": "pair", "link": link, "name": name}))?;
            if what == "pair" || a["error"].is_object() {
                if fresh {
                    let _ = uninstall();
                }
                return Ok(a);
            }
        }
        let mut undo = Undo::default();
        // These need a directory, and only an administrator can say which one it is.
        if matches!(what.as_str(), "share" | "locate" | "download_again") {
            let path = match v["path"].as_str() {
                Some(p) => PathBuf::from(p),
                None => {
                    let s = r.ask(&json!({"do": "status"}))?;
                    let all = s["ok"]["folders"].as_array().cloned().unwrap_or_default();
                    let f = all.iter().find(|f| f["folder_id"] == v["folder_id"]);
                    f.and_then(|f| f["path"].as_str()).ok_or("This folder is not shared here")?.into()
                }
            };
            v["path"] = path.display().to_string().into();
            if what == "share" {
                // Most of what is wrong with a place shows before anything is changed there.
                let mut look = v.clone();
                look["do"] = "check_place".into();
                let a = r.ask(&look)?;
                if a["error"].is_object() {
                    if fresh {
                        drop(r);
                        let _ = uninstall();
                    }
                    return Ok(a);
                }
            }
            v["place"] = prepare(&path, &mut undo)?;
        }
        if what == "share" {
            v["do"] = "add_folder".into();
        }
        let a = r.ask(&v);
        // Without an answer, the folder may be in use by now, and then its permissions have to stay.
        if !a.as_ref().is_ok_and(|a| a["error"].is_object()) {
            undo.0.clear();
        }
        drop(undo);
        let a = a?;
        let folders = a["ok"]["folders"].as_array().cloned().unwrap_or_default();
        if a["error"].is_null() && matches!(what.as_str(), "share" | "locate") {
            for f in folders.iter().filter(|f| f["folder_id"] == v["folder_id"]) {
                let (name, path) = (f["name"].as_str().unwrap_or(""), f["path"].as_str().unwrap_or(""));
                sidebar(f["folder_id"].as_str().unwrap_or(""), Some((name, Path::new(path))))?;
            }
        }
        if what == "remove_folder" && a["error"].is_null() {
            sidebar(v["folder_id"].as_str().unwrap_or(""), None)?;
        }
        // Nothing stays behind that has nothing to do.
        if folders.is_empty()
            && a["ok"]["managed"] != true
            && (fresh || (what == "remove_folder" && a["error"].is_null()))
        {
            drop(r);
            uninstall()?;
        }
        Ok(a)
    }

    /// The other end of [`elevated`]: `<port> <secret>` says who asks.
    pub fn serve_request(from: &str) {
        let go = || -> Result<()> {
            let (port, secret) = from.split_once(' ').ok_or("this is only for Trove itself")?;
            let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, port.parse()?))?;
            writeln!(s, "{secret}")?;
            let mut line = String::new();
            BufReader::new(s.try_clone()?).take(1 << 20).read_line(&mut line)?;
            writeln!(s, "{}", act(&serde_json::from_str(&line)?))?;
            Ok(())
        };
        let _ = go();
    }

    /// Has an administrator's process do something, after Windows has asked the user, and waits for it.
    pub fn elevated(v: &Value) -> Value {
        ask_elevated(v).unwrap_or_else(|e| json!({"error": {"code": "failed", "message": e.to_string()}}))
    }
    fn ask_elevated(v: &Value) -> Result<Value> {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        l.set_nonblocking(true)?;
        let word = secret::new("");
        let exe = wide_path(&std::env::current_exe()?.with_file_name(EXE));
        let (verb, with) = (wide("runas"), wide(&format!("shared for {} {word}", l.local_addr()?.port())));
        let child = unsafe {
            let mut i: SHELLEXECUTEINFOW = zeroed();
            i.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
            i.fMask = SEE_MASK_NOCLOSEPROCESS;
            i.lpVerb = verb.as_ptr();
            i.lpFile = exe.as_ptr();
            i.lpParameters = with.as_ptr();
            i.nShow = SW_HIDE;
            if let Err(e) = ok(ShellExecuteExW(&mut i)) {
                return Err(if code(&e) == ERROR_CANCELLED {
                    "This changes the computer for everyone, so an administrator has to allow it".into()
                } else {
                    e.into()
                });
            }
            i.hProcess
        };
        let ended = || unsafe { WaitForSingleObject(child, 0) == 0 };
        let end = Instant::now() + Duration::from_secs(300);
        let answer = loop {
            let done = ended();
            if let Ok((mut s, _)) = l.accept() {
                s.set_nonblocking(false)?;
                s.set_read_timeout(Some(Duration::from_secs(300)))?;
                let mut lines = BufReader::new(s.try_clone()?);
                let mut line = String::new();
                (&mut lines).take(200).read_line(&mut line)?;
                if block_hash(line.trim().as_bytes()) != block_hash(word.as_bytes()) {
                    continue;
                }
                writeln!(s, "{v}")?;
                line.clear();
                lines.read_line(&mut line)?;
                break serde_json::from_str(&line).map_err(|_| "It ended early".into());
            }
            if done || Instant::now() > end {
                break Err("The setup did not answer".into());
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        unsafe { CloseHandle(child) };
        answer
    }
}
