//! Temporary: finds out what Windows allows a service to do with on-demand files.
#[cfg(not(windows))]
fn main() {}
#[cfg(windows)]
fn main() {
    w::main()
}
#[cfg(windows)]
mod w {
    use bytes::Bytes;
    use std::{io::Write, path::Path, sync::Arc, time::Duration};
    use trove_client::{Result, cloud::{self, Read, Source}};
    use trove_core::hash::{Content, Hash};
    use trove_engine::{fs::Fs, realfs::RealFs};
    use windows_sys::Win32::System::Services::*;

    fn log(s: &str) {
        let f = std::fs::OpenOptions::new().create(true).append(true).open("C:\\probe\\log.txt");
        if let Ok(mut f) = f { let _ = writeln!(f, "{s}"); }
    }
    struct Shelf(Vec<(Content, Vec<u8>)>);
    impl Source for Shelf {
        fn content(&self, h: &Hash) -> Option<Content> { self.0.iter().find(|c| c.0.hash == *h).map(|c| c.0.clone()) }
        fn read(&self, h: &Hash, a: u64, b: u64, each: &mut dyn FnMut(Bytes) -> Result<()>) -> Read {
            let Some((_, d)) = self.0.iter().find(|c| c.0.hash == *h) else { return Read::Gone };
            log(&format!("somebody reads {}", String::from_utf8_lossy(d)));
            if each(Bytes::copy_from_slice(&d[a as usize..b as usize])).is_err() { Read::Stopped } else { Read::Done }
        }
        fn log(&self, what: &str) { log(what) }
    }
    unsafe extern "system" fn control(_: u32) {}
    unsafe extern "system" fn service_main(_: u32, _: *mut *mut u16) {
        let name: Vec<u16> = "TroveProbe\0".encode_utf16().collect();
        unsafe {
            let h = RegisterServiceCtrlHandlerW(name.as_ptr(), Some(control));
            let mut s: SERVICE_STATUS = std::mem::zeroed();
            s.dwServiceType = SERVICE_WIN32_OWN_PROCESS;
            s.dwCurrentState = SERVICE_RUNNING;
            SetServiceStatus(h, &s);
        }
        std::panic::set_hook(Box::new(|i| log(&format!("panic {i}"))));
        serve();
    }
    fn serve() {
        let out = std::process::Command::new("whoami").arg("/all").output().unwrap();
        log(&String::from_utf8_lossy(&out.stdout));
        let dir = Path::new("C:\\Trove\\Team");
        let texts: Vec<Vec<u8>> = (1..10).map(|n| format!("this is file {n}").into_bytes()).collect();
        let all: Vec<_> = texts.into_iter().map(|d| (Content::of(&d), d)).collect();
        let hashes: Vec<_> = all.iter().map(|c| (c.0.hash, c.1.len())).collect();
        let r = cloud::attach(dir, "fld_probe", "Team", true, Arc::new(Shelf(all)));
        log(&format!("attach: {:?}; registered {}", r.as_ref().err(), cloud::registered(dir)));
        let real = RealFs::open(dir).unwrap();
        real.set_on_demand(true);
        for (n, (h, size)) in hashes.iter().enumerate() {
            log(&format!("make {}: {:?}", n + 1, real.make_online(&format!("f{}.txt", n + 1), *size as u64, 1_700_000_000_000, h)));
        }
        std::fs::write(dir.join("here.txt"), "here").unwrap();
        let st = real.stat("here.txt").unwrap().unwrap().stat;
        log(&format!("mark: {:?}", real.mark("here.txt", &st, Some(&Content::of(b"here").hash), false)));
        std::fs::create_dir_all(dir.join("Sub")).unwrap();
        let st = real.stat("Sub").unwrap().unwrap().stat;
        log(&format!("mark dir: {:?}", real.mark("Sub", &st, None, false)));
        log("ready");
        loop {
            std::thread::sleep(Duration::from_secs(5));
            let see: Vec<_> = real.list("").unwrap().into_iter().map(|l| { let c = l.meta.unwrap().cloud; format!("{}:{}{}{}{}", l.name.unwrap(), c.in_sync as u8, c.online as u8, c.keep as u8, c.free as u8) }).collect();
            log(&see.join(" "));
        }
    }
    pub fn main() {
        let a: Vec<String> = std::env::args().skip(1).collect();
        match a[0].as_str() {
            "service" => unsafe {
                let name: Vec<u16> = "TroveProbe\0".encode_utf16().collect();
                let t = [
                    SERVICE_TABLE_ENTRYW { lpServiceName: name.as_ptr() as _, lpServiceProc: Some(service_main) },
                    std::mem::zeroed(),
                ];
                StartServiceCtrlDispatcherW(t.as_ptr());
            },
            // Registers the folder with Explorer for the user that runs this, without answering for it.
            "register" => {
                let r = cloud::attach(Path::new(&a[1]), "fld_probe", "Team", true, Arc::new(Shelf(vec![])));
                println!("attach as a user: {:?}", r.as_ref().err());
            }
            _ => {}
        }
    }
}
