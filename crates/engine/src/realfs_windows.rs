//! The disk, on Windows. Every path is opened relative to the folder's own handle, and links and
//! junctions are never followed, so nothing planted in a folder can lead out of it.
//!
//! Files are opened in a way that lets other programs read, write, rename and delete them meanwhile.

use crate::fs::{FileKind, Fs, Listed, Meta, Stat, split};
use std::{
    ffi::c_void,
    fs::File,
    io,
    mem::{offset_of, size_of, zeroed},
    os::windows::{
        ffi::OsStrExt,
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::atomic::{AtomicUsize, Ordering},
};
use trove_core::hash::Content;
use windows_sys::{
    Wdk::{Foundation::OBJECT_ATTRIBUTES, Storage::FileSystem as nt},
    Win32::{
        Foundation::{
            ERROR_ACCESS_DENIED, ERROR_NO_MORE_FILES, HANDLE, LocalFree, NTSTATUS, RtlNtStatusToDosError,
            UNICODE_STRING,
        },
        Security::{
            ACL,
            Authorization::{GetSecurityInfo, SE_FILE_OBJECT, SetSecurityInfo},
            DACL_SECURITY_INFORMATION,
        },
        Storage::FileSystem as win,
    },
};

pub struct RealFs {
    root: PathBuf,
    dir: File,
    readers: AtomicUsize,
}

const SHARE: u32 = win::FILE_SHARE_READ | win::FILE_SHARE_WRITE | win::FILE_SHARE_DELETE;
const OBJ_CASE_INSENSITIVE: u32 = 0x40;
const OBJ_DONT_REPARSE: u32 = 0x1000;
const STATUS_REPARSE_POINT_ENCOUNTERED: NTSTATUS = 0xC000_050Bu32 as i32;
const STATUS_DELETE_PENDING: NTSTATUS = 0xC000_0056u32 as i32;
const STATUS_NOT_A_DIRECTORY: NTSTATUS = 0xC000_0103u32 as i32;
/// Reparse tags with this bit stand for another place, as links and junctions do.
const NAME_SURROGATE: u32 = 0x2000_0000;
const APP_LINK: u32 = 0x8000_001B;
/// What of a file's attributes a replacement takes over.
const KEPT: u32 = win::FILE_ATTRIBUTE_READONLY
    | win::FILE_ATTRIBUTE_HIDDEN
    | win::FILE_ATTRIBUTE_SYSTEM
    | win::FILE_ATTRIBUTE_ARCHIVE;

fn check(status: NTSTATUS) -> io::Result<()> {
    match status {
        0.. => Ok(()),
        // A link where a directory should be: the path does not exist.
        STATUS_REPARSE_POINT_ENCOUNTERED | STATUS_NOT_A_DIRECTORY => Err(io::ErrorKind::NotFound.into()),
        STATUS_DELETE_PENDING => Err(io::ErrorKind::ResourceBusy.into()),
        s => Err(io::Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(s) } as i32)),
    }
}
fn ok(result: i32) -> io::Result<()> {
    if result == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// Whether Windows programs can work with an item of this name. The file system itself would take more.
pub fn storable(name: &str) -> bool {
    if name.ends_with(['.', ' '])
        || name.chars().any(|c| c < ' ' || r#"<>:"/\|?*"#.contains(c))
        || name.encode_utf16().count() > 255
    {
        return false;
    }
    let stem = name.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let numbered = |p: &str| {
        stem.strip_prefix(p)
            .is_some_and(|n| matches!(n, "¹" | "²" | "³") || matches!(n.as_bytes(), [b'1'..=b'9']))
    };
    !(matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || numbered("COM")
        || numbered("LPT"))
}

/// A path as the kernel takes it. A colon would open a stream inside another file.
fn wide(path: &str) -> io::Result<Vec<u16>> {
    if path.chars().any(|c| c < ' ' || r#"<>:"\|?*"#.contains(c)) {
        return Err(io::ErrorKind::InvalidFilename.into());
    }
    let w: Vec<u16> = path.encode_utf16().map(|c| if c == b'/' as u16 { b'\\' as u16 } else { c }).collect();
    if w.len() > 32_000 { Err(io::ErrorKind::InvalidFilename.into()) } else { Ok(w) }
}

fn handle(f: &impl AsRawHandle) -> HANDLE {
    f.as_raw_handle() as HANDLE
}

struct Info {
    meta: Meta,
    attributes: u32,
    created: i64,
}

/// 100 ns since 1601 to ns since 1970.
fn unix_ns(t: i64) -> i64 {
    t.saturating_sub(116_444_736_000_000_000).saturating_mul(100)
}

fn meta(attributes: u32, tag: u32, size: i64, mtime: i64, change: i64, id: u64, created: i64) -> Meta {
    let away = win::FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
        | win::FILE_ATTRIBUTE_RECALL_ON_OPEN
        | win::FILE_ATTRIBUTE_OFFLINE;
    let link =
        attributes & win::FILE_ATTRIBUTE_REPARSE_POINT != 0 && (tag & NAME_SURROGATE != 0 || tag == APP_LINK);
    let kind = if link {
        FileKind::Other
    } else if attributes & win::FILE_ATTRIBUTE_DIRECTORY != 0 {
        FileKind::Dir
    } else if attributes & away != 0 {
        FileKind::Away
    } else {
        FileKind::File
    };
    let mut file_id = id.to_le_bytes().to_vec();
    if id != 0 && created != 0 {
        file_id.extend(created.to_le_bytes());
    }
    let stat = Stat { size: size as u64, mtime_ns: unix_ns(mtime), change_ns: unix_ns(change), file_id };
    Meta { kind, stat }
}

fn info(f: &impl AsRawHandle) -> io::Result<Info> {
    unsafe {
        let h = handle(f);
        let mut basic: win::FILE_BASIC_INFO = zeroed();
        let size = size_of::<win::FILE_BASIC_INFO>() as u32;
        ok(win::GetFileInformationByHandleEx(h, win::FileBasicInfo, (&raw mut basic).cast(), size))?;
        let mut more: win::BY_HANDLE_FILE_INFORMATION = zeroed();
        ok(win::GetFileInformationByHandle(h, &mut more))?;
        let mut tag = 0;
        if basic.FileAttributes & win::FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            let mut t: win::FILE_ATTRIBUTE_TAG_INFO = zeroed();
            let size = size_of::<win::FILE_ATTRIBUTE_TAG_INFO>() as u32;
            ok(win::GetFileInformationByHandleEx(h, win::FileAttributeTagInfo, (&raw mut t).cast(), size))?;
            tag = t.ReparseTag;
        }
        let two = |hi: u32, lo: u32| u64::from(hi) << 32 | u64::from(lo);
        Ok(Info {
            meta: meta(
                basic.FileAttributes,
                tag,
                two(more.nFileSizeHigh, more.nFileSizeLow) as i64,
                basic.LastWriteTime,
                basic.ChangeTime,
                two(more.nFileIndexHigh, more.nFileIndexLow),
                basic.CreationTime,
            ),
            attributes: basic.FileAttributes,
            created: basic.CreationTime,
        })
    }
}

/// Having no attributes at all is one too, because zero means to leave them alone.
fn some(attributes: u32) -> u32 {
    if attributes == 0 { win::FILE_ATTRIBUTE_NORMAL } else { attributes }
}

fn set_basic(f: &File, created: i64, written: i64, attributes: u32) -> io::Result<()> {
    // Zero leaves a field as it is.
    let b = win::FILE_BASIC_INFO {
        CreationTime: created,
        LastAccessTime: 0,
        LastWriteTime: written,
        ChangeTime: 0,
        FileAttributes: attributes,
    };
    let size = size_of::<win::FILE_BASIC_INFO>() as u32;
    ok(unsafe { win::SetFileInformationByHandle(handle(f), win::FileBasicInfo, (&raw const b).cast(), size) })
}

/// Gives a file the access list of another. Entries that come from the directory above are left to Windows.
fn copy_access(from: &File, to: &File) {
    unsafe {
        let (mut acl, mut sd): (*mut ACL, *mut c_void) = (null_mut(), null_mut());
        let what = DACL_SECURITY_INFORMATION;
        let got = GetSecurityInfo(
            handle(from),
            SE_FILE_OBJECT,
            what,
            null_mut(),
            null_mut(),
            &mut acl,
            null_mut(),
            &mut sd,
        );
        if got == 0 {
            SetSecurityInfo(handle(to), SE_FILE_OBJECT, what, null_mut(), null_mut(), acl, null());
            LocalFree(sd);
        }
    }
}

/// What tells one directory from another, even if it is mounted in the same place: disk and file.
pub fn identity(dir: &Path) -> io::Result<(u64, u64)> {
    let f = open_root(dir)?;
    unsafe {
        let mut i: win::BY_HANDLE_FILE_INFORMATION = zeroed();
        ok(win::GetFileInformationByHandle(handle(&f), &mut i))?;
        Ok((
            u64::from(i.dwVolumeSerialNumber),
            u64::from(i.nFileIndexHigh) << 32 | u64::from(i.nFileIndexLow),
        ))
    }
}

fn open_root(dir: &Path) -> io::Result<File> {
    std::fs::OpenOptions::new()
        .access_mode(
            win::FILE_LIST_DIRECTORY | win::FILE_TRAVERSE | win::FILE_READ_ATTRIBUTES | win::SYNCHRONIZE,
        )
        .share_mode(SHARE)
        .custom_flags(win::FILE_FLAG_BACKUP_SEMANTICS)
        .open(dir)
}

impl RealFs {
    pub fn open(root: &Path) -> io::Result<RealFs> {
        let dir = open_root(root)?;
        if info(&dir)?.meta.kind != FileKind::Dir {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        Ok(RealFs { root: root.into(), dir, readers: AtomicUsize::new(1) })
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn set_readers(&self, n: usize) {
        self.readers.store(n.max(1), Ordering::Relaxed);
    }

    fn at(&self, path: &str, access: u32, disposition: u32, options: u32) -> io::Result<File> {
        let mut name = wide(path)?;
        let len = (name.len() * 2) as u16;
        unsafe {
            let name = UNICODE_STRING { Length: len, MaximumLength: len, Buffer: name.as_mut_ptr() };
            let object = OBJECT_ATTRIBUTES {
                Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
                RootDirectory: handle(&self.dir),
                ObjectName: &name,
                Attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
                SecurityDescriptor: null(),
                SecurityQualityOfService: null(),
            };
            let (mut h, mut io): (HANDLE, _) = (null_mut(), zeroed());
            check(nt::NtCreateFile(
                &mut h,
                access | win::SYNCHRONIZE | win::FILE_READ_ATTRIBUTES,
                &object,
                &mut io,
                null(),
                win::FILE_ATTRIBUTE_NORMAL,
                SHARE,
                disposition,
                options | nt::FILE_SYNCHRONOUS_IO_NONALERT | nt::FILE_OPEN_FOR_BACKUP_INTENT,
                null(),
                0,
            ))?;
            Ok(OwnedHandle::from_raw_handle(h as _).into())
        }
    }
    /// The item itself, even if it is a link.
    fn item(&self, path: &str, access: u32) -> io::Result<File> {
        self.at(path, access, nt::FILE_OPEN, nt::FILE_OPEN_REPARSE_POINT)
    }
    fn open_dir(&self, path: &str) -> io::Result<File> {
        self.at(path, win::FILE_LIST_DIRECTORY | win::FILE_TRAVERSE, nt::FILE_OPEN, nt::FILE_DIRECTORY_FILE)
    }
    pub fn open_file(&self, path: &str) -> io::Result<File> {
        self.at(path, win::FILE_GENERIC_READ, nt::FILE_OPEN, nt::FILE_NON_DIRECTORY_FILE)
    }
    /// Opens for writing at any place, creating the file if needed.
    pub fn open_write(&self, path: &str) -> io::Result<File> {
        let access = win::FILE_GENERIC_READ | win::FILE_GENERIC_WRITE;
        self.at(path, access, nt::FILE_OPEN_IF, nt::FILE_NON_DIRECTORY_FILE)
    }
    /// Free bytes for this user, and all bytes of the disk.
    pub fn free_bytes(&self) -> io::Result<(u64, u64)> {
        let path: Vec<u16> = self.root.as_os_str().encode_wide().chain([0]).collect();
        let (mut free, mut total) = (0, 0);
        ok(unsafe { win::GetDiskFreeSpaceExW(path.as_ptr(), &mut free, &mut total, null_mut()) })?;
        Ok((free, total))
    }

    fn delete(&self, path: &str, options: u32) -> io::Result<()> {
        let access = win::DELETE | win::FILE_WRITE_ATTRIBUTES;
        let f = self.at(path, access, nt::FILE_OPEN, nt::FILE_OPEN_REPARSE_POINT | options)?;
        unsafe {
            // This frees the name at once, even if another program has the file open.
            let flags = nt::FILE_DISPOSITION_INFORMATION_EX {
                Flags: nt::FILE_DISPOSITION_DELETE
                    | nt::FILE_DISPOSITION_POSIX_SEMANTICS
                    | nt::FILE_DISPOSITION_IGNORE_READONLY_ATTRIBUTE,
            };
            let mut io = zeroed();
            let done = check(nt::NtSetInformationFile(
                handle(&f),
                &mut io,
                (&raw const flags).cast(),
                size_of_val(&flags) as u32,
                nt::FileDispositionInformationEx,
            ));
            match done {
                Err(e) if e.kind() != io::ErrorKind::DirectoryNotEmpty => {}
                r => return r,
            }
            // Older systems, and file systems other than NTFS.
            let i = info(&f)?;
            if i.attributes & win::FILE_ATTRIBUTE_READONLY != 0 {
                set_basic(&f, 0, 0, some(i.attributes & !win::FILE_ATTRIBUTE_READONLY))?;
            }
            let gone = win::FILE_DISPOSITION_INFO { DeleteFile: true };
            ok(win::SetFileInformationByHandle(
                handle(&f),
                win::FileDispositionInfo,
                (&raw const gone).cast(),
                size_of_val(&gone) as u32,
            ))
        }
    }

    /// Calls `each` for everything in a directory except itself and the one above.
    fn walk(&self, dir: &str, mut each: impl FnMut(&win::FILE_ID_BOTH_DIR_INFO, &[u16])) -> io::Result<()> {
        let d = self.open_dir(dir)?;
        let mut buf = vec![0u64; 8 << 10];
        loop {
            let (p, len) = (buf.as_mut_ptr().cast::<u8>(), (buf.len() * 8) as u32);
            let more = unsafe {
                win::GetFileInformationByHandleEx(handle(&d), win::FileIdBothDirectoryInfo, p.cast(), len)
            };
            if more == 0 {
                let e = io::Error::last_os_error();
                return if e.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) { Ok(()) } else { Err(e) };
            }
            let mut at = 0;
            loop {
                // Nothing promises that what follows is aligned, so everything is copied out.
                let (e, name) = unsafe {
                    let e = p.add(at).cast::<win::FILE_ID_BOTH_DIR_INFO>().read_unaligned();
                    let mut name = vec![0u16; e.FileNameLength as usize / 2];
                    let from = p.add(at + offset_of!(win::FILE_ID_BOTH_DIR_INFO, FileName));
                    from.copy_to(name.as_mut_ptr().cast(), name.len() * 2);
                    (e, name)
                };
                if name != [46] && name != [46, 46] {
                    each(&e, &name);
                }
                if e.NextEntryOffset == 0 {
                    break;
                }
                at += e.NextEntryOffset as usize;
            }
        }
    }
}

impl Fs for RealFs {
    fn stat(&self, path: &str) -> io::Result<Option<Meta>> {
        match self.item(path, 0).and_then(|f| info(&f)) {
            Ok(i) => Ok(Some(i.meta)),
            Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::InvalidFilename) => {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }
    fn list(&self, dir: &str) -> io::Result<Vec<Listed>> {
        let mut out = Vec::new();
        self.walk(dir, |e, name| {
            // Windows itself keeps hidden links such as "My Music" in Documents, for old programs. They are
            // everywhere and nobody made them, so they are not worth a word.
            let own =
                win::FILE_ATTRIBUTE_REPARSE_POINT | win::FILE_ATTRIBUTE_HIDDEN | win::FILE_ATTRIBUTE_SYSTEM;
            if e.FileAttributes & own == own && e.EaSize & NAME_SURROGATE != 0 {
                return;
            }
            // For links, this field holds what kind of link it is.
            let m = meta(
                e.FileAttributes,
                e.EaSize,
                e.EndOfFile,
                e.LastWriteTime,
                e.ChangeTime,
                e.FileId as u64,
                e.CreationTime,
            );
            let name = String::from_utf16(name).map_err(|_| String::from_utf16_lossy(name));
            out.push(Listed { name, meta: Ok(m) });
        })?;
        Ok(out)
    }
    fn names(&self, dir: &str) -> io::Result<Vec<String>> {
        let mut out = Vec::new();
        self.walk(dir, |_, name| out.extend(String::from_utf16(name)))?;
        Ok(out)
    }
    fn read(&self, path: &str) -> io::Result<Content> {
        let f = self.at(
            path,
            win::FILE_GENERIC_READ,
            nt::FILE_OPEN,
            nt::FILE_NON_DIRECTORY_FILE | nt::FILE_SEQUENTIAL_ONLY,
        )?;
        Content::read(&f)
    }
    fn mkdir(&self, path: &str) -> io::Result<()> {
        if !storable(split(path).1) {
            return Err(io::ErrorKind::InvalidFilename.into());
        }
        self.at(path, win::FILE_LIST_DIRECTORY, nt::FILE_CREATE, nt::FILE_DIRECTORY_FILE).map(drop)
    }
    fn rmdir(&self, path: &str) -> io::Result<()> {
        self.delete(path, nt::FILE_DIRECTORY_FILE)
    }
    fn remove(&self, path: &str) -> io::Result<()> {
        self.delete(path, nt::FILE_NON_DIRECTORY_FILE)
    }
    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let (dir, name) = split(to);
        if !storable(name) {
            return Err(io::ErrorKind::InvalidFilename.into());
        }
        let dir = self.open_dir(dir)?;
        let name = wide(name)?;
        let f = self.item(from, win::DELETE)?;
        let len = offset_of!(nt::FILE_RENAME_INFORMATION, FileName) + name.len() * 2;
        // Room for the whole structure, however short the name is, and aligned for it.
        let mut buf = vec![0u64; len.max(size_of::<nt::FILE_RENAME_INFORMATION>()).div_ceil(8)];
        let done = unsafe {
            let r = buf.as_mut_ptr().cast::<nt::FILE_RENAME_INFORMATION>();
            (*r).RootDirectory = handle(&dir);
            (*r).FileNameLength = (name.len() * 2) as u32;
            (&raw mut (*r).FileName).cast::<u16>().copy_from(name.as_ptr(), name.len());
            let mut io = zeroed();
            check(nt::NtSetInformationFile(
                handle(&f),
                &mut io,
                r.cast(),
                (buf.len() * 8) as u32,
                nt::FileRenameInformation,
            ))
        };
        match done {
            Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => {
                if matches!(self.stat(to), Ok(Some(_))) {
                    return Err(io::ErrorKind::AlreadyExists.into());
                }
                // This is how Windows refuses to move a directory while something in it is open.
                if info(&f)?.meta.kind == FileKind::Dir {
                    return Err(io::Error::new(
                        io::ErrorKind::ResourceBusy,
                        "A file in this directory is open in another program",
                    ));
                }
                Err(e)
            }
            r => r,
        }
    }
    fn copy(&self, from: &str, to: &str) -> io::Result<()> {
        let src = self.open_file(from)?;
        let _ = self.remove(to);
        let dst = self.open_write(to)?;
        io::copy(&mut &src, &mut &dst)?;
        dst.sync_all()
    }
    fn prepare(&self, path: &str, mtime_ms: i64, _: &str, like: Option<&str>) -> io::Result<()> {
        let f = self.item(path, win::FILE_WRITE_ATTRIBUTES | win::READ_CONTROL | win::WRITE_DAC)?;
        let (mut created, mut attributes) = (0, 0);
        if let Some(old) = like.and_then(|l| self.item(l, win::READ_CONTROL).ok()) {
            copy_access(&old, &f);
            if let Ok(i) = info(&old) {
                (created, attributes) = (i.created, some(i.attributes & KEPT));
            }
        }
        let written = mtime_ms.saturating_mul(10_000).saturating_add(116_444_736_000_000_000);
        set_basic(&f, created, written.max(1), attributes)
    }
    fn sync_dir(&self, _: &str) -> io::Result<()> {
        // The file systems of Windows keep names in a journal, in order. There is nothing to flush.
        Ok(())
    }
    fn readers(&self) -> usize {
        self.readers.load(Ordering::Relaxed)
    }
    fn storable(&self, name: &str) -> bool {
        storable(name)
    }
}

/// Hides a file or directory from people who do not ask for hidden things.
pub fn hide(path: &Path) {
    let p: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    unsafe { win::SetFileAttributesW(p.as_ptr(), win::FILE_ATTRIBUTE_HIDDEN) };
}

#[cfg(test)]
mod tests {
    use super::storable;

    #[test]
    fn names_that_windows_programs_cannot_use() {
        for bad in ["a:b", "what?", "a.", "a ", "CON", "con.txt", "Com1", "LPT9.x", "nul", "a\tb", "aux .c"] {
            assert!(!storable(bad), "{bad}");
        }
        for good in ["a", "CON1", "COM0", "COM10", "console", ".a", "a b.c", "ünï", "x.con"] {
            assert!(storable(good), "{good}");
        }
    }
}
