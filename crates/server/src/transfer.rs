//! Moving file data, and the sync feed (docs/protocol.md §4 to §6, docs/storage.md §3, §4).

use crate::{
    app::{App, Later as Log, lock},
    auth,
    db::Tx,
    error::{ApiError, Code, Result},
    event::Event,
    files::{entry_json, entry_of, folder_of, make_dirs, split_path, start, together, version, viewable},
    guard,
    http::{Body, Out, Response, blocking, full, json_reply, percent_encode},
    index::{self, Commit, Entry, available, live_at},
    library::Msg,
    meter::Moving,
    ops::{Call, Later},
    shares,
    shelf::{self, Place, locate, part},
};
use bytes::{Buf, Bytes, BytesMut};
use futures_util::{Stream, StreamExt, TryStreamExt, stream};
use http_body_util::{BodyExt, StreamBody};
use hyper::{StatusCode, body::Frame, header::HeaderValue};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fs::File,
    io,
    os::unix::fs::FileExt,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::OwnedSemaphorePermit;
use trove_core::{
    frame,
    hash::{BLOCK_SIZE, Hash, MAX_FILE_SIZE, block_count, block_hash, block_len, content_hash},
    id,
    proto::{Data, Kind, UploadNeed, UploadRequest, UploadResponse},
};
use trove_engine::{
    fs::{Fs, STAGING},
    realfs::RealFs,
};

/// Reads exactly one block, or fails.
fn read_block(f: &File, size: u64, position: u64) -> io::Result<Vec<u8>> {
    let mut buf = vec![0; block_len(size, position)];
    f.read_exact_at(&mut buf, position * BLOCK_SIZE as u64)?;
    Ok(buf)
}

fn room(app: &App, disk: &RealFs, bytes: u64) -> Result<()> {
    let (free, total) = disk.free_bytes()?;
    if free < app.config().min_free(total) || free < bytes {
        return Err(ApiError::of(Code::DiskFull));
    }
    Ok(())
}

// Uploads -------------------------------------------------------------------------

fn bit(done: &[u8], i: usize) -> bool {
    done.get(i / 8).is_some_and(|b| b >> (i % 8) & 1 == 1)
}
fn set_bit(done: &mut [u8], i: usize) {
    done[i / 8] |= 1 << (i % 8);
}
fn missing(done: &[u8], n: usize) -> Vec<(u32, u32)> {
    let mut out: Vec<(u32, u32)> = Vec::new();
    for i in (0..n).filter(|i| !bit(done, *i)) {
        match out.last_mut() {
            Some((_, end)) if *end + 1 == i as u32 => *end = i as u32,
            _ => out.push((i as u32, i as u32)),
        }
    }
    out
}

fn upload_row(c: &Connection, folder: &str, hash: &Hash) -> Result<Option<(Vec<u8>, bool)>> {
    let mut q =
        c.prepare_cached("SELECT done, complete FROM upload WHERE folder_id=?1 AND content_hash=?2")?;
    Ok(q.query_row(params![folder, hash.as_bytes()], |r| Ok((r.get(0)?, r.get(1)?))).optional()?)
}

pub fn begin_uploads(call: Call, mut body: Body) -> Later<Response> {
    Box::pin(async move {
        let req: UploadRequest = body.json(40 << 20).await?;
        let v = blocking(move || begin(&call, req)).await?;
        Ok(json_reply(200, &serde_json::to_value(v)?))
    })
}

fn begin(call: &Call, req: UploadRequest) -> Result<UploadResponse> {
    if req.contents.len() > 1000 {
        return Err(ApiError::invalid("contents holds at most 1,000 items"));
    }
    for u in &req.contents {
        if u.size > MAX_FILE_SIZE {
            return Err(ApiError::new(Code::TooLarge, "A file can be at most 2 TiB."));
        }
        if u.blocks.len() as u64 != block_count(u.size) || content_hash(u.size, &u.blocks) != u.content_hash {
            return Err(ApiError::invalid(format!(
                "size, blocks and content_hash do not agree for {}",
                u.content_hash
            )));
        }
    }
    let (app, folder) = (&call.app, call.need("folder_id"));
    let disk = app.disk(folder)?;
    // How each content stands: ready, begun before, or new.
    let known: Vec<Option<Option<Vec<u8>>>> = app.db.read(|c| {
        req.contents
            .iter()
            .map(|u| {
                if available(c, folder, &u.content_hash)? {
                    return Ok(Some(None));
                }
                Ok(upload_row(c, folder, &u.content_hash)?.map(|(done, _)| Some(done)))
            })
            .collect::<Result<_>>()
    })?;
    let fresh: u64 = req.contents.iter().zip(&known).filter(|(_, k)| k.is_none()).map(|(u, _)| u.size).sum();
    if fresh > 0 {
        room(app, &disk, fresh)?;
    }
    let started = Instant::now();
    let mut answers = Vec::with_capacity(req.contents.len());
    let mut rows = Vec::new();
    for (u, k) in req.contents.iter().zip(known) {
        let n = u.blocks.len();
        let needed = match k {
            Some(None) => vec![],
            Some(Some(done)) => missing(&done, n),
            None => {
                let mut done = vec![0u8; n.div_ceil(8)];
                if n == 0 {
                    disk.open_write(&part(&u.content_hash))?;
                } else if n > 1 {
                    reuse(app, folder, &disk, u, &mut done, started)?;
                }
                let needed = missing(&done, n);
                rows.push((u, done, needed.is_empty()));
                needed
            }
        };
        answers.push(UploadNeed { content_hash: u.content_hash, needed });
    }
    let complete = rows.iter().any(|r| r.2);
    if complete {
        disk.sync_dir(STAGING)?;
    }
    if !rows.is_empty() {
        app.db.write_at(call.now, call.actor.clone(), |tx| {
            for (u, done, complete) in &rows {
                index::put_content(tx.c, &u.content_hash, u.size, &u.blocks)?;
                tx.c.prepare_cached("INSERT OR IGNORE INTO upload VALUES (?1,?2,?3,?4,?5)")?
                    .execute(params![folder, u.content_hash.as_bytes(), done, complete, tx.now])?;
            }
            Ok(())
        })?;
    }
    if complete && let Some(h) = app.handle(folder) {
        h.send(Msg::Arrived);
    }
    Ok(UploadResponse { uploads: answers })
}

/// Fills in blocks that the folder already has in some other file.
fn reuse(
    app: &App,
    folder: &str,
    disk: &RealFs,
    u: &trove_core::proto::UploadContent,
    done: &mut [u8],
    started: Instant,
) -> Result<()> {
    let found: Vec<(usize, Hash, i64)> = app.db.read(|c| {
        let mut q =
            c.prepare_cached("SELECT content_hash, position FROM block WHERE folder_id=?1 AND hash=?2")?;
        let mut out = Vec::new();
        for (i, b) in u.blocks.iter().enumerate() {
            let row = q
                .query_row(params![folder, b.as_bytes()], |r| Ok((index::hash_col(r, 0)?, r.get(1)?)))
                .optional()?;
            if let Some((Some(h), p)) = row {
                out.push((i, h, p));
            }
        }
        Ok(out)
    })?;
    if found.is_empty() {
        return Ok(());
    }
    let mut open: HashMap<Hash, Option<(File, u64)>> = HashMap::new();
    let to = disk.open_write(&part(&u.content_hash))?;
    for (i, h, p) in found {
        // The sender is waiting. What has not been found by now is quicker to send.
        if started.elapsed() > Duration::from_secs(45) {
            break;
        }
        if !open.contains_key(&h) {
            if open.len() >= 32 {
                open.clear();
            }
            let place = app.db.read(|c| {
                let size = index::content(c, &h)?.map(|(s, _)| s);
                Ok(locate(disk, c, folder, &h)?.zip(size))
            })?;
            open.insert(h, place.and_then(|(p, size)| Some((disk.open_file(&p.path).ok()?, size))));
        }
        let Some(Some((from, size))) = open.get(&h) else { continue };
        let Ok(data) = read_block(from, *size, p as u64) else { continue };
        if data.len() != block_len(u.size, i as u64) || block_hash(&data) != u.blocks[i] {
            continue;
        }
        put_block(from, p as u64, &to, i as u64, &data)?;
        set_bit(done, i);
    }
    to.sync_data()?;
    Ok(())
}

/// Copies a block, sharing the space on file systems that can.
fn put_block(from: &File, p: u64, to: &File, i: u64, data: &[u8]) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let (mut a, mut b) = (p * BLOCK_SIZE as u64, i * BLOCK_SIZE as u64);
        let mut left = data.len();
        while left > 0 {
            match rustix::fs::copy_file_range(from, Some(&mut a), to, Some(&mut b), left) {
                Ok(n) if n > 0 => left -= n,
                _ => break,
            }
        }
        if left == 0 {
            return Ok(());
        }
    }
    let _ = (from, p);
    to.write_all_at(data, i * BLOCK_SIZE as u64)
}

/// A content that is being received by this request.
struct Receiving {
    size: u64,
    blocks: Vec<Hash>,
    done: Vec<u8>,
    complete: bool,
    file: Option<Arc<File>>,
    got: Vec<usize>,
}

struct Piece {
    content: Hash,
    position: usize,
    data: Bytes,
}

pub fn upload_blocks(call: Call, mut body: Body) -> Later<Response> {
    Box::pin(async move {
        let app = call.app.clone();
        let _busy = app.busy();
        let moving = app.db.meter.moving(&call.actor);
        let folder = call.need("folder_id").to_string();
        let disk = {
            let (app, folder) = (app.clone(), folder.clone());
            blocking(move || {
                let disk = app.disk(&folder)?;
                room(&app, &disk, 0)?;
                Ok(disk)
            })
            .await?
        };
        let Some(mut inner) = body.inner.take() else { return Err(ApiError::invalid("There is no data")) };
        let contents: Arc<Mutex<HashMap<Hash, Receiving>>> = Arc::default();
        let mut buf = BytesMut::new();
        let mut pieces: Vec<Piece> = Vec::new();
        let mut pending = 0;
        let mut writing: VecDeque<tokio::task::JoinHandle<Result<()>>> = VecDeque::new();
        let mut ended = false;
        // Memory for the data on its way is shared by all uploads. One block at a time is always allowed.
        let mut held: Option<OwnedSemaphorePermit> = None;
        while !ended {
            // One frame, as far as it has arrived.
            let want = if buf.len() < frame::HEADER {
                frame::HEADER
            } else {
                let len = u32::from_le_bytes(buf[36..40].try_into().expect("4 bytes")) as usize;
                if len == 0 || len > BLOCK_SIZE {
                    return Err(ApiError::invalid("A frame must hold 1 byte to 4 MiB"));
                }
                frame::HEADER + len
            };
            if buf.len() >= want && want > frame::HEADER {
                let mut f = buf.split_to(want).freeze();
                let content = Hash::from_slice(&f[..32]).expect("32 bytes");
                let position = u32::from_le_bytes(f[32..36].try_into().expect("4 bytes")) as usize;
                f.advance(frame::HEADER);
                pending += f.len();
                pieces.push(Piece { content, position, data: f });
            } else {
                if held.is_none() {
                    let n = (BLOCK_SIZE + (1 << 20)) as u32;
                    let waiting = app.db.meter.waiting();
                    let p = app.transfer.clone().acquire_many_owned(n).await;
                    drop(waiting);
                    held = Some(p.map_err(|_| ApiError::new(Code::Internal, "The server is stopping"))?);
                }
                let next = tokio::time::timeout(Duration::from_secs(120), inner.frame()).await;
                match next {
                    Ok(Some(Ok(f))) => {
                        if let Ok(d) = f.into_data() {
                            moving.received(d.len());
                            buf.reserve(want.saturating_sub(buf.len()));
                            buf.extend_from_slice(&d);
                        }
                    }
                    Ok(None) if buf.is_empty() => ended = true,
                    Ok(None) => return Err(ApiError::invalid("The last frame is cut short")),
                    Ok(Some(Err(e))) => {
                        return Err(ApiError::invalid(format!("The request was cut short: {e}")));
                    }
                    Err(_) => return Err(ApiError::invalid("No data arrived for 2 minutes")),
                }
            }
            // Small files are written together.
            if pending >= 1 << 20 || pieces.len() >= 1000 || (ended && !pieces.is_empty()) {
                pending = 0;
                let batch = std::mem::take(&mut pieces);
                let permit = held.take();
                let (app, folder, disk, contents) =
                    (app.clone(), folder.clone(), disk.clone(), contents.clone());
                writing.push_back(tokio::task::spawn_blocking(move || {
                    let r = write_pieces(&app, &folder, &disk, &contents, batch);
                    drop(permit);
                    r
                }));
                while writing.len() >= 4 || (ended && !writing.is_empty()) {
                    finished(writing.pop_front().expect("not empty")).await?;
                }
            }
        }
        while let Some(w) = writing.pop_front() {
            finished(w).await?;
        }
        blocking(move || {
            let contents = std::mem::take(&mut *lock(&contents));
            commit_blocks(&call, &folder, &disk, contents)
        })
        .await?;
        Ok(json_reply(200, &json!({})))
    })
}

async fn finished(w: tokio::task::JoinHandle<Result<()>>) -> Result<()> {
    w.await.unwrap_or_else(|e| Err(ApiError::new(Code::Internal, format!("A task failed: {e}"))))
}

fn write_pieces(
    app: &App,
    folder: &str,
    disk: &RealFs,
    contents: &Mutex<HashMap<Hash, Receiving>>,
    batch: Vec<Piece>,
) -> Result<()> {
    for p in batch {
        let expected = {
            let mut all = lock(contents);
            if let std::collections::hash_map::Entry::Vacant(v) = all.entry(p.content) {
                let found = app.db.read(|c| {
                    let row = upload_row(c, folder, &p.content)?;
                    Ok(row.zip(index::content(c, &p.content)?))
                })?;
                let Some(((done, complete), (size, blocks))) = found else {
                    // It may have been finished and put in its place by another request.
                    if app.db.read(|c| available(c, folder, &p.content))? {
                        continue;
                    }
                    return Err(ApiError::new(
                        Code::NotFound,
                        format!("There is no upload of {}.", p.content),
                    )
                    .hint("Call begin_uploads first, and again after a server restart."));
                };
                v.insert(Receiving { size, blocks, done, complete, file: None, got: vec![] });
            }
            let r = &all[&p.content];
            if r.complete || bit(&r.done, p.position) {
                continue;
            }
            match r.blocks.get(p.position) {
                Some(b) if block_len(r.size, p.position as u64) == p.data.len() => *b,
                _ => return Err(ApiError::invalid("A frame has the wrong position or length")),
            }
        };
        if block_hash(&p.data) != expected {
            return Err(ApiError::of(Code::BlockMismatch));
        }
        let open = lock(contents).get(&p.content).and_then(|r| r.file.clone());
        let file = match open {
            Some(f) => f,
            None => {
                let f = Arc::new(disk.open_write(&part(&p.content))?);
                lock(contents).get_mut(&p.content).expect("just added").file.get_or_insert(f).clone()
            }
        };
        file.write_all_at(&p.data, p.position as u64 * BLOCK_SIZE as u64)?;
        let mut all = lock(contents);
        let r = all.get_mut(&p.content).expect("just added");
        r.got.push(p.position);
        // Thousands of small files must not mean thousands of open ones.
        if r.blocks.len() == 1 {
            r.file = None;
        }
    }
    Ok(())
}

fn commit_blocks(call: &Call, folder: &str, disk: &RealFs, contents: HashMap<Hash, Receiving>) -> Result<()> {
    let touched: Vec<(Hash, Receiving)> = contents.into_iter().filter(|(_, r)| !r.got.is_empty()).collect();
    if touched.is_empty() {
        return Ok(());
    }
    // Nothing counts as received before it is safely on disk. Flushing many files at once lets the
    // file system do them together.
    let next = AtomicUsize::new(0);
    let failed: Mutex<Option<io::Error>> = Mutex::new(None);
    std::thread::scope(|s| {
        for _ in 0..touched.len().min(16) {
            s.spawn(|| {
                while let Some((h, r)) = touched.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let done = match &r.file {
                        Some(f) => f.sync_data(),
                        None => disk.open_write(&part(h)).and_then(|f| f.sync_data()),
                    };
                    if let Err(e) = done {
                        *lock(&failed) = Some(e);
                    }
                }
            });
        }
    });
    if let Some(e) = lock(&failed).take() {
        return Err(e.into());
    }
    disk.sync_dir(STAGING)?;
    let (complete, _) = call.app.db.write_at(call.now, call.actor.clone(), |tx| {
        let mut any = false;
        for (h, r) in &touched {
            // Another request may have added blocks of the same file.
            let Some((mut done, complete)) = upload_row(tx.c, folder, h)? else { continue };
            if complete {
                continue;
            }
            r.got.iter().for_each(|i| set_bit(&mut done, *i));
            let all = missing(&done, r.blocks.len()).is_empty();
            tx.c.prepare_cached("UPDATE upload SET done=?3, complete=?4, touched_at=?5 WHERE folder_id=?1 AND content_hash=?2")?
                .execute(params![folder, h.as_bytes(), done, all, tx.now])?;
            if all {
                crate::upload::index_blocks(tx.c, folder, h, &r.blocks)?;
                any = true;
            }
        }
        Ok(any)
    })?;
    if complete && let Some(h) = call.app.handle(folder) {
        h.send(Msg::Arrived);
    }
    Ok(())
}

pub fn submit_ops(call: Call, mut body: Body) -> Later<Response> {
    Box::pin(async move {
        let bytes = body.bytes(40 << 20).await?;
        let answer = blocking(move || {
            let device = call.who().device_id.clone();
            let batch = crate::sync::parse(&bytes)?;
            // In the browser, people are asked before they delete or replace anything, and nothing tries again.
            let mut guard = match call.who().kind.as_str() {
                "sync" => {
                    Some(guard::look(&call.app, call.need("folder_id"), &device, &batch.ops, call.now)?)
                }
                _ => None,
            };
            let (answer, fx) = call.app.db.write_at(call.now, call.actor.clone(), |tx| {
                let f = folder_of(&call, tx.c)?;
                crate::sync::submit_guarded(tx, f, &device, &bytes, &batch, &mut guard)
            })?;
            if let Some(g) = guard {
                g.done(&call.app);
            }
            call.app.after(fx);
            Ok(answer)
        })
        .await?;
        Ok(crate::http::reply(200, "application/json", answer))
    })
}

/// Creates or replaces one file from a request body.
pub fn upload_file(call: Call, mut body: Body) -> Later<Response> {
    Box::pin(async move {
        let app = call.app.clone();
        let _busy = app.busy();
        let moving = app.db.meter.moving(&call.actor);
        let folder = call.need("folder_id").to_string();
        let parts = split_path(call.need("path"))?;
        if parts.is_empty() {
            return Err(ApiError::invalid("path must name a file"));
        }
        let size: u64 = body.header("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
        if size > MAX_FILE_SIZE {
            return Err(ApiError::new(Code::TooLarge, "A file can be at most 2 TiB."));
        }
        let temp = format!("{STAGING}/put-{}.part", id::new("", call.now));
        let (disk, file) = {
            let (app, folder, temp) = (app.clone(), folder.clone(), temp.clone());
            blocking(move || {
                let disk = app.disk(&folder)?;
                room(&app, &disk, size)?;
                let f = Arc::new(disk.open_write(&temp)?);
                Ok((disk, f))
            })
            .await?
        };
        // Whatever happens from here on, the temporary file goes.
        let _gone = Temp(disk.clone(), temp.clone());
        let (mut size, mut blocks) = (0u64, Vec::new());
        let mut buf = BytesMut::new();
        let mut inner = body.inner.take();
        let mut permit = None;
        loop {
            let next = match &mut inner {
                None => None,
                Some(b) => match tokio::time::timeout(Duration::from_secs(120), b.frame()).await {
                    Ok(Some(Ok(f))) => Some(f),
                    Ok(None) => None,
                    Ok(Some(Err(e))) => {
                        return Err(ApiError::invalid(format!("The upload was cut short: {e}")));
                    }
                    Err(_) => return Err(ApiError::invalid("No data arrived for 2 minutes")),
                },
            };
            let last = next.is_none();
            if let Some(d) = next.and_then(|f| f.into_data().ok()) {
                moving.received(d.len());
                if permit.is_none() {
                    let _waiting = app.db.meter.waiting();
                    permit =
                        app.transfer.clone().acquire_many_owned((BLOCK_SIZE + (1 << 20)) as u32).await.ok();
                }
                buf.extend_from_slice(&d);
            }
            while buf.len() >= BLOCK_SIZE || (last && !buf.is_empty()) {
                let data = buf.split_to(buf.len().min(BLOCK_SIZE)).freeze();
                let (f, at) = (file.clone(), size);
                size += data.len() as u64;
                if size > MAX_FILE_SIZE {
                    return Err(ApiError::new(Code::TooLarge, "A file can be at most 2 TiB."));
                }
                blocks.push(
                    blocking(move || {
                        f.write_all_at(&data, at)?;
                        Ok(block_hash(&data))
                    })
                    .await?,
                );
                permit = None;
            }
            if last {
                break;
            }
        }
        let hash = content_hash(size, &blocks);
        let mut idem = body.idem.take();
        if let Some(i) = &mut idem {
            i.hash.update(hash.as_bytes());
        }
        let v = blocking(move || {
            file.sync_all()?;
            let data = Data { size, mtime: call.now, content_hash: hash, blocks };
            let v = put_file(&call, idem, &disk, &temp, &data)?;
            Ok(v)
        })
        .await?;
        Ok(json_reply(200, &v))
    })
}

struct Temp(Arc<RealFs>, String);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = self.0.remove(&self.1);
    }
}

/// Commits a file that is complete at `temp`.
pub fn put_file(
    call: &Call,
    idem: Option<crate::http::Idem>,
    disk: &RealFs,
    temp: &str,
    data: &Data,
) -> Result<Value> {
    let (v, _) = crate::http::write(call, idem, |call, tx| {
        let parts = split_path(call.need("path"))?;
        let (name, dirs) = parts.split_last().ok_or_else(|| ApiError::invalid("path must name a file"))?;
        let f = folder_of(call, tx.c)?;
        let base = call.hash("base_content");
        // Beside a single shared file there is no place for a conflict copy.
        let only = call.scope.as_ref().and_then(|s| s.one_file()).cloned();
        let top = match &only {
            Some(e) if !dirs.is_empty() || trove_core::name::key(name) != trove_core::name::key(&e.name) => {
                return Err(ApiError::invalid("Only this one file is shared with you"));
            }
            Some(e) if base != e.content => {
                return Err(ApiError::invalid(
                    "The file was changed in the meantime. Look at it again first",
                ));
            }
            Some(e) => e.parent.clone(),
            None => start(call, tx.c, &parts)?,
        };
        index::put_content(tx.c, &data.content_hash, data.size, &data.blocks)?;
        if !available(tx.c, &f.id, &data.content_hash)? {
            shelf::store(disk, tx.c, &f.id, temp, &data.content_hash, tx.now)?;
        }
        crate::upload::index_blocks(tx.c, &f.id, &data.content_hash, &data.blocks)?;
        let mut commit = Commit::new(tx, f)?;
        let parent = make_dirs(&mut commit, top, dirs)?;
        let there = match only {
            Some(e) => Some(e),
            None => live_at(commit.tx.c, &commit.folder.id, parent.as_deref(), name)?,
        };
        if there.as_ref().is_some_and(|e| e.kind == Kind::Dir) {
            return Err(ApiError::new(Code::NameTaken, format!("{name:?} is a directory.")));
        }
        let r = match there {
            Some(e) if base.is_some() && e.content == base => {
                commit.modify(e, &base.expect("just checked"), data)?
            }
            _ => commit.create(&id::new("ent_", call.now), Kind::File, parent, name, Some(data))?,
        };
        let e = index::entry(tx.c, &r.entry_id)?.ok_or_else(|| ApiError::not_found("file"))?;
        let mut v = json!({"status": r.status, "entry": entry_json(tx.c, call.scope.as_ref(), &e)?});
        if let Some(c) = r.copy_id.as_deref().map(|c| index::entry(tx.c, c)).transpose()?.flatten() {
            v["copy"] = entry_json(tx.c, call.scope.as_ref(), &c)?;
        }
        Ok(v)
    })?;
    Ok(v)
}

// Downloads -----------------------------------------------------------------------

/// A content that is ready to be sent.
struct Ready {
    file: Arc<File>,
    size: u64,
    blocks: Arc<Vec<Hash>>,
}

/// Opens a content wherever the folder has it.
fn open(app: &App, folder: &str, hash: &Hash) -> Result<Ready> {
    let disk = app.disk(folder)?;
    // The worker may move the file between looking and opening. A new file has left staging/ before the
    // database says so, and on a busy hard disk flushing in between can take seconds. The one that it
    // replaced is then neither where the database has it nor known to be an old version.
    let (start, mut nap) = (Instant::now(), Duration::from_millis(5));
    loop {
        let found = app.db.read(|c| {
            let Some(k) = index::content(c, hash)? else { return Ok(None) };
            let place = locate(&*disk, c, folder, hash)?;
            let wait =
                place.is_some() || index::available(c, folder, hash)? || index::on_its_way(c, folder, hash)?;
            Ok(wait.then_some((place, k)))
        })?;
        let Some((place, (size, blocks))) = found else { break };
        if let Some(Place { path, .. }) = place
            && let Ok(f) = disk.open_file(&path)
            && f.metadata().is_ok_and(|m| m.is_file() && m.len() == size)
        {
            return Ok(Ready { file: Arc::new(f), size, blocks: Arc::new(blocks) });
        }
        if start.elapsed() > Duration::from_secs(5) {
            break;
        }
        std::thread::sleep(nap);
        nap = (nap * 2).min(Duration::from_millis(200));
    }
    // Another program changed it, or the disk damaged it. A comparison will tell.
    if let Some(h) = app.handle(folder) {
        h.send(Msg::Compare);
    }
    Err(ApiError::new(Code::NotFound, "The server does not have this content at the moment.")
        .hint("If the file was just changed on the server, try again in a few seconds."))
}

fn body_of(s: impl Stream<Item = io::Result<Bytes>> + Send + 'static) -> Out {
    StreamBody::new(s.map_ok(Frame::data)).boxed_unsync()
}

/// The bytes from `start` to before `end`, each block checked before it goes out.
fn bytes_of(
    app: &Arc<App>,
    folder: &str,
    moving: Moving,
    r: Ready,
    start: u64,
    end: u64,
) -> impl Stream<Item = io::Result<Bytes>> + Send + 'static {
    let busy = app.busy();
    let (app, folder) = (app.clone(), folder.to_string());
    let ahead = app.machine.read_ahead();
    let b = BLOCK_SIZE as u64;
    let (first, last) = (start / b, if end > start { end.div_ceil(b) } else { start / b });
    let r = Arc::new(r);
    stream::iter(first..last)
        .map(move |i| {
            let (r, app, folder) = (r.clone(), app.clone(), folder.clone());
            async move {
                let read = tokio::task::spawn_blocking(move || {
                    let data = read_block(&r.file, r.size, i);
                    if let Ok(d) = data
                        && block_hash(&d) == r.blocks[i as usize]
                    {
                        let from = start.saturating_sub(i * b) as usize;
                        let to = (end - i * b).min(d.len() as u64) as usize;
                        return Ok(Bytes::from(d).slice(from..to));
                    }
                    if let Some(h) = app.handle(&folder) {
                        h.send(Msg::Compare);
                    }
                    Err(io::Error::other("the file changed or is damaged"))
                });
                read.await.unwrap_or_else(|e| Err(io::Error::other(e)))
            }
        })
        .buffered(ahead)
        .inspect(move |d| {
            let _ = &busy;
            moving.sent(d.as_ref().map_or(0, Bytes::len));
        })
}

/// `bytes=0-99` as start and end, or an error if nothing of it exists. Several ranges are answered with everything.
fn range(h: Option<&str>, size: u64) -> std::result::Result<Option<(u64, u64)>, ()> {
    let Some(r) = h.and_then(|h| h.strip_prefix("bytes=")).filter(|r| !r.contains(',')) else {
        return Ok(None);
    };
    let Some((a, b)) = r.split_once('-') else { return Ok(None) };
    let (a, b) = (a.trim(), b.trim());
    let (start, end) = match (a.parse::<u64>(), b.parse::<u64>()) {
        (Ok(a), Ok(b)) if a <= b => (a, b.saturating_add(1).min(size)),
        (Ok(a), Err(_)) if b.is_empty() => (a, size),
        (Err(_), Ok(n)) if a.is_empty() => (size.saturating_sub(n), size),
        _ => return Ok(None),
    };
    if start >= size || start >= end { Err(()) } else { Ok(Some((start, end))) }
}

/// Answers with a content, or the part of it that was asked for. Also returns how many bytes that is.
fn send(
    app: &Arc<App>,
    who: &crate::event::Actor,
    folder: &str,
    hash: &Hash,
    ready: Ready,
    body: &Body,
) -> Result<(Response, u64, u64)> {
    let size = ready.size;
    let tag = format!("\"{hash}\"");
    if body.header("if-none-match") == Some(&tag) {
        let mut r = Response::new(full(""));
        *r.status_mut() = StatusCode::NOT_MODIFIED;
        return Ok((r, 0, 0));
    }
    let asked = body.header("range").filter(|_| body.header("if-range").is_none_or(|t| t == tag));
    let mut r = Response::new(full(""));
    let (start, end) = match range(asked, size) {
        Ok(None) => (0, size),
        Ok(Some((a, b))) => {
            *r.status_mut() = StatusCode::PARTIAL_CONTENT;
            put(&mut r, "content-range", &format!("bytes {a}-{}/{size}", b - 1));
            (a, b)
        }
        Err(()) => {
            *r.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
            put(&mut r, "content-range", &format!("bytes */{size}"));
            return Ok((r, 0, 0));
        }
    };
    *r.body_mut() = body_of(bytes_of(app, folder, app.db.meter.moving(who), ready, start, end));
    put(&mut r, "content-length", &(end - start).to_string());
    put(&mut r, "etag", &tag);
    put(&mut r, "accept-ranges", "bytes");
    put(&mut r, "content-type", "application/octet-stream");
    put(&mut r, "cache-control", "private, no-cache");
    Ok((r, start, end - start))
}

fn put(r: &mut Response, name: &'static str, value: &str) {
    if let Ok(v) = HeaderValue::from_str(value) {
        r.headers_mut().insert(name, v);
    }
}

pub fn get_content(call: Call, body: Body) -> Later<Response> {
    Box::pin(async move {
        let hash = call
            .hash("content_hash")
            .ok_or_else(|| ApiError::invalid("content_hash must be 64 hexadecimal digits"))?;
        let folder = call.need("folder_id").to_string();
        let app = call.app.clone();
        let ready = blocking(move || open(&app, &folder, &hash)).await?;
        let (r, start, bytes) = send(&call.app, &call.actor, call.need("folder_id"), &hash, ready, &body)?;
        call.app.log(Log::Pulled {
            actor: call.actor.clone(),
            folder: call.need("folder_id").into(),
            entries: 0,
            files: u64::from(start == 0),
            bytes,
            cursor: None,
        });
        Ok(r)
    })
}

pub fn fetch_contents(call: Call, mut body: Body) -> Later<Response> {
    Box::pin(async move {
        #[derive(serde::Deserialize)]
        struct Ask {
            contents: Vec<Hash>,
        }
        let ask: Ask = body.json(1 << 20).await?;
        if ask.contents.len() > 1000 {
            return Err(ApiError::invalid("contents holds at most 1,000 hashes"));
        }
        let (app, folder) = (call.app.clone(), call.need("folder_id").to_string());
        {
            let (app, folder) = (app.clone(), folder.clone());
            blocking(move || app.disk(&folder).map(drop)).await?;
        }
        let busy = app.busy();
        let moving = app.db.meter.moving(&call.actor);
        let count = ask.contents.len() as u64;
        let actor = call.actor.clone();
        let at_once = app.machine.read_ahead() * 2;
        let (log, f) = (app.clone(), folder.clone());
        let total = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let sum = total.clone();
        let frames = stream::iter(ask.contents)
            .map(move |h| {
                let (app, folder, total) = (app.clone(), folder.clone(), total.clone());
                async move {
                    let made = tokio::task::spawn_blocking(move || {
                        let data =
                            open(&app, &folder, &h).ok().filter(|r| r.blocks.len() <= 1).and_then(|r| {
                                let d = read_block(&r.file, r.size, 0).ok()?;
                                r.blocks.first().is_none_or(|b| block_hash(&d) == *b).then_some(d)
                            });
                        total.fetch_add(data.as_ref().map_or(0, |d| d.len() as u64), Ordering::Relaxed);
                        let mut out = Vec::with_capacity(frame::HEADER + data.as_ref().map_or(0, Vec::len));
                        frame::write(&mut out, &h, 0, data.as_deref());
                        Bytes::from(out)
                    });
                    made.await.map_err(io::Error::other)
                }
            })
            .buffered(at_once)
            .inspect(move |d| {
                let _ = &busy;
                moving.sent(d.as_ref().map_or(0, Bytes::len));
            })
            .chain(stream::once(async move {
                let bytes = sum.load(Ordering::Relaxed);
                log.log(Log::Pulled { actor, folder: f, entries: 0, files: count, bytes, cursor: None });
                Ok(Bytes::new())
            }));
        let mut r = Response::new(body_of(frames));
        put(&mut r, "content-type", "application/octet-stream");
        Ok(r)
    })
}

/// The content that a request for a file means.
fn chosen(c: &Connection, e: &Entry, version_id: Option<&str>) -> Result<Hash> {
    if e.kind == Kind::Dir {
        return Err(ApiError::invalid("That is a directory. create_content_link gives it as a zip."));
    }
    match version_id {
        Some(v) => Ok(version(c, &e.id, v)?.0),
        None if e.deleted_at.is_some() => {
            Err(ApiError::invalid("It is deleted. Restore it first, or name a version_id."))
        }
        None => e.content.ok_or_else(|| ApiError::of(Code::Gone)),
    }
}

fn log_download(
    app: &App,
    who: &crate::event::Actor,
    folder: &index::Folder,
    path: &str,
    e: &Entry,
    version: Option<&str>,
) {
    let msg = format!("{} downloaded {path} from {}{}", who.label(), folder.name, who.from());
    let mut ev = Event::new("file.downloaded", msg).folder(&folder.id, &folder.name).data(json!({
        "entry_type": e.kind.as_str(), "size": e.size, "content_hash": e.content, "version_id": version
    }));
    (ev.entry_id, ev.path) = (Some(e.id.clone()), Some(path.into()));
    app.log_event(who, ev);
}

/// An attachment under its own name, in the form every browser understands.
fn disposition(kind: &str, name: &str) -> String {
    let plain: String = name
        .chars()
        .map(|c| if c.is_ascii_graphic() && !"\"\\%".contains(c) || c == ' ' { c } else { '_' })
        .collect();
    format!("{kind}; filename=\"{plain}\"; filename*=UTF-8''{}", percent_encode(name))
}

pub fn download_file(call: Call, body: Body) -> Later<Response> {
    Box::pin(async move {
        let (call, e, hash, path, ready) = blocking(move || {
            let (e, hash, path) = call.app.db.read(|c| {
                let e = entry_of(&call, c)?;
                let h = chosen(c, &e, call.text("version_id"))?;
                let p = index::path(c, e.parent.as_deref(), &e.name)?;
                Ok((e, h, p))
            })?;
            let ready = open(&call.app, &e.folder, &hash)?;
            Ok((call, e, hash, path, ready))
        })
        .await?;
        let (mut r, start, bytes) = send(&call.app, &call.actor, &e.folder, &hash, ready, &body)?;
        put(&mut r, "content-disposition", &disposition("attachment", &e.name));
        // A player asks for a file in many parts, which is one download.
        if start == 0 && (bytes > 0 || e.size == 0) {
            blocking(move || {
                let f = call.app.db.read(|c| folder_of(&call, c))?;
                log_download(&call.app, &call.actor, &f, &path, &e, call.text("version_id"));
                Ok(())
            })
            .await?;
        }
        Ok(r)
    })
}

/// A file's text, for a language model.
pub fn text_of(call: &Call) -> Result<String> {
    let (e, hash, path, f) = call.app.db.read(|c| {
        let e = entry_of(call, c)?;
        let h = chosen(c, &e, call.text("version_id"))?;
        Ok((e.clone(), h, index::path(c, e.parent.as_deref(), &e.name)?, folder_of(call, c)?))
    })?;
    let r = open(&call.app, &e.folder, &hash)?;
    let instead = || {
        ApiError::new(Code::TooLarge, "Only text files up to 256 KB can be read this way.").hint(format!(
            "Use GET {}/api/v1/folders/{}/entries/{}/content, or create_content_link for a person.",
            call.app.origin(),
            e.folder,
            e.id
        ))
    };
    if r.size > 256 * 1024 {
        return Err(instead());
    }
    let data = if r.size == 0 { vec![] } else { read_block(&r.file, r.size, 0)? };
    if r.blocks.first().is_some_and(|b| block_hash(&data) != *b) {
        return Err(ApiError::new(Code::NotFound, "The file is changing. Try again in a few seconds."));
    }
    let text = String::from_utf8(data).ok().filter(|t| !t.contains('\0')).ok_or_else(instead)?;
    log_download(&call.app, &call.actor, &f, &path, &e, call.text("version_id"));
    Ok(text)
}

/// What a browser may show itself. Everything else is saved, because it could run as a page.
const INLINE: &[(&str, &str)] = &[
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("png", "image/png"),
    ("gif", "image/gif"),
    ("webp", "image/webp"),
    ("avif", "image/avif"),
    ("bmp", "image/bmp"),
    ("heic", "image/heic"),
    ("mp4", "video/mp4"),
    ("m4v", "video/mp4"),
    ("mov", "video/mp4"),
    ("webm", "video/webm"),
    ("mkv", "video/x-matroska"),
    ("ogv", "video/ogg"),
    ("mp3", "audio/mpeg"),
    ("m4a", "audio/mp4"),
    ("aac", "audio/aac"),
    ("ogg", "audio/ogg"),
    ("opus", "audio/ogg"),
    ("oga", "audio/ogg"),
    ("flac", "audio/flac"),
    ("wav", "audio/wav"),
    ("pdf", "application/pdf"),
];
const TEXTS: &[&str] = &[
    "txt", "md", "log", "csv", "tsv", "json", "xml", "yml", "yaml", "toml", "ini", "conf", "cfg", "sh",
    "bat", "ps1", "py", "rs", "js", "ts", "css", "html", "htm", "c", "h", "cpp", "java", "go", "rb", "php",
    "sql", "srt", "vtt", "nfo", "svg",
];

pub fn inline_type(name: &str) -> Option<&'static str> {
    let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
    if TEXTS.contains(&ext.as_str()) {
        return Some("text/plain; charset=utf-8");
    }
    INLINE.iter().find(|(e, _)| *e == ext).map(|(_, t)| *t)
}

pub fn open_link(call: Call, body: Body) -> Later<Response> {
    Box::pin(async move {
        let gone = || ApiError::new(Code::NotFound, "This link has ended. Make a new one.");
        let hash = trove_core::secret::parse(call.need("code"))
            .map(|c| trove_core::secret::stored(&c))
            .map_err(|_| gone())?;
        let link =
            lock(&call.app.links).get(&hash).cloned().filter(|l| l.expires > call.now).ok_or_else(gone)?;
        let mut who = link.actor.clone();
        (who.ip, who.request_id, who.operation) =
            (call.actor.ip.clone(), call.actor.request_id.clone(), call.actor.operation);
        let (app, l) = (call.app.clone(), link.clone());
        let now = call.now;
        let (f, e, path, content, zip) = blocking(move || {
            let (f, e, path, hash, zip) = app.db.read(|c| {
                // The one who made it must still be allowed to read.
                let e = index::entry(c, &l.entry)?.ok_or_else(gone)?;
                let key = l.actor.key_id.as_deref().unwrap_or("");
                let scope =
                    l.share.as_ref().map(|s| shares::resolve(c, key, s)?.ok_or_else(gone)).transpose()?;
                let inside = |e: &Entry| match &scope {
                    Some(s) => Ok::<_, ApiError>(s.is_root(&e.id) || s.holds(c, e)?),
                    None => Ok(true),
                };
                let may = match &scope {
                    Some(s) => inside(&e)? && viewable(s, &e, l.inline && l.also.is_empty()),
                    None => auth::readable(c, &l.device_id)?.contains_key(&l.folder),
                };
                if !may || !auth::alive(c, &l.device_id, now)? {
                    return Err(gone());
                }
                let f = index::folder(c, &l.folder)?.ok_or_else(gone)?;
                let path = index::path(c, e.parent.as_deref(), &e.name)?;
                if e.kind == Kind::Dir || !l.also.is_empty() {
                    let name =
                        if l.also.is_empty() { e.name.clone() } else { together(c, &e, scope.as_ref())? };
                    let mut tops = Vec::new();
                    // What was deleted since is left out.
                    for id in std::iter::once(&l.entry).chain(&l.also) {
                        if let Some(e) =
                            index::entry(c, id)?.filter(|e| e.deleted_at.is_none() && e.folder == l.folder)
                            && inside(&e)?
                        {
                            let path = index::path(c, e.parent.as_deref(), &e.name)?;
                            tops.push((e, path));
                        }
                    }
                    if tops.is_empty() {
                        return Err(gone());
                    }
                    return Ok((f, e, path, None, Some((name, tops))));
                }
                let h = chosen(c, &e, l.version.as_deref()).map_err(|_| gone())?;
                Ok((f, e, path, Some(h), None))
            })?;
            let content = hash.map(|h| Ok::<_, ApiError>((h, open(&app, &l.folder, &h)?))).transpose()?;
            Ok((f, e, path, content, zip))
        })
        .await?;
        if let Some((name, tops)) = zip {
            for (e, path) in &tops {
                log_download(&call.app, &who, &f, path, e, None);
            }
            let tops = tops.into_iter().map(|(e, _)| e).collect();
            let mut r = Response::new(body_of(crate::zip::stream(
                &call.app,
                call.app.db.meter.moving(&who),
                &f.id,
                tops,
            )));
            put(&mut r, "content-type", "application/zip");
            put(&mut r, "content-disposition", &disposition("attachment", &format!("{name}.zip")));
            return Ok(r);
        }
        let (h, ready) = content.ok_or_else(gone)?;
        let (mut r, start, _) = send(&call.app, &who, &f.id, &h, ready, &body)?;
        match inline_type(&e.name).filter(|_| link.inline) {
            Some(t) => {
                put(&mut r, "content-type", t);
                put(&mut r, "content-disposition", &disposition("inline", &e.name));
                // Browsers do not run their PDF viewers in a sandbox. A PDF cannot act as this site either way.
                let policy = if t == "application/pdf" {
                    "default-src 'none'; object-src 'self'; plugin-types application/pdf; style-src 'unsafe-inline'; img-src 'self'"
                } else {
                    "sandbox; default-src 'none'; img-src 'self' data:; media-src 'self'; style-src 'unsafe-inline'"
                };
                put(&mut r, "content-security-policy", policy);
            }
            None => put(&mut r, "content-disposition", &disposition("attachment", &e.name)),
        }
        if start == 0 {
            log_download(&call.app, &who, &f, &path, &e, link.version.as_deref());
        }
        Ok(r)
    })
}

/// Checked data of one file, for a zip. `None` if the content cannot be had.
pub fn whole(
    app: &Arc<App>,
    folder: &str,
    hash: &Hash,
) -> Option<impl Iterator<Item = io::Result<Vec<u8>>> + use<>> {
    let r = open(app, folder, hash).ok()?;
    Some((0..r.blocks.len()).map(move |i| {
        let d = read_block(&r.file, r.size, i as u64)?;
        if block_hash(&d) == r.blocks[i] {
            Ok(d)
        } else {
            Err(io::Error::other("the file changed or is damaged"))
        }
    }))
}

// The feed ------------------------------------------------------------------------

pub fn list_changes(call: &Call, c: &Connection) -> Result<Value> {
    let folder = call.need("folder_id");
    let since = call.text("since").unwrap_or("0");
    let limit = call.whole("limit").unwrap_or(1000) as usize;
    let page = match index::changes(c, folder, since, limit) {
        Err(e) if e.code == Code::CursorInvalid => {
            let name = index::folder(c, folder)?.map_or(String::new(), |f| f.name);
            let who = call.actor.device_name.as_deref().unwrap_or("A device");
            let msg = format!(
                "{who} compares all of {name} with the server, because its position is not known here"
            );
            call.app.log_event(
                &call.actor,
                Event::new("sync.reconciled", msg).folder(folder, &name).data(json!({"cursor": since})),
            );
            return Err(e);
        }
        r => r?,
    };
    if !page.changes.is_empty() {
        call.app.log(Log::Pulled {
            actor: call.actor.clone(),
            folder: folder.into(),
            entries: page.changes.len() as u64,
            files: 0,
            bytes: 0,
            cursor: Some(page.cursor.clone()),
        });
    }
    Ok(serde_json::to_value(page)?)
}

pub fn list_wanted_contents(call: &Call, c: &Connection) -> Result<Value> {
    let folder = call.need("folder_id");
    let mut q = c.prepare_cached(
        "SELECT DISTINCT content_hash FROM library WHERE folder_id=?1 AND damaged=1 LIMIT 1000",
    )?;
    let all: Vec<Hash> = q
        .query_map([folder], |r| index::hash_col(r, 0))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect();
    let mut out = Vec::new();
    for h in all {
        if !available(c, folder, &h)? {
            out.push(h);
        }
    }
    Ok(json!({"contents": out}))
}

pub fn report_status(call: &Call, tx: &mut Tx) -> Result<Value> {
    let (folder, device) = (folder_of(call, tx.c)?, call.who().device_id.clone());
    let cursor = call.need("cursor");
    if cursor.len() > 40 {
        return Err(ApiError::invalid("cursor is not one that this server gave"));
    }
    let bad = || ApiError::invalid("issues must be a list of {issue, path, detail}");
    let mut issues = Vec::new();
    for i in call
        .args
        .get("issues")
        .map(|v| v.as_array().ok_or_else(bad))
        .transpose()?
        .into_iter()
        .flatten()
        .take(1000)
    {
        let short = |n: &str| i[n].as_str().map(|s| s.chars().take(2000).collect::<String>());
        let issue = short("issue").ok_or_else(bad)?;
        issues.push(json!({"issue": issue, "path": short("path"), "detail": short("detail")}));
    }
    let old: Option<String> =
        tx.c.query_row(
            "SELECT status FROM device_folder WHERE device_id=?1 AND folder_id=?2",
            [&device, &folder.id],
            |r| r.get(0),
        )
        .optional()?;
    let old: Value = old.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    let had: BTreeMap<String, ()> = old["issues"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|i| (format!("{} {}", i["issue"], i["path"]), ()))
        .collect();
    // Every computer reports the same conflict, and the copy has an event of its own.
    let new =
        |i: &&Value| i["issue"] != "conflict" && !had.contains_key(&format!("{} {}", i["issue"], i["path"]));
    for i in issues.iter().filter(new) {
        let who = tx.who.device_name.clone().unwrap_or_default();
        let path = i["path"].as_str().map(String::from);
        let msg = format!(
            "{who} cannot sync {} in {}: {}",
            path.as_deref().unwrap_or("an item"),
            folder.name,
            i["issue"].as_str().unwrap_or("")
        );
        let mut e =
            Event::new("device.issue", msg).result("failed").folder(&folder.id, &folder.name).data(json!({
                "issue": i["issue"], "detail": i["detail"]
            }));
        e.path = path;
        tx.event(e)?;
    }
    let number = |n: &str| call.args.get("pending").and_then(|p| p[n].as_i64()).unwrap_or(0).max(0);
    let status = json!({
        "state": call.need("state"), "reason": call.text("reason").map(|r| r.chars().take(2000).collect::<String>()),
        "synced_at": call.text("synced_at"), "pending": {"count": number("count"), "bytes": number("bytes")}, "issues": issues,
    });
    tx.c.execute(
        "INSERT INTO device_folder (device_id, folder_id, cursor, status, reported_at) VALUES (?1,?2,?3,?4,?5)
         ON CONFLICT DO UPDATE SET cursor=?3, status=?4, reported_at=?5",
        params![device, folder.id, cursor, status.to_string(), tx.now],
    )?;
    Ok(json!({}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(range(None, 10), Ok(None));
        assert_eq!(range(Some("bytes=0-3"), 10), Ok(Some((0, 4))));
        assert_eq!(range(Some("bytes=4-"), 10), Ok(Some((4, 10))));
        assert_eq!(range(Some("bytes=-3"), 10), Ok(Some((7, 10))));
        assert_eq!(range(Some("bytes=-30"), 10), Ok(Some((0, 10))));
        assert_eq!(range(Some("bytes=5-99"), 10), Ok(Some((5, 10))));
        assert_eq!(range(Some("bytes=10-"), 10), Err(()));
        assert_eq!(range(Some("bytes=0-1,4-5"), 10), Ok(None));
        assert_eq!(range(Some("bytes=5-2"), 10), Ok(None));
    }

    #[test]
    fn bits() {
        let mut d = vec![0u8; 2];
        for i in [0, 3, 4, 9] {
            set_bit(&mut d, i);
        }
        assert_eq!(missing(&d, 11), vec![(1, 2), (5, 8), (10, 10)]);
        assert_eq!(missing(&[0xff, 1], 9), vec![]);
    }
}
