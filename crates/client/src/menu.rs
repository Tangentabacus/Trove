//! "Older versions" in the right-click menu of files in Trove's folders (docs/client.md §7).
//!
//! The entry is a few values in the user's part of the registry. Windows 11 shows such entries only under
//! "Show more options". Its first menu takes entries of packages alone, and a package that nobody paid to have
//! signed needs an administrator once. So that is a choice in the settings, and the plain entry is there until
//! then.

use crate::Result;
use std::{io, path::Path};
use windows::{
    Foundation::Uri,
    Management::Deployment::{AddPackageOptions, PackageManager, RemovalOptions},
    core::HSTRING,
};
use windows_sys::Win32::{
    Foundation::ERROR_FILE_NOT_FOUND,
    System::Registry::{HKEY_CURRENT_USER, REG_MULTI_SZ, REG_SZ, RegDeleteTreeW, RegSetKeyValueW},
};

/// Who the package is, as `deploy/windows/menu.xml` has it.
const NAME: &str = "Trove.Menu";
const PUBLISHER: &str = "CN=Trove, OID.2.25.311729368913984317654407730594956997722=1";

const ENTRY: &str = r"Software\Classes\*\shell\Trove.Versions";
/// Where `trove-menu.dll` reads which folders are Trove's.
const OURS: &str = r"Software\Trove";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
fn reg(r: u32) -> io::Result<()> {
    if r == 0 { Ok(()) } else { Err(io::Error::from_raw_os_error(r as i32)) }
}
fn write(key: &str, name: &str, kind: u32, v: &str) -> io::Result<()> {
    let (key, name, v) = (wide(key), wide(name), wide(v));
    let (data, bytes) = (v.as_ptr().cast(), (v.len() * 2) as u32);
    reg(unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), kind, data, bytes) })
}
fn remove(key: &str) -> io::Result<()> {
    match unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide(key).as_ptr()) } {
        ERROR_FILE_NOT_FOUND => Ok(()),
        r => reg(r),
    }
}

/// Shows the entry for the files in these directories, and nowhere else. `app` is the window's program.
pub fn show(app: &Path, folders: &[String]) -> io::Result<()> {
    if folders.is_empty() {
        return hide();
    }
    let ends: Vec<String> = folders.iter().map(|f| format!("{}\\", f.trim_end_matches('\\'))).collect();
    write(OURS, "Folders", REG_MULTI_SZ, &ends.iter().map(|f| format!("{f}\0")).collect::<String>())?;
    // Windows shows entries of packages under "Show more options" too, and one is enough.
    if first() == Some(true) {
        return remove(ENTRY);
    }
    let (app, when) = (app.display(), ends.iter().map(|f| format!("System.ItemPathDisplay:~<\"{f}\"")));
    write(ENTRY, "MUIVerb", REG_SZ, "Older versions")?;
    write(ENTRY, "Icon", REG_SZ, &format!("\"{app}\",0"))?;
    write(ENTRY, "MultiSelectModel", REG_SZ, "Single")?;
    write(ENTRY, "AppliesTo", REG_SZ, &when.collect::<Vec<_>>().join(" OR "))?;
    write(&format!(r"{ENTRY}\command"), "", REG_SZ, &format!("\"{app}\" --versions \"%1\""))
}
pub fn hide() -> io::Result<()> {
    remove(OURS)?;
    remove(ENTRY)
}

fn package() -> windows::core::Result<Option<HSTRING>> {
    let (name, publisher) = (HSTRING::from(NAME), HSTRING::from(PUBLISHER));
    let all = PackageManager::new()?.FindPackagesByUserSecurityIdNamePublisher(
        &HSTRING::new(),
        &name,
        &publisher,
    )?;
    all.into_iter().next().map(|p| p.Id()?.FullName()).transpose()
}

/// Whether the entry is in the first menu. `None` if this Windows has only one menu, or no package was installed
/// with Trove.
pub fn first() -> Option<bool> {
    let file = std::env::current_exe().ok()?.with_file_name("trove-menu.msix");
    (windows_version::OsVersion::current().build >= 22000 && file.exists())
        .then(|| package().is_ok_and(|p| p.is_some()))
}

/// Puts the entry into the first menu. Only an administrator's process may do that.
pub fn put_first() -> Result<()> {
    let dir = std::env::current_exe()?;
    let dir = dir.parent().ok_or("Trove is nowhere")?;
    let address = |p: &Path| -> Result<Uri> {
        let a = format!(
            "file:///{}",
            p.display().to_string().replace('\\', "/").replace('%', "%25").replace('#', "%23")
        );
        Ok(Uri::CreateUri(&HSTRING::from(a))?)
    };
    let o = AddPackageOptions::new()?;
    o.SetExternalLocationUri(&address(dir)?)?;
    o.SetAllowUnsigned(true)?;
    let done =
        PackageManager::new()?.AddPackageByUriAsync(&address(&dir.join("trove-menu.msix"))?, &o)?.join()?;
    done.ExtendedErrorCode()?.ok().map_err(|e| {
        let why = done.ErrorText().unwrap_or_default();
        format!("Windows did not take it: {why} ({e})").into()
    })
}

/// Takes it out again. The user's own process may do that.
pub fn put_back() -> Result<()> {
    if let Some(p) = package()? {
        PackageManager::new()?.RemovePackageWithOptionsAsync(&p, RemovalOptions::None)?.join()?;
    }
    Ok(())
}
