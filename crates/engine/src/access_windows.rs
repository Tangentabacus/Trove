//! Who may use the files of a shared folder on Windows (docs/client.md §3).
//!
//! Windows gives a file that was moved the permissions of the place it came from, so what somebody moves
//! out of their own folders into a shared one would stay closed to everybody else. This puts the shared
//! folder's own permissions on everything that is seen there.
//!
//! The service that does this runs under an account with few rights. The one privilege that it needs for a
//! file it may not open is on only while it changes the permissions of that file, and never to read it.

use crate::realfs::RealFs;
use std::{
    ffi::c_void,
    fs::File,
    io,
    mem::zeroed,
    os::windows::io::AsRawHandle,
    ptr::{null, null_mut},
    slice,
    sync::atomic::{AtomicBool, Ordering},
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_NOT_ALL_ASSIGNED, GetLastError, HANDLE, LUID, LocalFree},
    Security::{
        ACE_HEADER, ACL, AdjustTokenPrivileges,
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
            SDDL_REVISION_1, SE_FILE_OBJECT,
        },
        DACL_SECURITY_INFORMATION, GetAce, GetSecurityDescriptorControl, GetSecurityDescriptorDacl,
        GetTokenInformation, ImpersonateSelf, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
        OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, RevertToSelf,
        SE_DACL_AUTO_INHERIT_REQ, SE_DACL_AUTO_INHERITED, SE_DACL_PROTECTED, SE_PRIVILEGE_ENABLED,
        SecurityImpersonation, SetKernelObjectSecurity, SetSecurityDescriptorControl,
        TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY, TOKEN_USER, TokenUser,
        UNPROTECTED_DACL_SECURITY_INFORMATION,
    },
    Storage::FileSystem as win,
    System::Threading::{GetCurrentProcess, GetCurrentThread, OpenProcessToken, OpenThreadToken},
};

fn ok(r: i32) -> io::Result<()> {
    if r == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// The account that this program runs as, the way Windows writes it.
pub fn account() -> io::Result<String> {
    unsafe {
        let mut token = null_mut();
        ok(OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token))?;
        let (mut buf, mut n) = ([0u64; 32], 0);
        let size = size_of_val(&buf) as u32;
        let got = ok(GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), size, &mut n));
        CloseHandle(token);
        got?;
        let mut text = null_mut();
        ok(ConvertSidToStringSidW((*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid, &mut text))?;
        let len = (0..).take_while(|i| *text.add(*i) != 0).count();
        let s = String::from_utf16_lossy(slice::from_raw_parts(text, len));
        LocalFree(text.cast());
        Ok(s)
    }
}

/// An access list as Windows takes it.
pub struct Access(*mut c_void);
// It is never changed after it was made.
unsafe impl Send for Access {}
unsafe impl Sync for Access {}
impl Drop for Access {
    fn drop(&mut self) {
        unsafe { LocalFree(self.0) };
    }
}

impl Access {
    /// From Windows' own notation for access lists.
    pub fn parse(sddl: &str) -> io::Result<Access> {
        let (text, mut sd) = (wide(sddl), null_mut());
        ok(unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                text.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                null_mut(),
            )
        })?;
        Ok(Access(sd))
    }
    /// Makes the owner that the text names the owner of this item.
    pub fn own(&self, f: &File) -> io::Result<()> {
        ok(unsafe {
            SetKernelObjectSecurity(f.as_raw_handle() as HANDLE, OWNER_SECURITY_INFORMATION, self.0)
        })
    }
    /// The owner and list that an item has now, and whether the list is cut off from the directory above.
    pub fn of(f: &File) -> io::Result<(Access, bool)> {
        unsafe {
            let mut sd = null_mut();
            let r = GetSecurityInfo(
                f.as_raw_handle() as HANDLE,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
                &mut sd,
            );
            if r != 0 {
                return Err(io::Error::from_raw_os_error(r as i32));
            }
            let a = Access(sd);
            let (mut control, mut revision) = (0, 0);
            ok(GetSecurityDescriptorControl(sd, &mut control, &mut revision))?;
            // Without being asked to, Windows does not put back that entries came from above.
            if control & SE_DACL_AUTO_INHERITED != 0 {
                ok(SetSecurityDescriptorControl(sd, SE_DACL_AUTO_INHERIT_REQ, SE_DACL_AUTO_INHERIT_REQ))?;
            }
            Ok((a, control & SE_DACL_PROTECTED != 0))
        }
    }
    fn list(&self) -> *const ACL {
        let (mut there, mut acl, mut by_default) = (0, null_mut(), 0);
        unsafe { GetSecurityDescriptorDacl(self.0, &mut there, &mut acl, &mut by_default) };
        acl
    }
    /// Whether the file has exactly this list.
    fn is_on(&self, f: &File) -> io::Result<bool> {
        unsafe {
            let (mut acl, mut sd): (*mut ACL, *mut c_void) = (null_mut(), null_mut());
            let r = GetSecurityInfo(
                f.as_raw_handle() as HANDLE,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &mut acl,
                null_mut(),
                &mut sd,
            );
            if r != 0 {
                return Err(io::Error::from_raw_os_error(r as i32));
            }
            let same = entries(acl) == entries(self.list());
            LocalFree(sd);
            Ok(same)
        }
    }
    /// Gives the list to this one item, and to nothing in it. `protected` cuts it off from the directory
    /// above.
    pub fn put(&self, f: &File, protected: bool) -> io::Result<()> {
        let how = if protected {
            PROTECTED_DACL_SECURITY_INFORMATION
        } else {
            UNPROTECTED_DACL_SECURITY_INFORMATION
        };
        ok(unsafe {
            SetKernelObjectSecurity(f.as_raw_handle() as HANDLE, DACL_SECURITY_INFORMATION | how, self.0)
        })
    }
}

/// The entries of an access list as bytes. No list at all, which lets everybody do anything, is `None`.
unsafe fn entries(acl: *const ACL) -> Option<Vec<Vec<u8>>> {
    if acl.is_null() {
        return None;
    }
    unsafe {
        let one = |n: u16| {
            let mut p = null_mut();
            if GetAce(acl, u32::from(n), &mut p) == 0 {
                return vec![];
            }
            let len = (*p.cast::<ACE_HEADER>()).AceSize as usize;
            slice::from_raw_parts(p.cast::<u8>(), len).to_vec()
        };
        Some((0..(*acl).AceCount).map(one).collect())
    }
}

/// Lets this thread change permissions of files that it may not open, until this is dropped.
pub struct Restoring;
impl Restoring {
    pub fn begin() -> io::Result<Restoring> {
        unsafe {
            ok(ImpersonateSelf(SecurityImpersonation))?;
            // From here on, dropping it takes the thread back to what it was.
            let r = Restoring;
            let mut token = null_mut();
            ok(OpenThreadToken(GetCurrentThread(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, 1, &mut token))?;
            let done = (|| {
                let mut luid: LUID = zeroed();
                ok(LookupPrivilegeValueW(null(), wide("SeRestorePrivilege").as_ptr(), &mut luid))?;
                let on = TOKEN_PRIVILEGES {
                    PrivilegeCount: 1,
                    Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: SE_PRIVILEGE_ENABLED }],
                };
                ok(AdjustTokenPrivileges(token, 0, &on, 0, null_mut(), null_mut()))?;
                // It says that it worked even if the account does not have the privilege.
                if GetLastError() == ERROR_NOT_ALL_ASSIGNED {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                Ok(())
            })();
            CloseHandle(token);
            done.map(|()| r)
        }
    }
}
impl Drop for Restoring {
    fn drop(&mut self) {
        // Going on with another identity than one thinks is worse than ending.
        if unsafe { RevertToSelf() } == 0 {
            std::process::abort();
        }
    }
}

/// The permissions in a shared folder.
pub struct Sharing {
    file: Access,
    dir: Access,
}

const CHANGE: &str = "0x1301bf";
const CHANGE_BUT_NOT_DELETE: &str = "0x1201bf";
const LOOK: &str = "0x1200a9";

/// The service itself, Windows and the administrators of this computer.
fn keepers(me: &str, flags: &str) -> String {
    [me, "SY", "BA"].map(|who| format!("(A;{flags};FA;;;{who})")).concat()
}

impl RealFs {
    /// Makes this a folder for everybody who uses this computer. If `change` is not set, only the server
    /// changes it. Disks that know no permissions, such as most USB sticks, are open to everybody anyway.
    pub fn share(&mut self, change: bool) -> io::Result<()> {
        let mut flags = 0;
        ok(unsafe {
            win::GetVolumeInformationByHandleW(
                self.dir.as_raw_handle() as HANDLE,
                null_mut(),
                0,
                null_mut(),
                null_mut(),
                &mut flags,
                null_mut(),
                0,
            )
        })?;
        const PERSISTENT_ACLS: u32 = 8;
        if flags & PERSISTENT_ACLS == 0 {
            return Ok(());
        }
        let me = account()?;
        let users = if change { CHANGE } else { LOOK };
        let s = Sharing {
            file: Access::parse(&format!("D:ARAI{}(A;ID;{users};;;BU)", keepers(&me, "ID")))?,
            dir: Access::parse(&format!("D:ARAI{}(A;OICIID;{users};;;BU)", keepers(&me, "OICIID")))?,
        };
        let all = keepers(&me, "OICI");
        // Nobody else can take the folder itself away, or look into Trove's own directory. What is made
        // in staging has the permissions of its later place already.
        let here = if change { CHANGE_BUT_NOT_DELETE } else { LOOK };
        let inside = format!("(A;OICIIO;{users};;;BU)");
        Access::parse(&format!("D:P{all}(A;;{here};;;BU){inside}"))?.put(&self.changeable("")?, true)?;
        for dir in [".trove", crate::fs::STAGING] {
            if let Err(e) = crate::fs::Fs::mkdir(self, dir)
                && e.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(e);
            }
        }
        Access::parse(&format!("D:P{all}"))?.put(&self.changeable(".trove")?, true)?;
        Access::parse(&format!("D:P{all}{inside}"))?.put(&self.changeable(crate::fs::STAGING)?, true)?;
        self.sharing = Some(s);
        Ok(())
    }

    fn changeable(&self, path: &str) -> io::Result<File> {
        let open = || self.item_as_is(path, win::WRITE_DAC | win::READ_CONTROL);
        open().or_else(|_| {
            let _on = Restoring::begin()?;
            open()
        })
    }

    /// Opens an item up to everybody, if it is not yet. Returns whether that changed anything.
    pub(crate) fn open_up(&self, path: &str) -> io::Result<bool> {
        let Some(s) = &self.sharing else { return Ok(false) };
        // Trove's own directory has permissions of its own.
        if path.is_empty() || path.split('/').next().is_some_and(|d| d.eq_ignore_ascii_case(".trove")) {
            return Ok(false);
        }
        let f = self.changeable(path)?;
        let mut i: win::BY_HANDLE_FILE_INFORMATION = unsafe { zeroed() };
        ok(unsafe { win::GetFileInformationByHandle(f.as_raw_handle() as HANDLE, &mut i) })?;
        let dir = i.dwFileAttributes & win::FILE_ATTRIBUTE_DIRECTORY != 0;
        // A file with a second name may be anybody's, such as a part of Windows that somebody linked here
        // to have it opened up. The other name cannot be hidden from this count.
        if !dir && i.nNumberOfLinks != 1 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "The file is also linked from another place, so Trove leaves its permissions alone",
            ));
        }
        // A link itself is never synced, and is nobody's business.
        if self.is_link(&f)? {
            return Ok(false);
        }
        let want = if dir { &s.dir } else { &s.file };
        if want.is_on(&f).unwrap_or(false) {
            return Ok(false);
        }
        want.put(&f, false)?;
        Ok(true)
    }

    /// The same for an item that is open already, if that shows that it is needed.
    pub(crate) fn see_to(&self, f: &File, path: &str, dir: bool) {
        if let Some(s) = &self.sharing
            && !(if dir { &s.dir } else { &s.file }).is_on(f).unwrap_or(true)
        {
            // Whoever put it there may still use it. The next look tries again.
            let _ = self.open_up(path);
        }
    }

    /// Goes through everything, after what people may do here has changed.
    pub fn open_up_all(&self, stop: &AtomicBool) -> io::Result<()> {
        let mut todo = vec![String::new()];
        while let Some(dir) = todo.pop() {
            // What cannot be listed or opened is left, and shows up as a problem when it matters.
            for l in crate::fs::Fs::list(self, &dir).unwrap_or_default() {
                if stop.load(Ordering::Relaxed) {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                let (Ok(name), Ok(m)) = (l.name, l.meta) else { continue };
                let path = crate::fs::join(&dir, &name);
                let _ = self.open_up(&path);
                if m.kind == crate::fs::FileKind::Dir && path != ".trove" {
                    todo.push(path);
                }
            }
        }
        Ok(())
    }
}
