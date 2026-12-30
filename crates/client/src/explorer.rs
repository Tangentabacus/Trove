//! The Status column of File Explorer.
//!
//! Explorer adds that column to on-demand folders by itself, but not always: not in a window that was open
//! when the folder became one, and not the first time a folder is shown if its type is fixed or not
//! detected. So this looks at the folders that Explorer shows, and adds the column where it is missing. It
//! does so once for each folder, so that somebody who removes the column is rid of it.

use std::{
    collections::HashSet,
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{Mutex, Once},
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::{HWND, PROPERTYKEY},
        Storage::EnhancedStorage::{PKEY_ItemNameDisplay, PKEY_StorageProviderUIStatus as STATUS},
        System::{
            Com::{
                CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
                IServiceProvider,
            },
            Variant::VARIANT,
        },
        UI::{
            Shell::{
                CM_ENUM_VISIBLE, Common::ITEMIDLIST, FVM_DETAILS, IColumnManager, IFolderView2,
                IPersistFolder2, IShellBrowser, IShellWindows, IWebBrowser2, SHGetNameFromIDList,
                SID_STopLevelBrowser, SIGDN, SIGDN_FILESYSPATH, SIGDN_NORMALDISPLAY, ShellWindows,
            },
            WindowsAndMessaging::{GetClassNameW, GetForegroundWindow},
        },
    },
    core::{Interface, Result},
};

use crate::lock;

/// The on-demand folders that are open.
static FOLDERS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
/// In each of them, the directories that were seen to. Every line is a path and a name, because the
/// entry in the sidebar has a view of its own.
const DONE: &str = ".trove/columns";

/// A folder that is looked after, until this is dropped.
pub struct Watch(PathBuf);

impl Watch {
    pub fn new(dir: &Path) -> Watch {
        static START: Once = Once::new();
        lock(&FOLDERS).push(dir.into());
        START.call_once(|| {
            let _ = std::thread::Builder::new().name("explorer".into()).spawn(run);
        });
        Watch(dir.into())
    }
}
impl Drop for Watch {
    fn drop(&mut self) {
        let mut all = lock(&FOLDERS);
        if let Some(i) = all.iter().position(|d| *d == self.0) {
            all.swap_remove(i);
        }
    }
}

fn run() {
    if unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_err() {
        return;
    }
    // Explorer may be about to add the column itself, so it has to be missing twice in a row.
    let mut missing = HashSet::new();
    loop {
        std::thread::sleep(Duration::from_millis(700));
        let front = unsafe { GetForegroundWindow() };
        missing = match is_explorer(front) && !lock(&FOLDERS).is_empty() {
            true => look(front, &missing).unwrap_or_default(),
            false => HashSet::new(),
        };
    }
}

fn is_explorer(w: HWND) -> bool {
    let mut name = [0; 32];
    let n = unsafe { GetClassNameW(w, &mut name) } as usize;
    String::from_utf16_lossy(&name[..n]) == "CabinetWClass"
}

/// Looks at all tabs of a window. Returns the views where the column is missing.
fn look(front: HWND, before: &HashSet<String>) -> Result<HashSet<String>> {
    let mut missing = HashSet::new();
    let all: IShellWindows = unsafe { CoCreateInstance(&ShellWindows, None, CLSCTX_ALL) }?;
    for i in 0..unsafe { all.Count() }? {
        // Tabs come and go while this looks.
        let t = tab(&all, i, front, before);
        if let Ok(mut f) =
            fs::OpenOptions::new().create(true).append(true).open(std::env::temp_dir().join("explorer.log"))
        {
            let _ = writeln!(f, "{i} {t:?}");
        }
        if let Ok(Some(view)) = t {
            missing.insert(view);
        }
    }
    Ok(missing)
}

fn tab(all: &IShellWindows, i: i32, front: HWND, before: &HashSet<String>) -> Result<Option<String>> {
    unsafe {
        let web: IWebBrowser2 = all.Item(&VARIANT::from(i))?.cast()?;
        if web.HWND()?.0 != front.0 as isize || web.Busy()?.as_bool() {
            return Ok(None);
        }
        let browser: IShellBrowser = web.cast::<IServiceProvider>()?.QueryService(&SID_STopLevelBrowser)?;
        let view: IFolderView2 = browser.QueryActiveShellView()?.cast()?;
        let id = view.GetFolder::<IPersistFolder2>()?.GetCurFolder()?;
        let (path, name) = (label(id, SIGDN_FILESYSPATH), label(id, SIGDN_NORMALDISPLAY));
        CoTaskMemFree(Some(id as _));
        let (path, name) = (path?, name?);
        let Some(root) = root_of(Path::new(&path)) else { return Ok(None) };
        // Only this kind of view has columns. The others show the icons by themselves.
        if view.GetCurrentViewMode()? != FVM_DETAILS.0 as u32 {
            return Ok(None);
        }
        let columns: IColumnManager = view.cast()?;
        let mut keys = vec![PROPERTYKEY::default(); columns.GetColumnCount(CM_ENUM_VISIBLE)? as usize];
        columns.GetColumns(CM_ENUM_VISIBLE, &mut keys)?;
        if keys.is_empty() || keys.contains(&STATUS) {
            return Ok(None);
        }
        let key = format!("{path}|{name}");
        let done = root.join(DONE);
        if fs::read_to_string(&done).is_ok_and(|s| s.lines().any(|l| l == key)) {
            return Ok(None);
        }
        if !before.contains(&key) {
            return Ok(Some(key));
        }
        let at = keys.iter().position(|k| *k == PKEY_ItemNameDisplay).map_or(0, |i| i + 1);
        keys.insert(at, STATUS);
        columns.SetColumns(&keys)?;
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&done) {
            let _ = writeln!(f, "{key}");
        }
        Ok(None)
    }
}

/// What Explorer calls a directory, or where it is.
unsafe fn label(id: *const ITEMIDLIST, how: SIGDN) -> Result<String> {
    unsafe {
        let s = SHGetNameFromIDList(id, how)?;
        let text = String::from_utf16_lossy(s.as_wide());
        CoTaskMemFree(Some(s.0 as _));
        Ok(text)
    }
}

/// The on-demand folder that a directory is in.
fn root_of(dir: &Path) -> Option<PathBuf> {
    let lower = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
    let dir = lower(dir);
    lock(&FOLDERS).iter().find(|f| dir.starts_with(lower(f))).cloned()
}
