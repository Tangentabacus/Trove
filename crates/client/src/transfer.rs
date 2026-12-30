//! Moving file data, beside the loop that decides what to move (docs/protocol.md §4).
//!
//! A few threads serve all folders. Small files travel together. Half of the threads keep to small files
//! while there are any, so that large ones cannot crowd them out.

use crate::{
    Result,
    disk::Disk,
    folder::Msg,
    lock,
    net::{Broken, Fail, Net},
};
use bytes::Bytes;
use serde_json::json;
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::Sender,
    },
};
use trove_core::{
    frame,
    hash::{BLOCK_SIZE, Content, Hash, block_hash, block_len},
    time::now_ms,
};
use trove_engine::{
    Issue,
    fs::{FileKind, Fs, Meta, STAGING, split},
};

const THREADS: usize = 8;
/// Small files that travel together.
const TOGETHER: usize = 200;
const TOGETHER_BYTES: u64 = 16 << 20;
/// Blocks of a large file in one request.
const BLOCKS: usize = 4;
/// Room to leave on the disk, whatever is downloaded.
const RESERVE: u64 = 500 << 20;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
enum Way {
    Up,
    Down,
}

enum Flow {
    Waiting,
    Done,
    /// Tried so many times, with when to try again. Without an issue, it was the connection.
    Failed(u32, i64, Option<Issue>),
}

struct Item {
    /// For an upload, where the file is. For a download, where it will be, as far as is known.
    path: String,
    /// Other directories that have a file with this content, each with one of them.
    also: BTreeMap<String, String>,
    content: Arc<Content>,
    /// For a download, the file that it will replace.
    old: Option<Arc<Old>>,
    flow: Flow,
    tries: u32,
    moved: u64,
    /// Whether a thread has it in hand.
    started: bool,
}

/// A file that is here already, and what is in it. The next version may share most of its blocks.
#[derive(Clone, Debug)]
pub struct Old {
    pub path: String,
    pub content: Content,
}

/// A file that is on its way right now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Moving {
    pub path: String,
    pub up: bool,
    pub size: u64,
    pub moved: u64,
}

/// The transfers of one folder.
pub struct Wire {
    pub folder: String,
    pub disk: Arc<Disk>,
    pub net: Arc<Net>,
    pool: Arc<Pool>,
    tell: Mutex<Sender<Msg>>,
    items: Mutex<HashMap<(Way, Hash), Item>>,
    /// Large files that a thread is writing into staging.
    writing: Mutex<HashSet<Hash>>,
    stop: AtomicBool,
}

type Job = (Arc<Wire>, Way, Hash);

#[derive(Default)]
struct Queue {
    small: VecDeque<Job>,
    large: VecDeque<Job>,
    /// Paused, or without a connection.
    hold: bool,
    stop: bool,
    running: usize,
}

#[derive(Default)]
pub struct Pool {
    queue: Mutex<Queue>,
    news: Condvar,
    /// All bytes that went over the line, to tell how fast it goes.
    pub carried: AtomicU64,
}

impl Pool {
    pub fn start() -> io::Result<Arc<Pool>> {
        let pool = Arc::new(Pool::default());
        for n in 0..THREADS {
            let p = pool.clone();
            std::thread::Builder::new().name("transfer".into()).spawn(move || {
                while let Some(jobs) = p.next(n < THREADS / 2) {
                    let (wire, way) = (jobs[0].0.clone(), jobs[0].1);
                    let hashes: Vec<Hash> = jobs.into_iter().map(|j| j.2).collect();
                    // A panic is a mistake in here. The files involved are tried again later.
                    let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match way {
                        Way::Up => wire.send(&hashes),
                        Way::Down => wire.fetch(&hashes),
                    }));
                    if done.is_err() {
                        for h in &hashes {
                            wire.failed(
                                way,
                                h,
                                Some(Issue::new("file_busy", "", "Something went wrong inside Trove")),
                            );
                        }
                    }
                    lock(&p.queue).running -= 1;
                }
            })?;
        }
        Ok(pool)
    }
    pub fn hold(&self, hold: bool) {
        lock(&self.queue).hold = hold;
        self.news.notify_all();
    }
    fn held(&self) -> bool {
        lock(&self.queue).hold
    }
    pub fn stop(&self) {
        lock(&self.queue).stop = true;
        self.news.notify_all();
    }
    /// Whether anything is moving or waits only for its turn.
    pub fn busy(&self) -> bool {
        let q = lock(&self.queue);
        !q.hold && q.running + q.small.len() + q.large.len() > 0
    }
    fn add(&self, j: Job, size: u64) {
        let mut q = lock(&self.queue);
        if size > BLOCK_SIZE as u64 { &mut q.large } else { &mut q.small }.push_back(j);
        self.news.notify_one();
    }

    /// The next work for a thread: one large file, or several small ones of one folder.
    fn next(&self, prefers_large: bool) -> Option<Vec<Job>> {
        let mut q = lock(&self.queue);
        loop {
            if q.stop {
                return None;
            }
            if !q.hold {
                let large = |q: &mut Queue| q.large.pop_front().map(|j| vec![j]);
                let small = |q: &mut Queue| {
                    let first = q.small.pop_front()?;
                    let mut jobs = vec![first];
                    let mut bytes = 0;
                    while jobs.len() < TOGETHER
                        && let Some(n) = q.small.front()
                        && Arc::ptr_eq(&n.0, &jobs[0].0)
                        && n.1 == jobs[0].1
                    {
                        bytes += n.0.size(n.1, &n.2);
                        if bytes > TOGETHER_BYTES {
                            break;
                        }
                        jobs.extend(q.small.pop_front());
                    }
                    Some(jobs)
                };
                let got = if prefers_large {
                    large(&mut q).or_else(|| small(&mut q))
                } else {
                    small(&mut q).or_else(|| large(&mut q))
                };
                if let Some(jobs) = got {
                    q.running += 1;
                    return Some(jobs);
                }
            }
            q = self.news.wait(q).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// What is on its way in one folder.
#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct Progress {
    pub up: u64,
    pub up_bytes: u64,
    pub down: u64,
    pub down_bytes: u64,
}

pub fn part(h: &Hash) -> String {
    format!("{STAGING}/{h}.part")
}

impl Wire {
    pub fn new(
        folder: &str,
        disk: Arc<Disk>,
        net: Arc<Net>,
        pool: Arc<Pool>,
        tell: Sender<Msg>,
    ) -> Arc<Wire> {
        Arc::new(Wire {
            folder: folder.into(),
            disk,
            net,
            pool,
            tell: Mutex::new(tell),
            items: Mutex::default(),
            writing: Mutex::default(),
            stop: AtomicBool::new(false),
        })
    }
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        lock(&self.items).clear();
    }
    fn tell(&self, m: Msg) {
        let _ = lock(&self.tell).send(m);
    }
    fn at(&self, tail: &str) -> String {
        format!("/api/v1/folders/{}{tail}", self.folder)
    }
    fn size(&self, way: Way, h: &Hash) -> u64 {
        lock(&self.items).get(&(way, *h)).map_or(0, |i| i.content.size)
    }

    fn want(self: &Arc<Wire>, way: Way, c: Content, path: &str, old: Option<Old>) -> bool {
        let (hash, size, old) = (c.hash, c.size, old.map(Arc::new));
        {
            let mut all = lock(&self.items);
            if let Some(i) = all.get_mut(&(way, hash)) {
                // The same content may be somewhere else by now.
                let from = std::mem::replace(&mut i.path, path.into());
                if way == Way::Up && split(&from).0 != split(path).0 {
                    i.also.insert(split(&from).0.into(), from);
                }
                i.old = old;
                return matches!(i.flow, Flow::Done);
            }
            let item = Item {
                path: path.into(),
                also: BTreeMap::new(),
                content: Arc::new(c),
                old,
                flow: Flow::Waiting,
                tries: 0,
                moved: 0,
                started: false,
            };
            all.insert((way, hash), item);
        }
        self.pool.add((self.clone(), way, hash), size);
        false
    }
    /// Whether the server has a content by now. If not, it is on its way from here on.
    pub fn offer(self: &Arc<Wire>, c: &Content, path: &str) -> bool {
        self.want(Way::Up, c.clone(), path, None)
    }
    /// Asks for a content, which will be in staging once it is all there. What `old` has of it is not downloaded.
    pub fn ask(self: &Arc<Wire>, c: Content, path: &str, old: Option<Old>) {
        self.want(Way::Down, c, path, old);
    }
    pub fn has(&self, h: &Hash) -> bool {
        matches!(lock(&self.items).get(&(Way::Down, *h)), Some(Item { flow: Flow::Done, .. }))
    }
    pub fn forget_upload(&self, h: &Hash) {
        lock(&self.items).remove(&(Way::Up, *h));
    }
    pub fn forget_download(&self, h: &Hash) {
        lock(&self.items).remove(&(Way::Down, *h));
    }
    /// Drops unfinished downloads that are not in the set, because nobody waits for them any more. Returns them.
    pub fn keep_downloads(&self, still: &HashSet<Hash>) -> Vec<Hash> {
        let drop = |(w, h): &(Way, Hash), i: &mut Item| {
            *w == Way::Down && !matches!(i.flow, Flow::Done) && !still.contains(h)
        };
        lock(&self.items).extract_if(drop).map(|((_, h), _)| h).collect()
    }

    /// Starts again what is due, and says when the next one is.
    pub fn retry(self: &Arc<Wire>, everything: bool) -> Option<i64> {
        let now = now_ms();
        let (mut due, mut next) = (vec![], None::<i64>);
        for ((way, h), i) in lock(&self.items).iter_mut() {
            if let Flow::Failed(tries, at, _) = i.flow {
                if at <= now || everything {
                    (i.flow, i.tries, i.started) = (Flow::Waiting, tries, false);
                    due.push(((self.clone(), *way, *h), i.content.size));
                } else {
                    next = Some(next.map_or(at, |n| n.min(at)));
                }
            }
        }
        for (j, size) in due {
            self.pool.add(j, size);
        }
        next
    }
    pub fn progress(&self) -> Progress {
        let mut p = Progress::default();
        for ((way, _), i) in lock(&self.items).iter() {
            if !matches!(i.flow, Flow::Done) {
                let left = i.content.size.saturating_sub(i.moved);
                match way {
                    Way::Up => (p.up, p.up_bytes) = (p.up + 1, p.up_bytes + left),
                    Way::Down => (p.down, p.down_bytes) = (p.down + 1, p.down_bytes + left),
                }
            }
        }
        p
    }
    /// The files that are moving now, the largest first.
    pub fn moving(&self, most: usize) -> Vec<Moving> {
        let all = lock(&self.items);
        let mut v: Vec<Moving> = all
            .iter()
            .filter(|(_, i)| i.started && matches!(i.flow, Flow::Waiting))
            .map(|((way, _), i)| Moving {
                path: i.path.clone(),
                up: *way == Way::Up,
                size: i.content.size,
                moved: i.moved.min(i.content.size),
            })
            .collect();
        v.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.path.cmp(&b.path)));
        v.truncate(most);
        v
    }
    pub fn issues(&self) -> Vec<Issue> {
        let all = lock(&self.items);
        all.values()
            .filter_map(|i| if let Flow::Failed(_, _, Some(i)) = &i.flow { Some(i.clone()) } else { None })
            .collect()
    }

    /// What is still wanted of these.
    fn take(&self, way: Way, hashes: &[Hash]) -> Vec<(Hash, String, Arc<Content>)> {
        let mut all = lock(&self.items);
        let mut seen = HashSet::new();
        hashes
            .iter()
            .filter(|h| seen.insert(**h))
            .filter_map(|h| {
                let i = all.get_mut(&(way, *h))?;
                matches!(i.flow, Flow::Waiting).then(|| {
                    i.started = true;
                    (*h, i.path.clone(), i.content.clone())
                })
            })
            .collect()
    }
    fn wanted(&self, way: Way, h: &Hash) -> bool {
        lock(&self.items).contains_key(&(way, *h))
    }
    fn moved(&self, way: Way, h: &Hash, bytes: u64) {
        if let Some(i) = lock(&self.items).get_mut(&(way, *h)) {
            i.moved = bytes;
        }
    }
    fn carried(&self, bytes: u64) {
        self.pool.carried.fetch_add(bytes, Ordering::Relaxed);
    }
    fn done(&self, way: Way, h: &Hash) {
        let (path, also) = {
            let mut all = lock(&self.items);
            let Some(i) = all.get_mut(&(way, *h)) else { return };
            i.flow = Flow::Done;
            (i.path.clone(), std::mem::take(&mut i.also))
        };
        // Every file that waited for this content can go now.
        also.into_values().for_each(|p| self.tell(Msg::Sent(p)));
        self.tell(if way == Way::Up { Msg::Sent(path) } else { Msg::Got(*h) });
    }
    /// The file is not what it was when it was read, so its content is not wanted any more.
    fn outdated(&self, h: &Hash) {
        let gone = lock(&self.items).remove(&(Way::Up, *h));
        if let Some(i) = gone {
            self.disk.forget(&i.path);
            i.also.into_values().chain([i.path]).for_each(|p| self.tell(Msg::Look(p)));
        }
    }
    fn failed(&self, way: Way, h: &Hash, issue: Option<Issue>) {
        let mut all = lock(&self.items);
        let Some(i) = all.get_mut(&(way, *h)) else { return };
        let now = now_ms();
        i.flow = match issue {
            // Not the fault of this file. The connection is looked after elsewhere.
            None => Flow::Failed(i.tries, now + 5_000, None),
            Some(mut s) => {
                s.path = i.path.clone();
                let wait = (60_000 << i.tries.min(6)).min(3_600_000);
                Flow::Failed(i.tries + 1, now + wait, Some(s))
            }
        };
        drop(all);
        self.tell(Msg::Nudge);
    }
    fn refused(&self, way: Way, hashes: impl IntoIterator<Item = Hash>, f: &Fail) {
        for h in hashes {
            let issue = match f.code() {
                _ if f.is_connection() => None,
                "disk_full" => Some(Issue::new("disk_full", "", SERVER_FULL)),
                "folder_missing" => {
                    Some(Issue::new("server_refused", "", "The folder's disk is not there on the server"))
                }
                _ => Some(Issue::new("server_refused", "", f)),
            };
            self.failed(way, &h, issue);
        }
    }

    // ---- Sending

    fn send(&self, hashes: &[Hash]) {
        let list = self.take(Way::Up, hashes);
        if list.is_empty() {
            return;
        }
        let contents: Vec<_> = list
            .iter()
            .map(|(h, _, c)| json!({"content_hash": h, "size": c.size, "blocks": c.blocks}))
            .collect();
        let body = Bytes::from(json!({ "contents": contents }).to_string());
        let headers = [("content-type", "application/json")];
        let answer = self.net.send("POST", &self.at("/uploads"), &headers, body);
        let answer = answer.and_then(|b| {
            serde_json::from_slice::<trove_core::proto::UploadResponse>(&b)
                .map_err(|e| Fail::Offline(format!("the answer makes no sense: {e}")))
        });
        let answer = match answer {
            Ok(a) => a,
            Err(f) => {
                // One bad item must not take the others with it.
                if list.len() > 1 && !f.is_connection() {
                    return list.iter().for_each(|(h, ..)| self.send(&[*h]));
                }
                return self.refused(Way::Up, list.iter().map(|l| l.0), &f);
            }
        };
        let mut needed: HashMap<Hash, Vec<(u32, u32)>> =
            answer.uploads.into_iter().map(|u| (u.content_hash, u.needed)).collect();
        if let [(h, path, c)] = &list[..]
            && c.blocks.len() > 1
        {
            return self.send_large(h, path, c, needed.remove(h).unwrap_or_default());
        }
        let (mut body, mut sent) = (Vec::new(), Vec::new());
        for (h, path, c) in &list {
            if needed.get(h).is_none_or(Vec::is_empty) {
                self.done(Way::Up, h);
                continue;
            }
            let data = self.disk.real.open_file(path).and_then(|f| {
                let mut b = Vec::with_capacity(c.size as usize);
                f.take(BLOCK_SIZE as u64 + 1).read_to_end(&mut b)?;
                Ok(b)
            });
            match data {
                Ok(d) if d.len() as u64 == c.size && c.blocks.first() == Some(&block_hash(&d)) => {
                    frame::write(&mut body, h, 0, Some(&d));
                    sent.push(*h);
                }
                Ok(_) => self.outdated(h),
                Err(e) if e.kind() == io::ErrorKind::NotFound => self.outdated(h),
                Err(e) => self.failed(Way::Up, h, Some(Issue::from_io(path, &e))),
            }
        }
        if sent.is_empty() {
            return;
        }
        let bytes = body.len() as u64;
        match self.net.send("POST", &self.at("/blocks"), &[], body.into()) {
            Ok(_) => {
                self.carried(bytes);
                sent.iter().for_each(|h| self.done(Way::Up, h));
            }
            Err(f) => self.refused(Way::Up, sent, &f),
        }
    }

    fn send_large(&self, h: &Hash, path: &str, c: &Content, needed: Vec<(u32, u32)>) {
        let todo: Vec<u32> = needed.iter().flat_map(|(a, b)| *a..=*b).collect();
        let mut left: u64 = todo.iter().map(|i| block_len(c.size, u64::from(*i)) as u64).sum();
        self.moved(Way::Up, h, c.size.saturating_sub(left));
        let mut file = match self.disk.real.open_file(path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return self.outdated(h),
            Err(e) => return self.failed(Way::Up, h, Some(Issue::from_io(path, &e))),
        };
        for some in todo.chunks(BLOCKS) {
            if self.stop.load(Ordering::Relaxed) || !self.wanted(Way::Up, h) {
                return;
            }
            if self.pool.held() {
                return self.failed(Way::Up, h, None);
            }
            let mut body = Vec::with_capacity(some.len() * (BLOCK_SIZE + frame::HEADER));
            for i in some {
                let mut b = vec![0; block_len(c.size, u64::from(*i))];
                let got = file
                    .seek(SeekFrom::Start(u64::from(*i) * BLOCK_SIZE as u64))
                    .and_then(|_| file.read_exact(&mut b));
                match got {
                    Ok(()) if c.blocks.get(*i as usize) == Some(&block_hash(&b)) => {
                        frame::write(&mut body, h, *i, Some(&b));
                    }
                    Err(e) if e.kind() != io::ErrorKind::UnexpectedEof => {
                        return self.failed(Way::Up, h, Some(Issue::from_io(path, &e)));
                    }
                    _ => return self.outdated(h),
                }
            }
            let bytes = (body.len() - some.len() * frame::HEADER) as u64;
            if let Err(f) = self.net.send("POST", &self.at("/blocks"), &[], body.into()) {
                return self.refused(Way::Up, [*h], &f);
            }
            left -= bytes;
            self.carried(bytes);
            self.moved(Way::Up, h, c.size - left);
        }
        self.done(Way::Up, h);
    }

    // ---- Fetching

    fn fetch(&self, hashes: &[Hash]) {
        let list = self.take(Way::Down, hashes);
        let total: u64 = list.iter().map(|(_, _, c)| c.size).sum();
        self.disk.make_room(total + RESERVE);
        if let Ok((free, _)) = self.disk.real.free_bytes()
            && free < total + RESERVE
        {
            for (h, ..) in &list {
                self.failed(
                    Way::Down,
                    h,
                    Some(Issue::new("disk_full", "", "This computer's disk is nearly full")),
                );
            }
            return;
        }
        if let [(h, path, c)] = &list[..]
            && c.blocks.len() > 1
        {
            return match self.fetch_large(h, c) {
                Ok(true) => self.done(Way::Down, h),
                Ok(false) => {}
                Err(e) => self.not_fetched(h, path, e),
            };
        }
        if list.is_empty() {
            return;
        }
        let want: HashMap<Hash, &(Hash, String, Arc<Content>)> = list.iter().map(|l| (l.0, l)).collect();
        let mut open: HashSet<Hash> = want.keys().copied().collect();
        let body = Bytes::from(json!({"contents": list.iter().map(|l| l.0).collect::<Vec<_>>()}).to_string());
        let headers = [("content-type", "application/json")];
        let mut buf: Vec<u8> = Vec::new();
        let read = self.net.read("POST", &self.at("/contents/fetch"), &headers, body, |b| {
            self.carried(b.len() as u64);
            buf.extend_from_slice(&b);
            let mut at = 0;
            while let Some(head) = buf.get(at..at + frame::HEADER) {
                let len = u32::from_le_bytes(head[36..40].try_into().expect("4 bytes"));
                let size = if len == frame::UNAVAILABLE { 0 } else { len as usize };
                let Some(one) = buf.get(at..at + frame::HEADER + size) else { break };
                let f = frame::parse(one)?.remove(0);
                if let Some((h, path, c)) = want.get(&f.content).filter(|w| open.remove(&w.0)) {
                    let right = |d: &&[u8]| {
                        d.len() as u64 == c.size && c.blocks.first().is_none_or(|b| *b == block_hash(d))
                    };
                    match f.data {
                        None => self.failed(Way::Down, h, Some(Issue::new("server_refused", "", MISSING))),
                        Some(d) => match f.data.filter(right).map(|_| self.store(h, d)) {
                            Some(Ok(())) => self.done(Way::Down, h),
                            Some(Err(e)) => self.failed(Way::Down, h, Some(Issue::from_io(path, &e))),
                            // Damaged on its way. Asking again helps.
                            None => self.failed(Way::Down, h, None),
                        },
                    }
                }
                at += frame::HEADER + size;
            }
            buf.drain(..at);
            Ok(())
        });
        match read {
            Err(Broken::Net(f)) => self.refused(Way::Down, open, &f),
            _ => open.iter().for_each(|h| self.failed(Way::Down, h, None)),
        }
    }

    fn not_fetched(&self, h: &Hash, path: &str, e: Broken) {
        match e {
            Broken::Net(f) if matches!(f.code(), "not_found" | "gone") => {
                self.failed(Way::Down, h, Some(Issue::new("server_refused", "", MISSING)));
            }
            Broken::Net(f) => self.refused(Way::Down, [*h], &f),
            Broken::Local(e) => {
                let i = match e.downcast_ref::<io::Error>() {
                    Some(e) => Issue::from_io(path, e),
                    None => Issue::new("file_busy", "", e),
                };
                self.failed(Way::Down, h, Some(i));
            }
        }
    }

    /// Puts a small file into staging.
    fn store(&self, h: &Hash, data: &[u8]) -> io::Result<()> {
        let (tmp, to) = (format!("{STAGING}/{h}.tmp"), part(h));
        if self.disk.stat(&to)?.is_some() {
            return Ok(());
        }
        let _ = self.disk.remove(&tmp);
        let mut f = self.disk.real.open_write(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        self.disk.rename(&tmp, &to)
    }

    /// Returns false if it was not wanted to the end.
    ///
    /// The file is written from start to end, so that what is there after an interruption is right as far as it
    /// goes. Each block comes from the old file if that has it, and from the server if not.
    fn fetch_large(&self, h: &Hash, c: &Content) -> std::result::Result<bool, Broken> {
        fn local(e: io::Error) -> Broken {
            Broken::Local(e.into())
        }
        // It may have been given up and asked for again while a thread was still at it.
        let Some(_only) = Writing::start(&self.writing, h) else {
            self.failed(Way::Down, h, None);
            return Ok(false);
        };
        let (tmp, to) = (format!("{STAGING}/{h}.tmp"), part(h));
        if self.disk.stat(&to).map_err(local)?.is_some() {
            return Ok(true);
        }
        let mut f = self.disk.real.open_write(&tmp).map_err(local)?;
        // What is there from an earlier attempt counts as far as it is right.
        let mut have = 0;
        let mut b = vec![0; BLOCK_SIZE];
        while have < c.blocks.len() {
            let b = &mut b[..block_len(c.size, have as u64)];
            if f.read_exact(b).is_err() || block_hash(b) != c.blocks[have] {
                break;
            }
            have += 1;
        }
        // The last block is shorter than the others.
        let start = (have as u64 * BLOCK_SIZE as u64).min(c.size);
        f.set_len(start).and_then(|()| f.seek(SeekFrom::Start(start))).map_err(local)?;
        self.moved(Way::Down, h, start);
        let old = lock(&self.items).get(&(Way::Down, *h)).and_then(|i| i.old.clone());
        let mut here: HashMap<Hash, u64> = HashMap::new();
        if let Some(o) = &old {
            here.extend(o.content.blocks.iter().zip(0..).map(|(b, i)| (*b, i)));
        }
        while have < c.blocks.len() {
            if let Some(o) = &old
                && here.contains_key(&c.blocks[have])
            {
                match self.reuse(h, c, o, &here, &mut f, &mut have)? {
                    Reused::All => {}
                    // Only this block, because the others may still be as they were.
                    Reused::Changed => drop(here.remove(&c.blocks[have])),
                    Reused::Gone => here.clear(),
                    Reused::Halt => {
                        self.failed(Way::Down, h, None);
                        return Ok(false);
                    }
                }
                continue;
            }
            let more = c.blocks[have..].iter().take_while(|b| !here.contains_key(*b)).count();
            if !self.fetch_blocks(h, c, have + more, &mut f, &mut have)? {
                self.failed(Way::Down, h, None);
                return Ok(false);
            }
        }
        f.sync_all().map_err(local)?;
        drop(f);
        self.disk.rename(&tmp, &to).map_err(local)?;
        Ok(true)
    }

    /// Whether to stop with a download for now.
    fn halted(&self, h: &Hash) -> bool {
        self.stop.load(Ordering::Relaxed) || self.pool.held() || !self.wanted(Way::Down, h)
    }

    /// Copies blocks from the old file for as long as it has the next one. The old file is the user's, who may
    /// change or delete it meanwhile, so it is open only here, and each block is checked.
    fn reuse(
        &self,
        h: &Hash,
        c: &Content,
        old: &Old,
        here: &HashMap<Hash, u64>,
        f: &mut File,
        have: &mut usize,
    ) -> std::result::Result<Reused, Broken> {
        // Reading a file that is online only would download it.
        let is_here = |m: Meta| m.kind == FileKind::File && !m.cloud.online;
        if !self.disk.stat(&old.path).is_ok_and(|m| m.is_some_and(is_here)) {
            return Ok(Reused::Gone);
        }
        let Ok(mut from) = self.disk.real.open_file(&old.path) else { return Ok(Reused::Gone) };
        let mut b = vec![0; BLOCK_SIZE];
        while let Some(want) = c.blocks.get(*have)
            && let Some(at) = here.get(want)
        {
            if self.halted(h) {
                return Ok(Reused::Halt);
            }
            let b = &mut b[..block_len(c.size, *have as u64)];
            let read = from.seek(SeekFrom::Start(at * BLOCK_SIZE as u64)).and_then(|_| from.read_exact(b));
            if read.is_err() || block_hash(b) != *want {
                return Ok(Reused::Changed);
            }
            f.write_all(b).map_err(|e| Broken::Local(e.into()))?;
            *have += 1;
            self.moved(Way::Down, h, (*have as u64 * BLOCK_SIZE as u64).min(c.size));
        }
        Ok(Reused::All)
    }

    /// Downloads the blocks from `have` to before `end`. Returns false if it has to be tried again later.
    fn fetch_blocks(
        &self,
        h: &Hash,
        c: &Content,
        end: usize,
        f: &mut File,
        have: &mut usize,
    ) -> std::result::Result<bool, Broken> {
        let place = |i: usize| (i as u64 * BLOCK_SIZE as u64).min(c.size);
        let range = format!("bytes={}-{}", place(*have), place(end) - 1);
        let path = self.at(&format!("/contents/{h}"));
        let mut buf: Vec<u8> = Vec::with_capacity(BLOCK_SIZE + (1 << 20));
        let mut halt = false;
        let read = self.net.read("GET", &path, &[("range", &range)], Bytes::new(), |b| -> Result<()> {
            self.carried(b.len() as u64);
            buf.extend_from_slice(&b);
            while *have < end && buf.len() >= block_len(c.size, *have as u64) {
                if self.halted(h) {
                    halt = true;
                    return Err("stopped".into());
                }
                let n = block_len(c.size, *have as u64);
                if block_hash(&buf[..n]) != c.blocks[*have] {
                    halt = true;
                    return Err("damaged on its way".into());
                }
                f.write_all(&buf[..n])?;
                buf.drain(..n);
                *have += 1;
                self.moved(Way::Down, h, place(*have));
            }
            Ok(())
        });
        if halt {
            return Ok(false);
        }
        read?;
        if *have < end {
            return Err(Fail::Offline("the answer was cut short".into()).into());
        }
        Ok(true)
    }
}

/// How copying blocks from the old file ended.
enum Reused {
    /// The next block is not in it, or there is none.
    All,
    /// The next block is not what it was.
    Changed,
    /// The file cannot be read.
    Gone,
    /// The download is not wanted at the moment.
    Halt,
}

/// The only thread that writes a content, until this is dropped.
struct Writing<'a>(&'a Mutex<HashSet<Hash>>, Hash);
impl<'a> Writing<'a> {
    fn start(all: &'a Mutex<HashSet<Hash>>, h: &Hash) -> Option<Writing<'a>> {
        lock(all).insert(*h).then(|| Writing(all, *h))
    }
}
impl Drop for Writing<'_> {
    fn drop(&mut self) {
        lock(self.0).remove(&self.1);
    }
}

/// `disk_full` is about this computer, unless it says this.
pub const SERVER_FULL: &str = "The server's disk is full";
const MISSING: &str = "The server does not have this content at the moment";
