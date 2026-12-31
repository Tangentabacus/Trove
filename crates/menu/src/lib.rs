//! "Older versions" in the first right-click menu of Windows 11 (docs/client.md §7).
//!
//! That menu only takes entries of packages, made by a library like this one. It runs in a process of its own
//! that Windows starts, so it cannot disturb File Explorer. It does as little as possible: it shows the entry
//! for files in Trove's folders, and starts `Trove.exe`, which does the rest. Everywhere else the entry is a
//! few values in the registry (`trove_client::menu`).
#![cfg(windows)]

use std::{ffi::c_void, os::windows::ffi::OsStringExt, path::PathBuf};
use windows::{
    Win32::{
        Foundation::{
            CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, CloseHandle, E_FAIL, E_NOTIMPL, E_POINTER,
            ERROR_SUCCESS, HMODULE, S_FALSE,
        },
        System::{
            Com::{CoTaskMemFree, IBindCtx, IClassFactory, IClassFactory_Impl},
            LibraryLoader::{
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                GetModuleFileNameW, GetModuleHandleExW,
            },
            Registry::{HKEY_CURRENT_USER, RRF_RT_REG_MULTI_SZ, RegGetValueW},
            Threading::{
                CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
                InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
                PROC_THREAD_ATTRIBUTE_DESKTOP_APP_POLICY, PROCESS_INFORMATION, STARTUPINFOEXW, STARTUPINFOW,
                UpdateProcThreadAttribute,
            },
        },
        UI::Shell::{
            ECF_DEFAULT, ECS_ENABLED, ECS_HIDDEN, IEnumExplorerCommand, IExplorerCommand,
            IExplorerCommand_Impl, IShellItemArray, SHStrDupW, SIGDN_FILESYSPATH,
        },
    },
    core::{BOOL, GUID, HRESULT, HSTRING, IUnknown, Interface, PCWSTR, PWSTR, Ref, Result, implement, w},
};

/// The same as in `deploy/windows/menu.xml`.
const ENTRY: GUID = GUID::from_u128(0x3d1c7a52_9e0b_4f6d_8a41_c25be7f09d13);

/// Trove.exe is beside this library.
fn app() -> Result<PathBuf> {
    let mut me = HMODULE::default();
    let here = app as *const () as *const u16;
    let how = GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT;
    let mut name = [0; 1024];
    let n = unsafe {
        GetModuleHandleExW(how, PCWSTR(here), &mut me)?;
        GetModuleFileNameW(Some(me), &mut name) as usize
    };
    if n == 0 || n == name.len() {
        return Err(E_FAIL.into());
    }
    Ok(PathBuf::from(std::ffi::OsString::from_wide(&name[..n])).with_file_name("Trove.exe"))
}

/// The one file that is selected, if it is one.
fn chosen(items: Ref<IShellItemArray>) -> Result<String> {
    let items = items.ok()?;
    unsafe {
        if items.GetCount()? != 1 {
            return Err(E_FAIL.into());
        }
        let name = items.GetItemAt(0)?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let text = name.to_string();
        CoTaskMemFree(Some(name.0.cast()));
        text.map_err(|_| E_FAIL.into())
    }
}

/// Trove's folders on this computer, each with a backslash at its end. The window's program writes them down.
fn folders() -> Vec<String> {
    let (key, name) = (w!("Software\\Trove"), w!("Folders"));
    let mut buf = vec![0u16; 32 * 1024];
    let mut size = (buf.len() * 2) as u32;
    let to = Some(buf.as_mut_ptr().cast());
    let r =
        unsafe { RegGetValueW(HKEY_CURRENT_USER, key, name, RRF_RT_REG_MULTI_SZ, None, to, Some(&mut size)) };
    if r != ERROR_SUCCESS {
        return vec![];
    }
    buf.truncate(size as usize / 2);
    let all = buf.split(|c| *c == 0).filter(|s| !s.is_empty());
    all.map(|s| String::from_utf16_lossy(s).to_lowercase()).collect()
}

fn start(path: &str) -> Result<()> {
    let app = app()?;
    // A path cannot contain a quotation mark, and a file's does not end with a backslash.
    let line = format!("\"{}\" --versions \"{path}\"", app.display());
    let mut line: Vec<u16> = line.encode_utf16().chain([0]).collect();
    // This process belongs to the package. Trove itself does not, and must not run as a part of it.
    let break_away = 4u32; // PROCESS_CREATION_DESKTOP_APP_BREAKAWAY_OVERRIDE
    unsafe {
        let mut size = 0;
        let _ = InitializeProcThreadAttributeList(None, 1, None, &mut size);
        let mut room = vec![0u64; size.div_ceil(8)];
        let list = LPPROC_THREAD_ATTRIBUTE_LIST(room.as_mut_ptr().cast());
        InitializeProcThreadAttributeList(Some(list), 1, None, &mut size)?;
        let what = PROC_THREAD_ATTRIBUTE_DESKTOP_APP_POLICY as usize;
        let value = Some((&raw const break_away).cast::<c_void>());
        let made = UpdateProcThreadAttribute(list, 0, what, value, 4, None, None).and_then(|()| {
            let mut s = STARTUPINFOEXW { lpAttributeList: list, ..Default::default() };
            s.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
            let mut p = PROCESS_INFORMATION::default();
            let info = (&raw const s).cast::<STARTUPINFOW>();
            let app = HSTRING::from(app.as_os_str());
            let line = Some(PWSTR(line.as_mut_ptr()));
            CreateProcessW(
                &app,
                line,
                None,
                None,
                false,
                EXTENDED_STARTUPINFO_PRESENT,
                None,
                None,
                info,
                &mut p,
            )?;
            let _ = CloseHandle(p.hThread);
            CloseHandle(p.hProcess)
        });
        DeleteProcThreadAttributeList(list);
        made
    }
}

#[implement(IExplorerCommand)]
struct Entry;

impl IExplorerCommand_Impl for Entry_Impl {
    fn GetTitle(&self, _: Ref<IShellItemArray>) -> Result<PWSTR> {
        unsafe { SHStrDupW(w!("Older versions")) }
    }
    fn GetIcon(&self, _: Ref<IShellItemArray>) -> Result<PWSTR> {
        unsafe { SHStrDupW(&HSTRING::from(format!("{},0", app()?.display()))) }
    }
    fn GetToolTip(&self, _: Ref<IShellItemArray>) -> Result<PWSTR> {
        Err(E_NOTIMPL.into())
    }
    fn GetCanonicalName(&self) -> Result<GUID> {
        Ok(ENTRY)
    }
    fn GetState(&self, items: Ref<IShellItemArray>, _: BOOL) -> Result<u32> {
        let here = chosen(items).is_ok_and(|p| {
            let p = p.to_lowercase();
            folders().iter().any(|f| p.starts_with(f))
        });
        Ok(if here { ECS_ENABLED.0 } else { ECS_HIDDEN.0 } as u32)
    }
    fn Invoke(&self, items: Ref<IShellItemArray>, _: Ref<IBindCtx>) -> Result<()> {
        start(&chosen(items)?)
    }
    fn GetFlags(&self) -> Result<u32> {
        Ok(ECF_DEFAULT.0 as u32)
    }
    fn EnumSubCommands(&self) -> Result<IEnumExplorerCommand> {
        Err(E_NOTIMPL.into())
    }
}

#[implement(IClassFactory)]
struct Factory;

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(&self, outer: Ref<IUnknown>, iid: *const GUID, out: *mut *mut c_void) -> Result<()> {
        if out.is_null() || iid.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe { *out = std::ptr::null_mut() };
        if outer.is_some() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        let entry: IExplorerCommand = Entry.into();
        unsafe { entry.query(iid, out).ok() }
    }
    fn LockServer(&self, _: BOOL) -> Result<()> {
        Ok(())
    }
}

#[unsafe(no_mangle)]
extern "system" fn DllGetClassObject(class: *const GUID, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    if class.is_null() || iid.is_null() || out.is_null() {
        return E_POINTER;
    }
    unsafe {
        *out = std::ptr::null_mut();
        if *class != ENTRY {
            return CLASS_E_CLASSNOTAVAILABLE;
        }
        let factory: IClassFactory = Factory.into();
        factory.query(iid, out)
    }
}

/// Windows ends the whole process when nobody needs it any more.
#[unsafe(no_mangle)]
extern "system" fn DllCanUnloadNow() -> HRESULT {
    S_FALSE
}
