//! Directories and files as one zip file, made while it is sent. Nothing is compressed and nothing is kept.

use crate::{
    app::App,
    index::{self, Entry},
    meter::Moving,
    transfer::whole,
};
use bytes::Bytes;
use futures_util::Stream;
use std::{collections::HashSet, io, sync::Arc};
use tokio::sync::mpsc;
use trove_core::{name, proto::Kind};

pub fn stream(
    app: &Arc<App>,
    moving: Moving,
    folder: &str,
    tops: Vec<Entry>,
) -> impl Stream<Item = io::Result<Bytes>> + Send + 'static {
    let (tx, rx) = mpsc::channel::<io::Result<Bytes>>(2);
    let (app, folder) = (app.clone(), folder.to_string());
    tokio::task::spawn_blocking(move || {
        let _busy = app.busy();
        let fail = tx.clone();
        let mut z = Zip { out: tx, at: 0, central: Vec::new(), files: 0 };
        if let Err(e) = z.write(&app, &folder, tops) {
            let _ = fail.blocking_send(Err(e));
        }
    });
    futures_util::stream::unfold((rx, moving), |(mut rx, moving)| async move {
        let b = rx.recv().await?;
        moving.sent(b.as_ref().map_or(0, Bytes::len));
        Some((b, (rx, moving)))
    })
}

struct Zip {
    out: mpsc::Sender<io::Result<Bytes>>,
    at: u64,
    central: Vec<u8>,
    files: u64,
}

const BIG: u64 = 0xffff_ffff;

impl Zip {
    fn send(&mut self, b: Vec<u8>) -> io::Result<()> {
        self.at += b.len() as u64;
        self.out.blocking_send(Ok(b.into())).map_err(|_| io::ErrorKind::BrokenPipe.into())
    }

    fn write(&mut self, app: &Arc<App>, folder: &str, tops: Vec<Entry>) -> io::Result<()> {
        let mut missing = String::new();
        // One directory is what everything goes into. Next to others, the note is on its own.
        let beside = match &tops[..] {
            [one] if one.kind == Kind::Dir => format!("{}/", one.name),
            _ => String::new(),
        };
        let mut todo = Vec::new();
        let mut inside = tops;
        let (mut at, mut taken) = (String::new(), HashSet::new());
        loop {
            // Files first, then directories in order.
            inside.sort_by_key(|e| e.kind == Kind::Dir);
            let mut dirs = Vec::new();
            for e in inside {
                // Things that were found in several places can have the same name.
                let name = if at.is_empty() { another(&e.name, &mut taken) } else { e.name };
                if at == beside {
                    taken.insert(name::key(&name));
                }
                let path = format!("{at}{name}");
                let Some(hash) = e.content else {
                    dirs.push((e.id, path));
                    continue;
                };
                match whole(app, folder, &hash) {
                    Some(data) => self.item(&path, e.size as u64, e.mtime, data)?,
                    None => missing += &format!("{path}\r\n"),
                }
            }
            todo.extend(dirs.into_iter().rev());
            let Some((id, path)) = todo.pop() else { break };
            at = format!("{path}/");
            inside = app.db.read(|c| index::live_children(c, folder, Some(&id))).map_err(io::Error::other)?;
            if inside.is_empty() {
                self.item(&at, 0, 0, std::iter::empty())?;
            }
        }
        if !missing.is_empty() {
            let text = format!(
                "These files were changing or damaged on the server, so they are not in this zip:\r\n\r\n{missing}"
            );
            let n = text.len() as u64;
            let note = format!("{beside}{}", another("Not included.txt", &mut taken));
            self.item(&note, n, trove_core::time::now_ms(), std::iter::once(Ok(text.into())))?;
        }
        self.end()
    }

    fn item(
        &mut self,
        name: &str,
        size: u64,
        mtime: i64,
        data: impl Iterator<Item = io::Result<Vec<u8>>>,
    ) -> io::Result<()> {
        let (date, time) = dos_time(mtime);
        let start = self.at;
        let big = size >= BIG;
        let version: u16 = if big { 45 } else { 20 };
        // Bit 3: checksum and sizes follow the data. Bit 11: the name is UTF-8.
        let flags: u16 = if name.ends_with('/') { 1 << 11 } else { 1 << 3 | 1 << 11 };
        let mut h = Vec::with_capacity(30 + name.len());
        h.extend(0x0403_4b50u32.to_le_bytes());
        for v in [version, flags, 0, time, date] {
            h.extend(v.to_le_bytes());
        }
        h.extend([0; 12]);
        h.extend((name.len() as u16).to_le_bytes());
        h.extend(0u16.to_le_bytes());
        h.extend(name.as_bytes());
        self.send(h)?;
        let mut crc = crc32fast::Hasher::new();
        let mut sent = 0u64;
        for d in data {
            let d = d?;
            crc.update(&d);
            sent += d.len() as u64;
            self.send(d)?;
        }
        if sent != size {
            return Err(io::Error::other("a file has another size than recorded"));
        }
        let crc = crc.finalize();
        if flags & 1 << 3 != 0 {
            let mut d = 0x0807_4b50u32.to_le_bytes().to_vec();
            d.extend(crc.to_le_bytes());
            for _ in 0..2 {
                if big { d.extend(size.to_le_bytes()) } else { d.extend((size as u32).to_le_bytes()) }
            }
            self.send(d)?;
        }
        let far = start >= BIG;
        let mut extra = Vec::new();
        if big || far {
            extra.extend(1u16.to_le_bytes());
            extra.extend((u16::from(big) * 16 + u16::from(far) * 8).to_le_bytes());
            if big {
                extra.extend(size.to_le_bytes());
                extra.extend(size.to_le_bytes());
            }
            if far {
                extra.extend(start.to_le_bytes());
            }
        }
        let c = &mut self.central;
        c.extend(0x0201_4b50u32.to_le_bytes());
        // Made on Unix, so that the permissions below count.
        let needs: u16 = if big || far { 45 } else { 20 };
        for v in [3 << 8 | needs, needs, flags, 0, time, date] {
            c.extend(v.to_le_bytes());
        }
        c.extend(crc.to_le_bytes());
        for _ in 0..2 {
            c.extend((size.min(BIG) as u32).to_le_bytes());
        }
        c.extend((name.len() as u16).to_le_bytes());
        c.extend((extra.len() as u16).to_le_bytes());
        c.extend([0; 6]);
        let mode: u32 = if name.ends_with('/') { 0o40755 << 16 | 0x10 } else { 0o100_644 << 16 };
        c.extend(mode.to_le_bytes());
        c.extend((start.min(BIG) as u32).to_le_bytes());
        c.extend(name.as_bytes());
        c.extend(extra);
        self.files += 1;
        Ok(())
    }

    fn end(&mut self) -> io::Result<()> {
        let (start, n) = (self.at, self.files);
        let central = std::mem::take(&mut self.central);
        let size = central.len() as u64;
        self.send(central)?;
        let mut e = Vec::new();
        if start >= BIG || size >= BIG || n >= 0xffff {
            let here = self.at;
            e.extend(0x0606_4b50u32.to_le_bytes());
            e.extend(44u64.to_le_bytes());
            e.extend((3u16 << 8 | 45).to_le_bytes());
            e.extend(45u16.to_le_bytes());
            e.extend([0; 8]);
            for v in [n, n, size, start] {
                e.extend(v.to_le_bytes());
            }
            e.extend(0x0706_4b50u32.to_le_bytes());
            e.extend(0u32.to_le_bytes());
            e.extend(here.to_le_bytes());
            e.extend(1u32.to_le_bytes());
        }
        e.extend(0x0605_4b50u32.to_le_bytes());
        e.extend([0; 4]);
        for _ in 0..2 {
            e.extend((n.min(0xffff) as u16).to_le_bytes());
        }
        e.extend((size.min(BIG) as u32).to_le_bytes());
        e.extend((start.min(BIG) as u32).to_le_bytes());
        e.extend([0; 2]);
        self.send(e)
    }
}

/// A name that is not taken yet: `a.txt`, then `a (2).txt`.
fn another(wanted: &str, taken: &mut HashSet<String>) -> String {
    let (stem, ext) = match wanted.rfind('.') {
        Some(i) if i > 0 => wanted.split_at(i),
        _ => (wanted, ""),
    };
    let mut out = wanted.to_string();
    let mut n = 2;
    while !taken.insert(name::key(&out)) {
        out = format!("{stem} ({n}){ext}");
        n += 1;
    }
    out
}

/// Date and time as zip files have them: local without a zone, in steps of two seconds, from 1980.
fn dos_time(ms: i64) -> (u16, u16) {
    let t = trove_core::time::format(ms);
    let n = |a: usize, b: usize| t.get(a..b).and_then(|s| s.parse::<u16>().ok()).unwrap_or(0);
    let year = n(0, 4);
    if !(1980..=2107).contains(&year) {
        return (1 << 5 | 1, 0);
    }
    ((year - 1980) << 9 | n(5, 7) << 5 | n(8, 10), n(11, 13) << 11 | n(14, 16) << 5 | (n(17, 19) / 2))
}
