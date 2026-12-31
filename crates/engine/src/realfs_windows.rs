//! The disk, on Windows. Every path is opened relative to the folder's own handle, and links and
//! junctions are never followed, so nothing planted in a folder can lead out of it.
//!
//! Files are opened in a way that lets other programs read, write, rename and delete them meanwhile.

use crate::{
    access::Sharing,
    fs::{Cloud, FileKind, Fs, Listed, Meta, Stat, join, split},
};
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
    sync::{
        Once,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use trove_core::hash::{Content, Hash};
use windows_sys::{
    Wdk::{Foundation::OBJECT_ATTRIBUTES, Storage::FileSystem as nt},
    Win32::{
        Foundation::{
            ERROR_ACCESS_DENIED, ERROR_CLOUD_FILE_IN_USE, ERROR_LOCK_VIOLATION, ERROR_NO_MORE_FILES,
            ERROR_SHARING_VIOLATION, HANDLE, LocalFree, NTSTATUS, RtlNtStatusToDosError, UNICODE_STRING,
        },
        Security::{
            ACL,
            Authorization::{GetSecurityInfo, SE_FILE_OBJECT, SetSecurityInfo},
            DACL_SECURITY_INFORMATION,
        },
        Storage::{CloudFilters as cf, FileSystem as win},
    },
};

pub struct RealFs {
    root: PathBuf,
    pub(crate) dir: File,
    readers: AtomicUsize,
    on_demand: AtomicBool,
    /// Only in folders that everybody on this computer uses.
    pub(crate) sharing: Option<Sharing>,
}

const SHARE: u32 = win::FILE_SHARE_READ | win::FILE_SHARE_WRITE | win::FILE_SHARE_DELETE;
const OBJ_CASE_INSENSITIVE: u32 = 0x40;
const OBJ_DONT_REPARSE: u32 = 0x1000;
const STATUS_REPARSE_POINT_ENCOUNTERED: NTSTATUS = 0xC000_050Bu32 as i32;
const STATUS_ACCESS_DENIED: NTSTATUS = 0xC000_0022u32 as i32;
const STATUS_DELETE_PENDING: NTSTATUS = 0xC000_0056u32 as i32;
const STATUS_NOT_A_DIRECTORY: NTSTATUS = 0xC000_0103u32 as i32;
/// Reparse tags with this bit stand for another place, as links and junctions do.
const NAME_SURROGATE: u32 = 0x2000_0000;
const APP_LINK: u32 = 0x8000_001B;
/// What of a file's attributes a replacement takes over.
const KEPT: u32 = win::FILE_ATTRIBUTE_READONLY
    | win::FILE_ATTRIBUTE_HIDDEN
    | win::FILE_ATTRIBUTE_SYSTEM
    | win::FILE_ATTRIBUTE_ARCHIVE
    | win::FILE_ATTRIBUTE_PINNED;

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
/// What the functions for cloud files return.
pub fn hr(result: i32) -> io::Result<()> {
    match result as u32 {
        0..0x8000_0000 => Ok(()),
        // An ordinary error in another coat.
        r @ 0x8007_0000..=0x8007_FFFF => Err(io::Error::from_raw_os_error((r & 0xFFFF) as i32)),
        r => Err(io::Error::other(format!("Windows says {r:#x}"))),
    }
}
/// Another program having the file open is not an error to give up on.
fn busy(e: io::Error) -> io::Error {
    let in_use = [ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION, ERROR_CLOUD_FILE_IN_USE];
    if e.raw_os_error().is_some_and(|n| in_use.contains(&(n as u32))) {
        return io::ErrorKind::ResourceBusy.into();
    }
    e
}

/// Whether Windows programs can work with an item of this name. The file system itself would take more.
pub fn storable(name: &str) -> bool {
    trove_core::name::windows_ok(name)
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
    // The file system hides nothing about these from us, see `RealFs::open`.
    let state = unsafe { cf::CfGetPlaceholderStateFromAttributeTag(attributes, tag) };
    let has = |s| state != cf::CF_PLACEHOLDER_STATE_INVALID && state & s != 0;
    let marked = has(cf::CF_PLACEHOLDER_STATE_PLACEHOLDER);
    let cloud = Cloud {
        marked,
        in_sync: marked && has(cf::CF_PLACEHOLDER_STATE_IN_SYNC),
        online: marked && attributes & win::FILE_ATTRIBUTE_DIRECTORY == 0 && attributes & away != 0,
        keep: attributes & win::FILE_ATTRIBUTE_PINNED != 0,
        free: attributes & win::FILE_ATTRIBUTE_UNPINNED != 0,
    };
    let link =
        attributes & win::FILE_ATTRIBUTE_REPARSE_POINT != 0 && (tag & NAME_SURROGATE != 0 || tag == APP_LINK);
    let kind = if link {
        FileKind::Other
    } else if attributes & win::FILE_ATTRIBUTE_DIRECTORY != 0 {
        FileKind::Dir
    } else if attributes & away != 0 && !marked {
        FileKind::Away
    } else {
        FileKind::File
    };
    let mut file_id = id.to_le_bytes().to_vec();
    if id != 0 && created != 0 {
        file_id.extend(created.to_le_bytes());
    }
    let stat = Stat { size: size as u64, mtime_ns: unix_ns(mtime), change_ns: unix_ns(change), file_id };
    Meta { kind, stat, cloud }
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

/// What Windows knows about a cloud file, and the start of what we noted with it.
fn standard(f: &File) -> io::Result<(cf::CF_PLACEHOLDER_STANDARD_INFO, [u8; 32])> {
    const AT: usize = offset_of!(cf::CF_PLACEHOLDER_STANDARD_INFO, FileIdentity);
    let mut buf = [0u64; (AT + 4096).div_ceil(8)];
    unsafe {
        let (mut n, len) = (0, size_of_val(&buf) as u32);
        let what = cf::CF_PLACEHOLDER_INFO_STANDARD;
        hr(cf::CfGetPlaceholderInfo(handle(f), what, buf.as_mut_ptr().cast(), len, &mut n))?;
        let p = buf.as_ptr();
        Ok((*p.cast::<cf::CF_PLACEHOLDER_STANDARD_INFO>(), *p.cast::<u8>().add(AT).cast()))
    }
}

fn listed(e: &win::FILE_ID_BOTH_DIR_INFO) -> Meta {
    // For links and cloud files, the size of extended attributes holds what kind they are.
    meta(
        e.FileAttributes,
        e.EaSize,
        e.EndOfFile,
        e.LastWriteTime,
        e.ChangeTime,
        e.FileId as u64,
        e.CreationTime,
    )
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
    place(&open_root(dir)?)
}
fn place(f: &File) -> io::Result<(u64, u64)> {
    unsafe {
        let mut i: win::BY_HANDLE_FILE_INFORMATION = zeroed();
        ok(win::GetFileInformationByHandle(handle(f), &mut i))?;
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
        // Tells Windows not to disguise files that are online only.
        static HONEST: Once = Once::new();
        HONEST.call_once(|| unsafe {
            nt::RtlSetProcessPlaceholderCompatibilityMode(2);
        });
        let dir = open_root(root)?;
        if info(&dir)?.meta.kind != FileKind::Dir {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        Ok(RealFs {
            root: root.into(),
            dir,
            readers: AtomicUsize::new(1),
            on_demand: AtomicBool::new(false),
            sharing: None,
        })
    }
    /// The directory that is open, as [`identity`] tells it.
    pub fn place(&self) -> io::Result<(u64, u64)> {
        place(&self.dir)
    }
    pub(crate) fn is_link(&self, f: &File) -> io::Result<bool> {
        Ok(info(f)?.meta.kind == FileKind::Other)
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn set_readers(&self, n: usize) {
        self.readers.store(n.max(1), Ordering::Relaxed);
    }

    /// Says that the directory is registered as an on-demand folder.
    pub fn set_on_demand(&self, on: bool) {
        self.on_demand.store(on, Ordering::Relaxed);
    }
    /// What an item is to us: in an ordinary folder, a file that is online only is somebody else's.
    fn ours(&self, m: Meta) -> Meta {
        if self.on_demand.load(Ordering::Relaxed) {
            return m;
        }
        let kind = if m.cloud.online { FileKind::Away } else { m.kind };
        Meta { kind, cloud: Cloud::default(), ..m }
    }
    /// Downloads all of a file. It takes as long as it takes.
    pub fn fill(&self, path: &str) -> io::Result<()> {
        let f = self.item(path, win::FILE_READ_DATA)?;
        hr(unsafe { cf::CfHydratePlaceholder(handle(&f), 0, -1, cf::CF_HYDRATE_FLAG_NONE, null_mut()) })
    }
    /// Files whose space may be freed: when each was last used (in ms), its size, and where it is.
    pub fn freeable(&self) -> Vec<(i64, u64, String)> {
        let (mut out, mut todo) = (Vec::new(), vec![String::new()]);
        let now = trove_core::time::now_ms().saturating_mul(10_000).saturating_add(116_444_736_000_000_000);
        while let Some(dir) = todo.pop() {
            // What cannot be listed has nothing to free.
            let _ = self.walk(&dir, |e, name| {
                let m = listed(e);
                let Ok(name) = String::from_utf16(name) else { return };
                let c = &m.cloud;
                if dir.is_empty() && name.eq_ignore_ascii_case(".trove") {
                } else if m.kind == FileKind::Dir {
                    todo.push(join(&dir, &name));
                } else if m.kind == FileKind::File && c.in_sync && !c.keep {
                    // Of a file that was opened and not read to its end, a part is here.
                    let here = if c.online { e.AllocationSize as u64 } else { m.stat.size };
                    if here == 0 {
                        return;
                    }
                    // Windows does not always note when a file was opened, but it does when it was changed.
                    let written = if e.LastWriteTime <= now { e.LastWriteTime } else { 0 };
                    let used = e.LastAccessTime.max(e.CreationTime).max(written);
                    out.push((unix_ns(used) / 1_000_000, here, join(&dir, &name)));
                }
            });
        }
        out
    }

    fn at(&self, path: &str, access: u32, disposition: u32, options: u32) -> io::Result<File> {
        self.at_shared(path, access, SHARE, disposition, options)
    }
    fn at_shared(
        &self,
        path: &str,
        access: u32,
        share: u32,
        disposition: u32,
        options: u32,
    ) -> io::Result<File> {
        let open = || self.as_is(path, access, share, disposition, options);
        match open()? {
            // In a shared folder, it may only have come with the permissions of another place.
            Err(STATUS_ACCESS_DENIED) if self.sharing.is_some() && self.open_up(path)? => {
                open()?.map_err(|s| check(s).expect_err("this is an error"))
            }
            Err(s) => Err(check(s).expect_err("this is an error")),
            Ok(f) => Ok(f),
        }
    }
    /// The same, whatever the permissions are. The inner error is what Windows said.
    fn as_is(
        &self,
        path: &str,
        access: u32,
        share: u32,
        disposition: u32,
        options: u32,
    ) -> io::Result<std::result::Result<File, NTSTATUS>> {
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
            let status = nt::NtCreateFile(
                &mut h,
                access | win::SYNCHRONIZE | win::FILE_READ_ATTRIBUTES,
                &object,
                &mut io,
                null(),
                win::FILE_ATTRIBUTE_NORMAL,
                share,
                disposition,
                options | nt::FILE_SYNCHRONOUS_IO_NONALERT | nt::FILE_OPEN_FOR_BACKUP_INTENT,
                null(),
                0,
            );
            if status < 0 {
                return Ok(Err(status));
            }
            Ok(Ok(OwnedHandle::from_raw_handle(h as _).into()))
        }
    }
    /// The item itself, even if it is a link.
    fn item(&self, path: &str, access: u32) -> io::Result<File> {
        self.at(path, access, nt::FILE_OPEN, nt::FILE_OPEN_REPARSE_POINT)
    }
    pub(crate) fn item_as_is(&self, path: &str, access: u32) -> io::Result<File> {
        self.as_is(path, access, SHARE, nt::FILE_OPEN, nt::FILE_OPEN_REPARSE_POINT)?
            .map_err(|s| check(s).expect_err("this is an error"))
    }
    fn open_dir(&self, path: &str) -> io::Result<File> {
        let look = if self.sharing.is_some() { win::READ_CONTROL } else { 0 };
        let access = win::FILE_LIST_DIRECTORY | win::FILE_TRAVERSE | look;
        self.at(path, access, nt::FILE_OPEN, nt::FILE_DIRECTORY_FILE)
    }
    pub fn open_file(&self, path: &str) -> io::Result<File> {
        self.at(path, win::FILE_GENERIC_READ, nt::FILE_OPEN, nt::FILE_NON_DIRECTORY_FILE)
    }
    /// The same, for reading that nobody asked for. When a file was last used decides whether its space may be
    /// freed, by Trove and by Storage Sense, so this must not count.
    pub fn open_unnoticed(&self, path: &str) -> io::Result<File> {
        let access = win::FILE_GENERIC_READ | win::FILE_WRITE_ATTRIBUTES;
        let Ok(f) = self.at(path, access, nt::FILE_OPEN, nt::FILE_NON_DIRECTORY_FILE) else {
            return self.open_file(path);
        };
        // -1 means that nothing done through this handle changes that time.
        let b = win::FILE_BASIC_INFO {
            CreationTime: 0,
            LastAccessTime: -1,
            LastWriteTime: -1,
            ChangeTime: -1,
            FileAttributes: 0,
        };
        let size = size_of::<win::FILE_BASIC_INFO>() as u32;
        // Without it, reading still works.
        unsafe {
            win::SetFileInformationByHandle(handle(&f), win::FileBasicInfo, (&raw const b).cast(), size)
        };
        Ok(f)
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

fn pin(f: &File, state: cf::CF_PIN_STATE) -> io::Result<()> {
    hr(unsafe { cf::CfSetPinState(handle(f), state, cf::CF_SET_PIN_FLAG_NONE, null_mut()) }).map_err(busy)
}

impl RealFs {
    /// How a file is after its mark was changed. If somebody else changed the file since, it is how it was
    /// before, so that the change is noticed.
    fn after(&self, path: &str, before: &Stat) -> io::Result<Stat> {
        let now = self.stat(path)?.ok_or(io::ErrorKind::NotFound)?.stat;
        let same =
            now.size == before.size && now.mtime_ns == before.mtime_ns && now.file_id == before.file_id;
        Ok(if same { now } else { before.clone() })
    }
}

impl Fs for RealFs {
    fn stat(&self, path: &str) -> io::Result<Option<Meta>> {
        match self.item(path, 0).and_then(|f| info(&f)) {
            Ok(i) => Ok(Some(self.ours(i.meta))),
            Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::InvalidFilename) => {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }
    fn list(&self, dir: &str) -> io::Result<Vec<Listed>> {
        let mut out = Vec::new();
        if self.sharing.is_some() && !dir.is_empty() {
            self.see_to(&self.open_dir(dir)?, dir, true);
        }
        self.walk(dir, |e, name| {
            // Windows itself keeps hidden links such as "My Music" in Documents, for old programs. They are
            // everywhere and nobody made them, so they are not worth a word.
            let own =
                win::FILE_ATTRIBUTE_REPARSE_POINT | win::FILE_ATTRIBUTE_HIDDEN | win::FILE_ATTRIBUTE_SYSTEM;
            if e.FileAttributes & own == own && e.EaSize & NAME_SURROGATE != 0 {
                return;
            }
            let m = self.ours(listed(e));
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
        self.see_to(&f, path, false);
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
            if self.sharing.is_none() {
                copy_access(&old, &f);
            }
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

    fn on_demand(&self) -> bool {
        self.on_demand.load(Ordering::Relaxed)
    }
    fn stands_for(&self, path: &str) -> io::Result<Option<(Stat, Hash)>> {
        let f = self.item(path, 0)?;
        let i = info(&f)?.meta;
        if !i.cloud.marked || i.kind != FileKind::File {
            return Ok(None);
        }
        let (p, id) = standard(&f)?;
        let as_marked =
            p.InSyncState == cf::CF_IN_SYNC_STATE_IN_SYNC || (i.cloud.online && p.ModifiedDataSize == 0);
        let hash = (as_marked && p.FileIdentityLength == 32).then_some(id);
        Ok(hash.map(|h| (i.stat, Hash(h))))
    }
    fn make_online(&self, path: &str, size: u64, mtime_ms: i64, content: &Hash) -> io::Result<()> {
        let (dir, name) = split(path);
        let z = |p: &std::ffi::OsStr| p.encode_wide().chain([0]).collect::<Vec<u16>>();
        let dir = z(self.root.join(dir.replace('/', "\\")).as_os_str());
        let name = z(name.as_ref());
        let since_1601 = |ms: i64| ms.saturating_mul(10_000).saturating_add(116_444_736_000_000_000).max(1);
        let now = since_1601(trove_core::time::now_ms());
        unsafe {
            let mut p: cf::CF_PLACEHOLDER_CREATE_INFO = zeroed();
            p.RelativeFileName = name.as_ptr();
            p.FsMetadata.FileSize = size as i64;
            p.FsMetadata.BasicInfo = win::FILE_BASIC_INFO {
                CreationTime: now,
                LastAccessTime: now,
                LastWriteTime: since_1601(mtime_ms),
                ChangeTime: now,
                FileAttributes: win::FILE_ATTRIBUTE_NORMAL,
            };
            p.FileIdentity = content.as_bytes().as_ptr().cast();
            p.FileIdentityLength = 32;
            p.Flags = cf::CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC;
            let mut n = 0;
            hr(cf::CfCreatePlaceholders(dir.as_ptr(), &mut p, 1, cf::CF_CREATE_FLAG_NONE, &mut n))?;
            hr(p.Result)
        }
    }
    fn mark(&self, path: &str, stat: &Stat, content: Option<&Hash>, keep: bool) -> io::Result<Stat> {
        // While this is open, nobody can have the file open for writing, so what is marked is what was read.
        let share = if content.is_some() { SHARE & !win::FILE_SHARE_WRITE } else { SHARE };
        let access = win::FILE_READ_DATA | win::FILE_WRITE_ATTRIBUTES | win::WRITE_DAC;
        let f =
            self.at_shared(path, access, share, nt::FILE_OPEN, nt::FILE_OPEN_REPARSE_POINT).map_err(busy)?;
        let i = info(&f)?.meta;
        if content.is_some() && !i.stat.unchanged(stat) {
            return Err(io::ErrorKind::ResourceBusy.into());
        }
        let id: &[u8] = content.map_or(b"directory", |h| h.as_bytes());
        let (p, len, h) = (id.as_ptr().cast(), id.len() as u32, handle(&f));
        let done = unsafe {
            if i.cloud.marked {
                let flags = cf::CF_UPDATE_FLAG_MARK_IN_SYNC;
                cf::CfUpdatePlaceholder(h, null(), p, len, null(), 0, flags, null_mut(), null_mut())
            } else {
                cf::CfConvertToPlaceholder(
                    h,
                    p,
                    len,
                    cf::CF_CONVERT_FLAG_MARK_IN_SYNC,
                    null_mut(),
                    null_mut(),
                )
            }
        };
        hr(done).map_err(busy)?;
        if keep {
            pin(&f, cf::CF_PIN_STATE_PINNED)?;
        }
        drop(f);
        self.after(path, stat)
    }
    fn unmark(&self, path: &str) {
        if let Ok(f) = self.item(path, win::FILE_WRITE_ATTRIBUTES | win::WRITE_DAC) {
            let (not, none) = (cf::CF_IN_SYNC_STATE_NOT_IN_SYNC, cf::CF_SET_IN_SYNC_FLAG_NONE);
            unsafe { cf::CfSetInSyncState(handle(&f), not, none, null_mut()) };
        }
    }
    fn free(&self, path: &str) -> io::Result<Stat> {
        let access = win::FILE_READ_DATA | win::FILE_WRITE_ATTRIBUTES | win::WRITE_DAC;
        let look = self.stat(path)?.ok_or(io::ErrorKind::NotFound)?;
        let is_dir = look.kind == FileKind::Dir;
        // Nobody else may have the file open while its data goes.
        let f = self
            .at_shared(
                path,
                access,
                if is_dir { SHARE } else { 0 },
                nt::FILE_OPEN,
                nt::FILE_OPEN_REPARSE_POINT,
            )
            .map_err(busy)?;
        let before = info(&f)?.meta;
        // A part of a file that is online only may be here all the same.
        let part = || before.cloud.in_sync && standard(&f).is_ok_and(|(p, _)| p.OnDiskDataSize > 0);
        if !is_dir && (!before.cloud.online || part()) {
            let none = cf::CF_DEHYDRATE_FLAG_NONE;
            hr(unsafe { cf::CfDehydratePlaceholder(handle(&f), 0, -1, none, null_mut()) }).map_err(busy)?;
        }
        if before.cloud.free {
            pin(&f, cf::CF_PIN_STATE_UNSPECIFIED)?;
        }
        drop(f);
        self.after(path, &before.stat)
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
