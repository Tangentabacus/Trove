//! What Windows does for on-demand folders (docs/client.md §7): the registration that gives a folder its
//! status icons and its place in File Explorer's sidebar, and the calls when somebody opens a file whose
//! data is not here.

use crate::Result;
use bytes::Bytes;
use trove_core::hash::{Content, Hash};

/// Where the data of files comes from.
pub trait Source: Send + Sync {
    /// Size and blocks of a content. `None` if it is unknown.
    fn content(&self, h: &Hash) -> Option<Content>;
    /// Reads a content from `start` up to `end`, in pieces as they arrive.
    fn read(&self, h: &Hash, start: u64, end: u64, each: &mut dyn FnMut(Bytes) -> Result<()>) -> Read;
    /// About to put this many bytes on the disk.
    fn make_room(&self, _bytes: u64) {}
    fn log(&self, what: &str);
}

/// How reading went.
#[derive(Debug, PartialEq, Eq)]
pub enum Read {
    Done,
    /// `each` did not want any more.
    Stopped,
    /// It may work in a moment.
    Broken,
    /// There is no connection.
    Offline,
    /// The server does not have it.
    Gone,
}

#[cfg(windows)]
pub use windows_side::{Root, attach, detach, detach_others, registered, windows_frees};

#[cfg(not(windows))]
mod other {
    use super::*;
    use std::{io, path::Path, sync::Arc};

    /// A folder that is connected, until this is dropped.
    pub struct Root;

    pub fn registered(_: &Path) -> bool {
        false
    }
    pub fn windows_frees(_: &Path) -> Option<bool> {
        None
    }
    pub fn attach(_: &Path, _: &str, _: &str, _: bool, _: bool, _: Arc<dyn Source>) -> io::Result<Root> {
        Err(io::ErrorKind::Unsupported.into())
    }
    pub fn detach(_: &Path, _: &str) -> io::Result<()> {
        Ok(())
    }
    pub fn detach_others(_: &[String]) {}
}
#[cfg(not(windows))]
pub use other::{Root, attach, detach, detach_others, registered, windows_frees};

#[cfg(windows)]
mod windows_side {
    use super::*;
    use crate::{VERSION, lock};
    use std::{
        ffi::c_void,
        io,
        mem::{offset_of, size_of, zeroed},
        os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
        path::{Path, PathBuf},
        ptr::{null, null_mut},
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };
    use trove_core::hash::{BLOCK_SIZE, block_hash, block_len};
    use trove_engine::realfs::{hr, identity};
    use windows::{
        Security::Cryptography::CryptographicBuffer,
        Storage::{IStorageItem, Provider as wp, StorageFolder},
        core::{HSTRING, Interface},
    };
    use windows_sys::Win32::{
        Foundation::{
            CloseHandle, LocalFree, NTSTATUS, STATUS_CLOUD_FILE_NETWORK_UNAVAILABLE,
            STATUS_CLOUD_FILE_UNSUCCESSFUL,
        },
        Security::{
            Authorization::ConvertSidToStringSidW, GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser,
        },
        Storage::{CloudFilters as cf, FileSystem as win},
        System::Threading::{GetCurrentProcess, OpenProcessToken},
        UI::Shell::{SHCNE_UPDATEDIR, SHCNE_UPDATEITEM, SHCNF_FLUSH, SHCNF_PATHW, SHChangeNotify},
    };

    /// Tells Trove's folders from those of other programs.
    const PROVIDER: &str = "Trove";
    const PROVIDER_ID: u128 = 0x7f2b9c14_5a63_4d0e_9b1f_3c8e60d7a251;
    /// How long somebody who opened a file waits while nothing arrives. Windows gives up after a minute.
    const PATIENCE: Duration = Duration::from_secs(40);

    fn wide(p: &Path) -> Vec<u16> {
        p.as_os_str().encode_wide().chain([0]).collect()
    }

    /// Whether Windows knows this very directory as an on-demand folder.
    pub fn registered(dir: &Path) -> bool {
        let Ok((_, id)) = identity(dir) else { return false };
        let p = wide(dir);
        unsafe {
            let mut i: cf::CF_SYNC_ROOT_BASIC_INFO = zeroed();
            let size = size_of::<cf::CF_SYNC_ROOT_BASIC_INFO>() as u32;
            let what = cf::CF_SYNC_ROOT_INFO_BASIC;
            cf::CfGetSyncRootInfoByPath(p.as_ptr(), what, (&raw mut i).cast(), size, null_mut()) >= 0
                && i.SyncRootFileId as u64 == id
        }
    }

    /// Whether Windows may free files of this on-demand folder by itself, as Storage Sense does.
    pub fn windows_frees(dir: &Path) -> Option<bool> {
        let p = wide(dir);
        // What Trove calls the folder comes after the structure, and has to fit too.
        let mut buf = [0u64; 512];
        let what = cf::CF_SYNC_ROOT_INFO_STANDARD;
        let size = size_of_val(&buf) as u32;
        let r = unsafe {
            cf::CfGetSyncRootInfoByPath(p.as_ptr(), what, buf.as_mut_ptr().cast(), size, null_mut())
        };
        let i = unsafe { &*buf.as_ptr().cast::<cf::CF_SYNC_ROOT_STANDARD_INFO>() };
        (r >= 0).then_some(
            i.HydrationPolicy.Modifier & cf::CF_HYDRATION_POLICY_MODIFIER_AUTO_DEHYDRATION_ALLOWED != 0,
        )
    }

    /// Who is signed in, as Windows writes it.
    fn user_sid() -> io::Result<String> {
        let ok = |r: i32| if r == 0 { Err(io::Error::last_os_error()) } else { Ok(()) };
        unsafe {
            let mut token = null_mut();
            ok(OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token))?;
            let mut buf = [0u64; 32];
            let mut n = 0;
            let got = ok(GetTokenInformation(
                token,
                TokenUser,
                buf.as_mut_ptr().cast(),
                size_of_val(&buf) as u32,
                &mut n,
            ));
            CloseHandle(token);
            got?;
            let mut text = null_mut();
            ok(ConvertSidToStringSidW((*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid, &mut text))?;
            let len = (0..).take_while(|i| *text.add(*i) != 0).count();
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
            LocalFree(text.cast());
            Ok(s)
        }
    }

    fn root_id(folder: &str) -> io::Result<HSTRING> {
        Ok(format!("{PROVIDER}!{}!{folder}", user_sid()?).into())
    }

    /// The window's program has the icon.
    fn icon() -> HSTRING {
        let me = std::env::current_exe().unwrap_or_default();
        // The service has only a picture beside it.
        let picture = me.with_file_name("trove.ico");
        if picture.exists() {
            return picture.as_os_str().into();
        }
        let app = Some(me.with_file_name("Trove.exe")).filter(|p| p.exists());
        app.map_or_else(
            || r"%SystemRoot%\system32\imageres.dll,-3".into(),
            |p| format!("{},0", p.display()).into(),
        )
    }

    /// What Explorer calls a folder.
    fn title(name: &str) -> HSTRING {
        if name.eq_ignore_ascii_case(PROVIDER) { name.into() } else { format!("{PROVIDER} - {name}").into() }
    }

    fn register(dir: &Path, folder: &str, name: &str, frees: bool, pins: bool) -> windows::core::Result<()> {
        let id = root_id(folder)
            .map_err(|e| windows::core::Error::new(windows::Win32::Foundation::E_FAIL, e.to_string()))?;
        let (title, icon, version) = (title(name), icon(), HSTRING::from(VERSION));
        if registered(dir)
            && windows_frees(dir) == Some(frees)
            && let Ok(i) = wp::StorageProviderSyncRootManager::GetSyncRootInformationForId(&id)
            && i.DisplayNameResource().is_ok_and(|n| n == title)
            && i.IconResource().is_ok_and(|n| n == icon)
            && i.Version().is_ok_and(|n| n == version)
            && i.AllowPinning().is_ok_and(|p| p == pins)
        {
            return Ok(());
        }
        let i = wp::StorageProviderSyncRootInfo::new()?;
        i.SetId(&id)?;
        i.SetProviderId(windows::core::GUID::from_u128(PROVIDER_ID))?;
        i.SetContext(&CryptographicBuffer::CreateFromByteArray(folder.as_bytes())?)?;
        i.SetPath(&StorageFolder::GetFolderFromPathAsync(&dir.as_os_str().into())?.join()?)?;
        i.SetDisplayNameResource(&title)?;
        i.SetIconResource(&icon)?;
        i.SetVersion(&version)?;
        i.SetHydrationPolicy(wp::StorageProviderHydrationPolicy::Progressive)?;
        i.SetHydrationPolicyModifier(if frees {
            wp::StorageProviderHydrationPolicyModifier::AutoDehydrationAllowed
        } else {
            wp::StorageProviderHydrationPolicyModifier::None
        })?;
        i.SetPopulationPolicy(wp::StorageProviderPopulationPolicy::AlwaysFull)?;
        i.SetInSyncPolicy(wp::StorageProviderInSyncPolicy::PreserveInsyncForSyncEngine)?;
        i.SetHardlinkPolicy(wp::StorageProviderHardlinkPolicy::None)?;
        i.SetAllowPinning(pins)?;
        i.SetShowSiblingsAsGroup(false)?;
        wp::StorageProviderSyncRootManager::Register(&i)
    }

    /// The same without Explorer's part, for systems where that does not work.
    fn register_plainly(dir: &Path, folder: &str, frees: bool) -> io::Result<()> {
        let z = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
        let (name, version, p) = (z(PROVIDER), z(VERSION), wide(dir));
        unsafe {
            let mut r: cf::CF_SYNC_REGISTRATION = zeroed();
            r.StructSize = size_of::<cf::CF_SYNC_REGISTRATION>() as u32;
            (r.ProviderName, r.ProviderVersion) = (name.as_ptr(), version.as_ptr());
            r.SyncRootIdentity = folder.as_ptr().cast();
            r.SyncRootIdentityLength = folder.len() as u32;
            r.ProviderId = windows_sys::core::GUID::from_u128(PROVIDER_ID);
            let mut s: cf::CF_SYNC_POLICIES = zeroed();
            s.StructSize = size_of::<cf::CF_SYNC_POLICIES>() as u32;
            s.Hydration.Primary = cf::CF_HYDRATION_POLICY_PROGRESSIVE;
            s.Hydration.Modifier = if frees {
                cf::CF_HYDRATION_POLICY_MODIFIER_AUTO_DEHYDRATION_ALLOWED
            } else {
                cf::CF_HYDRATION_POLICY_MODIFIER_NONE
            };
            s.Population.Primary = cf::CF_POPULATION_POLICY_ALWAYS_FULL;
            s.InSync = cf::CF_INSYNC_POLICY_PRESERVE_INSYNC_FOR_SYNC_ENGINE;
            let flags = cf::CF_REGISTER_FLAG_UPDATE
                | cf::CF_REGISTER_FLAG_DISABLE_ON_DEMAND_POPULATION_ON_ROOT
                | cf::CF_REGISTER_FLAG_MARK_IN_SYNC_ON_ROOT;
            hr(cf::CfRegisterSyncRoot(p.as_ptr(), &r, &s, flags)).or_else(|_| {
                hr(cf::CfRegisterSyncRoot(p.as_ptr(), &r, &s, flags & !cf::CF_REGISTER_FLAG_UPDATE))
            })
        }
    }

    /// Whom the calls from Windows are for. It is never freed, because a call may be on its way at any time.
    struct Desk(Mutex<Option<Arc<dyn Source>>>);

    /// A folder that is connected, until this is dropped.
    pub struct Root {
        key: cf::CF_CONNECTION_KEY,
        desk: &'static Desk,
        _watch: crate::explorer::Watch,
    }

    impl Drop for Root {
        fn drop(&mut self) {
            *lock(&self.desk.0) = None;
            unsafe { cf::CfDisconnectSyncRoot(self.key) };
        }
    }

    /// Makes a directory an on-demand folder, if it is not one yet, and answers for it from now on. `frees`
    /// is whether Windows may free files by itself. `pins` is whether Explorer offers to keep files here.
    pub fn attach(
        dir: &Path,
        folder: &str,
        name: &str,
        frees: bool,
        pins: bool,
        source: Arc<dyn Source>,
    ) -> io::Result<Root> {
        if let Err(e) = register(dir, folder, name, frees, pins) {
            source.log(&format!("File Explorer does not take the folder: {e}"));
            if !registered(dir) {
                register_plainly(dir, folder, frees)?;
            } else if windows_frees(dir) != Some(frees)
                && let Err(e) = register_plainly(dir, folder, frees)
            {
                source.log(&format!("Windows does not hear whether it may free files: {e}"));
            }
        }
        in_sync(dir);
        tell_explorer(dir);
        let desk: &'static Desk = Box::leak(Box::new(Desk(Mutex::new(Some(source)))));
        let calls = [
            cf::CF_CALLBACK_REGISTRATION {
                Type: cf::CF_CALLBACK_TYPE_FETCH_DATA,
                Callback: Some(fetch_data),
            },
            cf::CF_CALLBACK_REGISTRATION { Type: cf::CF_CALLBACK_TYPE_NONE, Callback: None },
        ];
        let (p, mut key) = (wide(dir), 0);
        // Reading a file in here must never start a download by accident.
        let flags = cf::CF_CONNECT_FLAG_BLOCK_SELF_IMPLICIT_HYDRATION;
        let ctx = std::ptr::from_ref(desk).cast();
        hr(unsafe { cf::CfConnectSyncRoot(p.as_ptr(), calls.as_ptr(), ctx, flags, &mut key) })?;
        Ok(Root { key, desk, _watch: crate::explorer::Watch::new(dir) })
    }

    /// Explorer remembers which folders have a Status column. Without this, a new one can lack
    /// it until Explorer is started again. The rest is up to `explorer`.
    fn tell_explorer(dir: &Path) {
        let p = wide(dir);
        for what in [SHCNE_UPDATEDIR, SHCNE_UPDATEITEM] {
            unsafe { SHChangeNotify(what as i32, SHCNF_PATHW | SHCNF_FLUSH, p.as_ptr().cast(), null()) };
        }
    }

    /// The icon of the folder itself. Nothing depends on it.
    fn in_sync(dir: &Path) {
        let f = std::fs::OpenOptions::new()
            .access_mode(win::FILE_READ_ATTRIBUTES | win::FILE_WRITE_ATTRIBUTES | win::WRITE_DAC)
            .custom_flags(win::FILE_FLAG_BACKUP_SEMANTICS)
            .open(dir);
        if let Ok(f) = f {
            let (yes, none) = (cf::CF_IN_SYNC_STATE_IN_SYNC, cf::CF_SET_IN_SYNC_FLAG_NONE);
            unsafe { cf::CfSetInSyncState(f.as_raw_handle() as _, yes, none, null_mut()) };
        }
    }

    /// Makes it an ordinary directory again. Files whose data is not here go, and the rest stays.
    pub fn detach(dir: &Path, folder: &str) -> io::Result<()> {
        if let Ok(id) = root_id(folder) {
            let _ = wp::StorageProviderSyncRootManager::Unregister(&id);
        }
        if registered(dir) {
            let p = wide(dir);
            hr(unsafe { cf::CfUnregisterSyncRoot(p.as_ptr()) })?;
        }
        tell_explorer(dir);
        Ok(())
    }

    /// The same for every folder of this user that is not in the list.
    pub fn detach_others(keep: &[String]) {
        let (Ok(mine), Ok(all)) = (root_id(""), wp::StorageProviderSyncRootManager::GetCurrentSyncRoots())
        else {
            return;
        };
        for i in all {
            let (Ok(id), Ok(path)) = (i.Id(), i.Path().and_then(|p| p.cast::<IStorageItem>()?.Path())) else {
                continue;
            };
            let id = id.to_string_lossy();
            if let Some(folder) = id.strip_prefix(&mine.to_string_lossy())
                && !keep.iter().any(|k| k == folder)
            {
                let _ = detach(Path::new(&path.to_os_string()), folder);
            }
        }
    }

    /// Somebody reads a part of a file that is not here.
    struct Request {
        key: cf::CF_CONNECTION_KEY,
        transfer: i64,
        request: i64,
        hash: Option<Hash>,
        start: u64,
        len: u64,
        /// Up to where Windows would take more, now that we are at it.
        more: u64,
        path: PathBuf,
    }

    unsafe extern "system" fn fetch_data(
        info: *const cf::CF_CALLBACK_INFO,
        what: *const cf::CF_CALLBACK_PARAMETERS,
    ) {
        // Nothing may unwind into Windows.
        let _ = std::panic::catch_unwind(|| unsafe {
            let (i, d) = (&*info, (*what).Anonymous.FetchData);
            let hash = (i.FileIdentityLength == 32)
                .then(|| Hash::from_slice(std::slice::from_raw_parts(i.FileIdentity.cast::<u8>(), 32)))
                .flatten();
            let len =
                (0..).take_while(|n| !i.NormalizedPath.is_null() && *i.NormalizedPath.add(*n) != 0).count();
            let path = if len == 0 {
                String::new()
            } else {
                String::from_utf16_lossy(std::slice::from_raw_parts(i.NormalizedPath, len))
            };
            let (start, len) = (d.RequiredFileOffset as u64, d.RequiredLength as u64);
            let touches = (d.OptionalFileOffset as u64) <= start + len && d.OptionalLength > 0;
            let more = if touches { (d.OptionalFileOffset + d.OptionalLength) as u64 } else { 0 };
            let r = Request {
                key: i.ConnectionKey,
                transfer: i.TransferKey,
                request: i.RequestKey,
                hash,
                start,
                len,
                more: more.max(start + len),
                path: path.into(),
            };
            let desk = &*i.CallbackContext.cast::<Desk>();
            let source = lock(&desk.0).clone();
            // The answer may take long, and Windows has only a few threads for these calls.
            let done = std::thread::Builder::new().name("open".into()).spawn(move || {
                let served = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    source.map_or(Err(STATUS_CLOUD_FILE_NETWORK_UNAVAILABLE), |s| r.serve(&*s, desk))
                }));
                if let Err(status) = served.unwrap_or(Err(STATUS_CLOUD_FILE_UNSUCCESSFUL)) {
                    let _ = r.answer(r.start, r.len, None, status);
                }
            });
            // Without an answer, Windows gives up by itself after a minute.
            drop(done);
        });
    }

    impl Request {
        /// Downloads whole blocks, because only those can be checked.
        fn serve(&self, source: &dyn Source, desk: &Desk) -> std::result::Result<(), NTSTATUS> {
            let no = |why: &str| {
                source.log(&format!("cannot open {}: {why}", self.path.display()));
                STATUS_CLOUD_FILE_UNSUCCESSFUL
            };
            let hash = self.hash.ok_or_else(|| no("it has no mark"))?;
            let c = source.content(&hash).ok_or_else(|| no("its content is unknown"))?;
            if self.start >= c.size {
                return Err(no("that part does not exist"));
            }
            let block = BLOCK_SIZE as u64;
            let mut at = (self.start / block) as usize;
            let last = self.more.min(c.size).div_ceil(block) as usize;
            let end = (last as u64 * block).min(c.size);
            source.make_room(end - at as u64 * block);
            let (total, mut heard, mut told) = (c.size as i64, Instant::now(), Instant::now());
            loop {
                let mut buf: Vec<u8> = Vec::new();
                let mut refused = false;
                let begin = at as u64 * block;
                let how = source.read(&hash, begin, end, &mut |b| {
                    buf.extend_from_slice(&b);
                    while at < last && buf.len() >= block_len(c.size, at as u64) {
                        let n = block_len(c.size, at as u64);
                        if c.blocks.get(at) != Some(&block_hash(&buf[..n])) {
                            return Err("damaged on its way".into());
                        }
                        let from = at as u64 * block;
                        if self.answer(from, n as u64, Some(&buf[..n]), 0).is_err() {
                            // Nobody waits for it any more, or the disk is full. Windows has told them.
                            refused = true;
                            return Err("not wanted any more".into());
                        }
                        buf.drain(..n);
                        at += 1;
                        heard = Instant::now();
                    }
                    if told.elapsed() > Duration::from_secs(1) {
                        told = Instant::now();
                        let done = (at as u64 * block + buf.len() as u64).min(c.size);
                        unsafe { cf::CfReportProviderProgress(self.key, self.transfer, total, done as i64) };
                    }
                    Ok(())
                });
                if at >= last || refused {
                    return Ok(());
                }
                match how {
                    Read::Gone => return Err(no("the server does not have it any more")),
                    Read::Offline => return Err(STATUS_CLOUD_FILE_NETWORK_UNAVAILABLE),
                    _ if heard.elapsed() > PATIENCE || lock(&desk.0).is_none() => {
                        return Err(STATUS_CLOUD_FILE_NETWORK_UNAVAILABLE);
                    }
                    _ => std::thread::sleep(Duration::from_millis(500)),
                }
            }
        }

        fn answer(&self, at: u64, len: u64, data: Option<&[u8]>, status: NTSTATUS) -> io::Result<()> {
            unsafe {
                let mut i: cf::CF_OPERATION_INFO = zeroed();
                i.StructSize = size_of::<cf::CF_OPERATION_INFO>() as u32;
                i.Type = cf::CF_OPERATION_TYPE_TRANSFER_DATA;
                (i.ConnectionKey, i.TransferKey, i.RequestKey) = (self.key, self.transfer, self.request);
                let mut p: cf::CF_OPERATION_PARAMETERS = zeroed();
                p.ParamSize = (offset_of!(cf::CF_OPERATION_PARAMETERS, Anonymous)
                    + size_of::<cf::CF_OPERATION_PARAMETERS_0_0>()) as u32;
                p.Anonymous.TransferData = cf::CF_OPERATION_PARAMETERS_0_0 {
                    Flags: cf::CF_OPERATION_TRANSFER_DATA_FLAG_NONE,
                    CompletionStatus: status,
                    Buffer: data.map_or(null(), |d| d.as_ptr().cast::<c_void>()),
                    Offset: at as i64,
                    Length: len as i64,
                };
                hr(cf::CfExecute(&i, &mut p))
            }
        }
    }
}
