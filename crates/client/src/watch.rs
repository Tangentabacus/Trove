//! News from the file system about a directory and everything in it.

use std::{io, path::Path};

pub enum News {
    /// Something happened at this path, relative to the directory and with `/` between names.
    At(String),
    /// Too much happened at once, so anything may have changed.
    Lost,
    /// No more news will come.
    Ended,
}

#[cfg(not(windows))]
pub struct Watcher(#[allow(dead_code)] notify::RecommendedWatcher);

#[cfg(not(windows))]
impl Watcher {
    pub fn new(dir: &Path, hear: impl Fn(News) + Send + 'static) -> io::Result<Watcher> {
        use notify::{EventKind, RecursiveMode, Watcher as _};
        let root = dir.to_path_buf();
        let on = move |e: notify::Result<notify::Event>| match e {
            Ok(e) if e.need_rescan() => hear(News::Lost),
            Ok(e) if matches!(e.kind, EventKind::Access(_)) => {}
            Ok(e) => {
                for p in e.paths.iter().filter_map(|p| p.strip_prefix(&root).ok()?.to_str()) {
                    hear(News::At(p.into()));
                }
            }
            Err(_) => hear(News::Lost),
        };
        let config = notify::Config::default().with_follow_symlinks(false);
        let mut w = notify::RecommendedWatcher::new(on, config).map_err(io::Error::other)?;
        w.watch(dir, RecursiveMode::Recursive).map_err(io::Error::other)?;
        Ok(Watcher(w))
    }
}

#[cfg(windows)]
pub use windows::Watcher;

/// Written here because the `notify` crate does not tell when Windows had to drop news.
#[cfg(windows)]
mod windows {
    use super::*;
    use std::{
        fs::{File, OpenOptions},
        mem::zeroed,
        os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
        ptr::null_mut,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        thread::JoinHandle,
    };
    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_NOTIFY_ENUM_DIR, HANDLE},
        Storage::FileSystem as win,
        System::{
            IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
            Threading::CreateEventW,
        },
    };

    pub struct Watcher {
        dir: Arc<File>,
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl Watcher {
        pub fn new(dir: &Path, hear: impl Fn(News) + Send + 'static) -> io::Result<Watcher> {
            let dir = OpenOptions::new()
                .access_mode(win::FILE_LIST_DIRECTORY)
                .share_mode(win::FILE_SHARE_READ | win::FILE_SHARE_WRITE | win::FILE_SHARE_DELETE)
                .custom_flags(win::FILE_FLAG_BACKUP_SEMANTICS | win::FILE_FLAG_OVERLAPPED)
                .open(dir)?;
            let (dir, stop) = (Arc::new(dir), Arc::new(AtomicBool::new(false)));
            let (d, s) = (dir.clone(), stop.clone());
            let (tell, begun) = std::sync::mpsc::channel();
            let thread = std::thread::Builder::new().name("watcher".into()).spawn(move || {
                let mut first = Some(tell);
                let mut started = |r| {
                    if let Some(t) = first.take() {
                        let _ = t.send(r);
                    }
                };
                if let Err(e) = listen(&d, &s, &hear, &mut started) {
                    started(Err(e));
                }
                hear(News::Ended);
            })?;
            begun.recv().map_err(io::Error::other)??;
            Ok(Watcher { dir, stop, thread: Some(thread) })
        }
    }

    impl Drop for Watcher {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            // The other thread may be between two waits, so ask until it is gone.
            while self.thread.as_ref().is_some_and(|t| !t.is_finished()) {
                unsafe { CancelIoEx(self.dir.as_raw_handle() as HANDLE, null_mut()) };
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    struct Event(HANDLE);
    impl Drop for Event {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }

    fn listen(
        dir: &File,
        stop: &AtomicBool,
        hear: &impl Fn(News),
        started: &mut impl FnMut(io::Result<()>),
    ) -> io::Result<()> {
        let h = dir.as_raw_handle() as HANDLE;
        let event = Event(unsafe { CreateEventW(null_mut(), 1, 0, null_mut()) });
        if event.0.is_null() {
            return Err(io::Error::last_os_error());
        }
        // Network drives take no more than 64 KB.
        let mut buf = vec![0u32; 16 << 10];
        let what = win::FILE_NOTIFY_CHANGE_FILE_NAME
            | win::FILE_NOTIFY_CHANGE_DIR_NAME
            // Right-clicking "Free up space" is a change of attributes.
            | win::FILE_NOTIFY_CHANGE_ATTRIBUTES
            | win::FILE_NOTIFY_CHANGE_SIZE
            | win::FILE_NOTIFY_CHANGE_LAST_WRITE;
        while !stop.load(Ordering::SeqCst) {
            let mut n = 0;
            unsafe {
                let mut o: OVERLAPPED = zeroed();
                o.hEvent = event.0;
                let size = (buf.len() * 4) as u32;
                let ok = win::ReadDirectoryChangesW(
                    h,
                    buf.as_mut_ptr().cast(),
                    size,
                    1,
                    what,
                    &mut n,
                    &mut o,
                    None,
                );
                if ok == 0 {
                    return Err(io::Error::last_os_error());
                }
                started(Ok(()));
                // Nothing leaves this block before the system has let go of `o` and `buf`.
                if GetOverlappedResult(h, &o, &mut n, 1) == 0 {
                    let e = io::Error::last_os_error();
                    if e.raw_os_error() != Some(ERROR_NOTIFY_ENUM_DIR as i32) {
                        return Err(e);
                    }
                    n = 0;
                }
            }
            if n == 0 {
                hear(News::Lost);
                continue;
            }
            let words: Vec<u16> = buf.iter().flat_map(|w| [*w as u16, (*w >> 16) as u16]).collect();
            let mut at = 0;
            loop {
                // Offset of the next, what happened, length in bytes, and the name.
                let long = |i: usize| (u32::from(words[i]) | u32::from(words[i + 1]) << 16) as usize;
                let name = &words[at + 6..at + 6 + long(at + 4) / 2];
                hear(News::At(String::from_utf16_lossy(name).replace('\\', "/")));
                match long(at) {
                    0 => break,
                    next => at += next / 2,
                }
            }
        }
        Ok(())
    }
}
