//! What differs between operating systems, apart from the disk.

use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};

/// The name that people know this computer by.
pub fn computer_name() -> String {
    let env = ["COMPUTERNAME", "HOSTNAME"].iter().find_map(|n| std::env::var(n).ok());
    let file = || std::fs::read_to_string("/etc/hostname").ok();
    let name = env.or_else(file).map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
    name.unwrap_or_else(|| "Computer".into())
}

pub fn platform() -> String {
    format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)
}

/// Whether there is any network that leads to an address, or to anywhere. Sends nothing.
pub fn has_network(address: &str) -> bool {
    use std::net::{IpAddr, UdpSocket};
    let host = address.rsplit_once(':').map_or(address, |a| a.0).trim_matches(['[', ']']);
    let leads = |to: &str| {
        let Ok(ip) = to.parse::<IpAddr>() else { return false };
        let from = if ip.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
        // For UDP, this only looks for a way there.
        UdpSocket::bind(from).and_then(|s| s.connect((ip, 9))).is_ok()
    };
    leads(host) || leads("1.1.1.1") || leads("2606:4700:4700::1111")
}

/// The user's own directory.
pub fn user_dir() -> PathBuf {
    let n = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(n).map_or_else(|| "/".into(), PathBuf::from)
}

/// Another sync program that looks after this directory, if any (docs/client.md §5).
pub fn other_sync(path: &Path) -> Option<&'static str> {
    #[cfg(windows)]
    if let Some(n) = os::cloud_root(path) {
        return Some(n);
    }
    let lower = |p: &Path| p.to_string_lossy().to_lowercase().replace('\\', "/");
    let here = lower(path);
    for n in ["OneDrive", "OneDriveConsumer", "OneDriveCommercial"] {
        if let Some(root) = std::env::var_os(n).filter(|r| !r.is_empty()) {
            let root = lower(Path::new(&root));
            if here == root || here.starts_with(&format!("{root}/")) || root.starts_with(&format!("{here}/"))
            {
                return Some("OneDrive");
            }
        }
    }
    let marks = [
        (".dropbox.cache", "Dropbox"),
        (".dropbox", "Dropbox"),
        (".SynologyWorkingDirectory", "Synology Drive"),
        (".nextcloudsync.log", "Nextcloud"),
        (".stfolder", "Syncthing"),
    ];
    for dir in path.ancestors() {
        if let Some((_, n)) = marks.iter().find(|(m, _)| dir.join(m).exists()) {
            return Some(n);
        }
    }
    None
}

#[cfg(windows)]
pub use os::{autostart, console, idle_for, keep_awake, on_mains, personal};

#[cfg(windows)]
mod os {
    use super::*;
    use std::{
        ffi::OsString,
        mem::zeroed,
        os::windows::{
            ffi::{OsStrExt, OsStringExt},
            process::CommandExt,
        },
        process::Command,
        ptr::null_mut,
    };
    use windows_sys::Win32::{
        Storage::CloudFilters::{
            CF_SYNC_ROOT_INFO_PROVIDER, CF_SYNC_ROOT_PROVIDER_INFO, CfGetSyncRootInfoByPath,
        },
        System::{
            Com::CoTaskMemFree,
            Console::{ATTACH_PARENT_PROCESS, AttachConsole},
            Power::{
                ES_CONTINUOUS, ES_SYSTEM_REQUIRED, GetSystemPowerStatus, SYSTEM_POWER_STATUS,
                SetThreadExecutionState,
            },
            SystemInformation::GetTickCount,
        },
        UI::{
            Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO},
            Shell::{
                FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Music, FOLDERID_Pictures,
                FOLDERID_Videos, SHGetKnownFolderPath,
            },
        },
    };
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    fn wide(p: &Path) -> Vec<u16> {
        p.as_os_str().encode_wide().chain([0]).collect()
    }

    /// Desktop and so on, where this user has them.
    pub fn personal() -> Vec<(&'static str, PathBuf)> {
        let all = [
            ("Desktop", FOLDERID_Desktop),
            ("Documents", FOLDERID_Documents),
            ("Pictures", FOLDERID_Pictures),
            ("Downloads", FOLDERID_Downloads),
            ("Music", FOLDERID_Music),
            ("Videos", FOLDERID_Videos),
        ];
        let find = |id| unsafe {
            let mut p = null_mut();
            let ok = SHGetKnownFolderPath(&id, 0, null_mut(), &mut p) == 0 && !p.is_null();
            let path = ok.then(|| {
                let len = (0..).take_while(|i| *p.add(*i) != 0).count();
                PathBuf::from(OsString::from_wide(std::slice::from_raw_parts(p, len)))
            });
            CoTaskMemFree(p.cast());
            path
        };
        all.into_iter().filter_map(|(n, id)| Some((n, find(id)?))).collect()
    }

    /// Whether Windows knows the directory as part of somebody's cloud storage.
    pub fn cloud_root(path: &Path) -> Option<&'static str> {
        // One that does not exist yet is judged by where it will be.
        let there = path.ancestors().find(|p| p.exists())?;
        let mut info: CF_SYNC_ROOT_PROVIDER_INFO = unsafe { zeroed() };
        let size = size_of::<CF_SYNC_ROOT_PROVIDER_INFO>() as u32;
        let p = wide(there);
        let r = unsafe {
            CfGetSyncRootInfoByPath(
                p.as_ptr(),
                CF_SYNC_ROOT_INFO_PROVIDER,
                (&raw mut info).cast(),
                size,
                null_mut(),
            )
        };
        if r != 0 {
            return None;
        }
        let name = String::from_utf16_lossy(&info.ProviderName);
        let name = name.trim_end_matches('\0').to_lowercase();
        // Trove's own folders are known from the settings.
        if name == "trove" {
            return None;
        }
        let known = [
            ("onedrive", "OneDrive"),
            ("icloud", "iCloud"),
            ("dropbox", "Dropbox"),
            ("google", "Google Drive"),
        ];
        Some(known.iter().find(|(k, _)| name.contains(k)).map_or("Another sync program", |k| k.1))
    }

    /// Keeps the computer from going to sleep by itself, for as long as this thread lives.
    pub fn keep_awake(on: bool) {
        unsafe {
            SetThreadExecutionState(if on { ES_CONTINUOUS | ES_SYSTEM_REQUIRED } else { ES_CONTINUOUS })
        };
    }
    pub fn on_mains() -> bool {
        unsafe {
            let mut s: SYSTEM_POWER_STATUS = zeroed();
            GetSystemPowerStatus(&mut s) == 0 || s.ACLineStatus != 0
        }
    }

    /// For how long nobody has touched the keyboard or the mouse, if that can be known.
    pub fn idle_for() -> Option<Duration> {
        unsafe {
            let mut i = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
            let ok = GetLastInputInfo(&mut i) != 0;
            ok.then(|| Duration::from_millis(GetTickCount().wrapping_sub(i.dwTime).into()))
        }
    }

    /// Lets the command line print something, because this is not a console program.
    pub fn console() {
        unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
    }

    fn task_name() -> String {
        format!("Trove\\{}", std::env::var("USERNAME").unwrap_or_else(|_| "user".into()))
    }
    fn schtasks(args: &[&str]) -> io::Result<()> {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        let out = Command::new(Path::new(&root).join("System32\\schtasks.exe"))
            .args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .output()?;
        if out.status.success() {
            return Ok(());
        }
        Err(io::Error::other(String::from_utf8_lossy(&out.stderr).trim().to_string()))
    }

    /// Has Windows start the engine at sign-in, and again within minutes whenever it is not running.
    pub fn autostart(on: bool) -> io::Result<()> {
        let name = task_name();
        if !on {
            return schtasks(&["/Delete", "/TN", &name, "/F"]);
        }
        let exe = std::env::current_exe()?;
        let user = match (std::env::var("USERDOMAIN"), std::env::var("USERNAME")) {
            (Ok(d), Ok(u)) => format!("{d}\\{u}"),
            (_, u) => u.unwrap_or_default(),
        };
        let file = std::env::temp_dir().join(format!("trove-task-{}.xml", std::process::id()));
        let write = |at_sign_in: bool| {
            let xml = task(&user, &exe.display().to_string(), at_sign_in);
            let bytes: Vec<u8> =
                [0xfeff].into_iter().chain(xml.encode_utf16()).flat_map(u16::to_le_bytes).collect();
            std::fs::write(&file, bytes)?;
            schtasks(&["/Create", "/TN", &name, "/XML", &file.display().to_string(), "/F"])
        };
        // Some computers let only administrators make a task that runs at sign-in. The other trigger is
        // enough: it starts the engine within five minutes, and the tray icon does so at once.
        let done = write(true).or_else(|_| write(false));
        let _ = std::fs::remove_file(&file);
        done
    }

    fn task(user: &str, exe: &str, at_sign_in: bool) -> String {
        let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
        let (user, exe) = (esc(user), esc(exe));
        let sign_in = if at_sign_in {
            format!("<LogonTrigger><Enabled>true</Enabled><UserId>{user}</UserId></LogonTrigger>")
        } else {
            String::new()
        };
        format!(
            r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
<RegistrationInfo><Description>Keeps your files in sync with your Trove server.</Description></RegistrationInfo>
<Triggers>{sign_in}<TimeTrigger><Repetition><Interval>PT5M</Interval></Repetition><StartBoundary>2026-01-01T00:00:00</StartBoundary><Enabled>true</Enabled></TimeTrigger></Triggers>
<Principals><Principal id="Author"><UserId>{user}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
<Settings><MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy><DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries><StopIfGoingOnBatteries>false</StopIfGoingOnBatteries><AllowHardTerminate>true</AllowHardTerminate><StartWhenAvailable>true</StartWhenAvailable><RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable><IdleSettings><StopOnIdleEnd>false</StopOnIdleEnd><RestartOnIdle>false</RestartOnIdle></IdleSettings><AllowStartOnDemand>true</AllowStartOnDemand><Enabled>true</Enabled><Hidden>false</Hidden><ExecutionTimeLimit>PT0S</ExecutionTimeLimit><Priority>6</Priority></Settings>
<Actions Context="Author"><Exec><Command>{exe}</Command><Arguments>run</Arguments></Exec></Actions>
</Task>"#
        )
    }
}

#[cfg(not(windows))]
mod os {
    use super::*;

    pub fn personal() -> Vec<(&'static str, PathBuf)> {
        let all = ["Desktop", "Documents", "Pictures", "Downloads", "Music", "Videos"]
            .map(|n| (n, user_dir().join(n)));
        all.into_iter().filter(|(_, p)| p.is_dir()).collect()
    }
    pub fn keep_awake(_: bool) {}
    pub fn on_mains() -> bool {
        true
    }
    pub fn idle_for() -> Option<Duration> {
        None
    }
    pub fn console() {}
    pub fn autostart(_: bool) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "This is only there on Windows so far"))
    }
}
#[cfg(not(windows))]
pub use os::{autostart, console, idle_for, keep_awake, on_mains, personal};
