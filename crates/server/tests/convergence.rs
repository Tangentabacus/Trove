//! Simulated devices and the server's own disk, making random changes with lost messages, stuck files
//! and crashes. The commit rules and the database are the real ones; only the disks are in memory.
//!
//! Every run has to end with all disks equal to the index and no content lost.
//! `TROVE_SEEDS=5000` runs more; `TROVE_SEED=17` runs one and prints what happened.

use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, HashSet},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
};
use trove_core::{
    hash::{Content, Hash},
    proto::{Batch, BatchResponse, ChangePage, Op},
};
use trove_engine::{
    Issue,
    apply::{Get, Source},
    client::{Api, Client, Saved, Tended},
    fs::{Fs, STAGING, join},
    memfs::MemFs,
    scan::{Marks, Options},
    state::State,
};
use trove_server::{
    db::Db,
    event::Actor,
    index::{self, Folder},
    shelf::{Shelf, part},
    sync,
};

const FOLDER: &str = "fld_test";
const T0: i64 = 1_798_000_000_000;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        // SplitMix64
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn chance(&mut self, p: f64) -> bool {
        (self.next() >> 11) as f64 / ((1u64 << 53) as f64) < p
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn pick<'a, T>(&mut self, v: &'a [T]) -> &'a T {
        &v[self.below(v.len())]
    }
}

/// Everything the simulated people wrote.
#[derive(Default)]
struct World {
    next: u64,
    made: HashSet<Vec<u8>>,
    /// Replaced or deleted by someone who had it in front of them.
    killed: HashSet<Vec<u8>>,
    /// Contents that cannot be read or sent for now.
    poison: HashSet<Vec<u8>>,
    contents: HashMap<Hash, Vec<u8>>,
    sent: Vec<(usize, Vec<u8>)>,
    trace: bool,
}

struct Net<'a> {
    db: &'a Db,
    device: usize,
    now: i64,
    lossy: bool,
    rng: &'a mut Rng,
    w: &'a mut World,
    touched: &'a mut Vec<String>,
}

fn actor(i: usize) -> Actor {
    Actor {
        key_id: Some("key_test".into()),
        key_label: Some(format!("P{i}")),
        device_id: Some(format!("dev_{i}")),
        device_name: Some(format!("d{i}")),
        ..Actor::default()
    }
}

fn folder() -> Folder {
    Folder { id: FOLDER.into(), name: "Test".into(), directory: "/".into() }
}

impl Net<'_> {
    fn deliver(&mut self, device: usize, body: &[u8]) -> Option<BatchResponse> {
        let r = self.db.write_at(self.now, actor(device), |tx| {
            sync::submit(tx, folder(), &format!("dev_{device}"), body)
        });
        match r {
            Ok((v, fx)) => {
                self.touched.extend(fx.changed.into_iter().map(|c| c.1));
                Some(serde_json::from_slice(&v).unwrap())
            }
            Err(e) if e.code.as_str() == "batch_stale" => None,
            Err(e) => panic!("submit failed: {e}"),
        }
    }
}

impl Api for Net<'_> {
    fn list_changes(&mut self, cursor: &str) -> Option<ChangePage> {
        if self.lossy && self.rng.chance(0.2) {
            return None;
        }
        let limit = if self.lossy { 1 + self.rng.below(6) } else { 1000 };
        Some(self.db.read(|c| index::changes(c, FOLDER, cursor, limit)).unwrap())
    }
    fn submit(&mut self, batch: &Batch) -> Option<BatchResponse> {
        if self.lossy && self.rng.chance(0.2) {
            return None;
        }
        let body = serde_json::to_vec(batch).unwrap();
        self.w.sent.push((self.device, body.clone()));
        if self.w.trace {
            println!("  d{} sends {}", self.device, String::from_utf8_lossy(&body));
        }
        let a = self.deliver(self.device, &body);
        if self.w.trace {
            println!("  answer {a:?}");
        }
        if self.lossy && self.rng.chance(0.2) { None } else { a }
    }
}

/// One person at one disk, doing something ordinary.
fn act(fs: &MemFs, r: &mut Rng, w: &mut World, now: i64) {
    let tree = fs.tree();
    let mut dirs = vec![String::new()];
    dirs.extend(tree.iter().filter(|t| t.1.is_none()).map(|t| t.0.clone()));
    let files: Vec<_> = tree.iter().filter_map(|t| Some((t.0.clone(), t.1.clone()?))).collect();
    let name = *r.pick(&["a", "b", "c", "A", "B", "x.txt"]);
    let dir = r.pick(&dirs).clone();
    let target = join(&dir, name);
    // People see names as their computer does: upper and lower case are the same.
    let taken = |except: Option<&str>| {
        fs.names(&dir).unwrap().iter().any(|n| {
            trove_core::name::key(n) == trove_core::name::key(name) && except != Some(join(&dir, n).as_str())
        })
    };
    let fresh = |r: &mut Rng, w: &mut World| {
        w.next += 1;
        let data = if r.chance(0.1) { format!("shared{}", r.below(2)) } else { format!("content{}", w.next) };
        let data = data.into_bytes();
        if r.chance(0.06) && data.starts_with(b"content") {
            w.poison.insert(data.clone());
        }
        if data.starts_with(b"content") {
            w.made.insert(data.clone());
        }
        w.contents.insert(Content::of(&data).hash, data.clone());
        data
    };
    let trace = w.trace;
    let say = |s: String| {
        if trace {
            println!("  {s}")
        }
    };
    match r.below(100) {
        0..30 => {
            if !taken(None) {
                if r.chance(0.35) {
                    say(format!("mkdir {target}"));
                    let _ = fs.mkdir(&target);
                } else {
                    let d = fresh(r, w);
                    say(format!("write {target} {}", String::from_utf8_lossy(&d)));
                    let _ = fs.write(&target, &d, now);
                }
            }
        }
        30..55 if !files.is_empty() => {
            let (p, old) = r.pick(&files).clone();
            let d = fresh(r, w);
            say(format!("edit {p} {} -> {}", String::from_utf8_lossy(&old), String::from_utf8_lossy(&d)));
            w.killed.insert(old);
            if r.chance(0.3) {
                // Many editors write a new file and put it in the place of the old one.
                fs.remove(&p).unwrap();
            }
            fs.write(&p, &d, now).unwrap();
        }
        55..85 if !tree.is_empty() => {
            let p = r.pick(&tree).0.clone();
            if !taken(Some(&p)) && target != p && !target.starts_with(&format!("{p}/")) {
                say(format!("move {p} -> {target}"));
                fs.rename(&p, &target).unwrap();
            }
        }
        85..92 if files.len() > 1 => {
            // Two files swap names.
            let (a, b) = (r.pick(&files).0.clone(), r.pick(&files).0.clone());
            if a != b {
                say(format!("swap {a} {b}"));
                fs.rename(&a, "swap-tmp").unwrap();
                fs.rename(&b, &a).unwrap();
                fs.rename("swap-tmp", &b).unwrap();
            }
        }
        92.. if !tree.is_empty() => {
            let p = r.pick(&tree).0.clone();
            say(format!("delete {p} from {}", show(&tree)));
            for (q, d) in &files {
                if *q == p || q.starts_with(&format!("{p}/")) {
                    w.killed.insert(d.clone());
                }
            }
            fs.remove_all(&p).unwrap();
        }
        _ => {}
    }
}

fn poisoned(fs: &MemFs, w: &World, path: &str) -> bool {
    fs.data(path).is_ok_and(|d| w.poison.contains(&d))
}

struct Sim {
    db: Db,
    shelf: Shelf<MemFs>,
    clients: Vec<Client<MemFs>>,
    failed: Vec<Vec<(String, Issue)>>,
    /// Whether people leave out directories on some devices.
    skips: bool,
    skew: Vec<i64>,
    r: Rng,
    w: World,
    t: i64,
    touched: Vec<String>,
}

type Failure = String;

impl Sim {
    /// With `part`, some devices have only a directory of the folder (docs/protocol.md §7.7).
    fn new(seed: u64, trace: bool, part: bool) -> Sim {
        let mut r = Rng(seed);
        let db = Db::in_memory(T0).unwrap();
        let n = 2 + r.below(2);
        db.write_at(T0, Actor::none(), |tx| {
            tx.c.execute("INSERT INTO folder VALUES (?1, 'Test', '/', 0, NULL)", [FOLDER])?;
            tx.c.execute("INSERT INTO key (key_id, label, created_at) VALUES ('key_test', 'P', 0)", [])?;
            for i in 0..n {
                tx.c.execute(
                    "INSERT INTO device (device_id, key_id, kind, name, created_at) VALUES (?1, 'key_test', 'sync', 'd', 0)",
                    [format!("dev_{i}")],
                )?;
            }
            Ok(())
        })
        .unwrap();
        let mut shelf = Shelf::new(MemFs::new(r.chance(0.7)), folder());
        shelf.grace_ms = 0;
        let clients: Vec<_> =
            (0..n).map(|_| Client::new(MemFs::new(r.chance(0.7)), Saved::default())).collect();
        for c in &clients {
            if r.chance(0.5) {
                c.fs.set_on_demand();
            }
        }
        if trace {
            shelf.fs.trace("lib");
            clients.iter().enumerate().for_each(|(i, c)| c.fs.trace(&format!("d{i}")));
        }
        let mut clients = clients;
        if part {
            shelf.fs.mkdir("part").unwrap();
            let opt = Options { settle_ms: 0, ..Options::new(T0) };
            shelf.scan(&db, &Marks::everything(), &opt).unwrap();
            let top = db.read(|c| index::entries(c, "WHERE folder_id=?1", [FOLDER])).unwrap().remove(0).id;
            for c in &mut clients[1..] {
                c.saved.st.top = Some(top.clone());
                c.skip([]).unwrap();
            }
        }
        let skew = (0..n + 1).map(|_| r.below(100_000) as i64 - 50_000).collect();
        Sim {
            db,
            shelf,
            failed: vec![vec![]; clients.len()],
            skips: r.chance(0.5),
            clients,
            skew,
            r,
            w: World { trace, ..World::default() },
            t: T0,
            touched: vec![],
        }
    }

    fn say(&self, s: &str) {
        if self.w.trace {
            println!("[{}] {s}", (self.t - T0) / 1000);
        }
    }

    fn options(&self) -> Options {
        Options { settle_ms: 0, max_new: 3, ..Options::new(self.t) }
    }

    fn library(&mut self, lossy: bool, crash: bool) -> Result<(), Failure> {
        for id in self.touched.drain(..) {
            self.shelf.pending.insert(id);
        }
        // Unreadable files on the server's own disk.
        self.shelf.fs.unlock_all();
        for (p, _) in self.shelf.fs.tree() {
            if poisoned(&self.shelf.fs, &self.w, &p) {
                self.shelf.fs.set_locked(&p, true);
            }
        }
        if crash {
            let n = self.r.below(12) as u32;
            self.say(&format!("library, crash after {n}"));
            self.shelf.fs.crash_after(n);
        }
        let mut opt = self.options();
        if !lossy {
            opt.max_new = 1000;
        }
        let run = (|| -> trove_server::error::Result<()> {
            // Sometimes the disk is changed after the scan and before the apply.
            if !lossy || self.r.chance(0.7) {
                self.shelf.scan(&self.db, &Marks::everything(), &opt)?;
            }
            if lossy && self.r.chance(0.3) {
                let fs = &self.shelf.fs;
                fs.outside(|| act(fs, &mut self.r, &mut self.w, self.t));
            }
            for fx in self.shelf.apply(&self.db, self.t)?.2 {
                self.touched.extend(fx.changed.into_iter().map(|c| c.1));
            }
            Ok(())
        })();
        if self.shelf.fs.reboot() {
            // What was in memory is gone. The database and the disk remain.
            let fs = std::mem::replace(&mut self.shelf.fs, MemFs::new(true));
            self.shelf = Shelf::new(fs, folder());
            self.shelf.grace_ms = 0;
            self.shelf.recover(&self.db, self.t).map_err(|e| format!("recover: {e}"))?;
        } else {
            run.map_err(|e| format!("library: {e}"))?;
        }
        Ok(())
    }

    fn device(&mut self, i: usize, step: usize, lossy: bool, crash: bool) -> Result<(), Failure> {
        // The app only listens while the directory that it has is not on the server.
        let step = match self.top_path(i) {
            Err(()) if step == 9 || step == 0 => 0,
            Err(()) => return Ok(()),
            Ok(_) => step,
        };
        let mut saved = self.clients[i].saved.clone();
        if crash {
            let n = self.r.below(12) as u32;
            self.say(&format!("d{i} step {step}, crash after {n}"));
            self.clients[i].fs.crash_after(n);
        }
        let now = self.t + self.skew[i];
        let mut net = Net {
            db: &self.db,
            device: i,
            now: self.t,
            lossy,
            rng: &mut self.r,
            w: &mut self.w,
            touched: &mut self.touched,
        };
        let c = &mut self.clients[i];
        let shelf_fs = &self.shelf.fs;
        let run = (|| -> trove_engine::Result<()> {
            if step == 0 || step == 9 {
                let pages = if lossy { 1 + net.rng.below(3) } else { 1000 };
                c.pull(&mut net, pages)?;
            }
            if step == 1 || step == 9 {
                let cell = RefCell::new(&mut net);
                let hold: RefCell<HashSet<String>> = RefCell::default();
                let dead: RefCell<Vec<String>> = RefCell::default();
                let opt = Options { settle_ms: 0, ..Options::new(now) };
                let found = c.prepare(
                    &Marks::everything(),
                    &opt,
                    1000,
                    |op, _| {
                        let mut n = cell.borrow_mut();
                        let stuck = n.lossy && n.rng.chance(0.05);
                        if stuck {
                            hold.borrow_mut().insert(op.entry_id().clone());
                        }
                        stuck
                    },
                    |fs, content, path| {
                        let mut n = cell.borrow_mut();
                        let Ok(data) = fs.data(path) else { return false };
                        if n.w.poison.contains(&data) || (n.lossy && n.rng.chance(0.2)) {
                            return false;
                        }
                        let online = matches!(fs.stat(path), Ok(Some(m)) if m.cloud.online);
                        let ok = upload(n.db, shelf_fs, content, (!online).then_some(&data), n.now);
                        if !ok && online && !n.lossy {
                            // Somebody deleted the only copy on the server's disk. The app says that this file
                            // cannot be opened any more, and its user deletes it.
                            dead.borrow_mut().push(path.to_string());
                        }
                        ok
                    },
                )?;
                for p in dead.into_inner() {
                    c.fs.outside(|| c.fs.remove(&p)).unwrap();
                }
                for p in &found.incomplete {
                    c.fs.open(p);
                }
                // Placed just before a crash, and replaced on the server since. The app removes these once it has
                // heard everything from the server.
                for p in found.stale.iter().filter(|_| step == 9) {
                    c.fs.remove(p)?;
                }
                for id in &found.tend {
                    let t = c.tend(id, false)?;
                    fill(&c.fs, t);
                }
            }
            if step == 2 || step == 9 {
                if let (true, Some(b)) = (net.w.trace, c.outgoing()?) {
                    println!("  d{i} batch {}", show_ops(&b.ops));
                }
                c.push(&mut net)?;
            }
            if net.w.trace {
                println!("    d{i} step {step} {}", show(&c.fs.tree()));
                for id in c.saved.st.ids() {
                    let b = c.saved.base(id)?.unwrap();
                    println!(
                        "        base d{i} {id} {} in {:?} {:?}",
                        b.name,
                        b.parent,
                        c.saved.remote(id)?.map(|r| (r.parent, r.name, r.deleted))
                    );
                }
            }
            if step == 3 || step == 9 {
                c.pull(&mut net, 1000)?;
                // The app writes this down before it touches the disk.
                saved = c.saved.clone();
                let db = net.db;
                let (rng, w) = (&mut *net.rng, &*net.w);
                let applied = c.apply(
                    now,
                    |_| false,
                    |fs, want| {
                        if lossy && rng.chance(0.2) {
                            return if rng.chance(0.5) { Get::Later } else { Get::Missing };
                        }
                        if fs.on_demand() && want.old.is_none() && want.to.is_none() {
                            return Get::Later;
                        }
                        let here = |to: &str| Get::Here(Source::Take(to.into()));
                        let (hash, to) = (want.hash, &want.part);
                        if fs.on_demand() && (want.old.is_none() || rng.chance(0.5)) {
                            let new = format!("{STAGING}/new-{}", want.entry.id);
                            fs.know(hash, &w.contents[hash]);
                            let _ = fs.remove(&new);
                            let size = want.size.expect("the server said it");
                            return match fs.make_online(&new, size, want.entry.mtime, hash) {
                                Ok(()) => here(&new),
                                Err(_) => Get::Missing,
                            };
                        }
                        if matches!(fs.stat(to), Ok(Some(_))) {
                            return here(to);
                        }
                        // Served from wherever the server has it now, as `get_content` does.
                        let Some(place) =
                            db.read(|c| trove_server::shelf::locate(shelf_fs, c, FOLDER, hash)).unwrap()
                        else {
                            return Get::Missing;
                        };
                        match shelf_fs.data(&place.path) {
                            Ok(d)
                                if Content::of(&d).hash == *hash
                                    && fs.write(to, &w.contents[hash], 0).is_ok() =>
                            {
                                here(to)
                            }
                            _ => Get::Missing,
                        }
                    },
                )?;
                self.failed[i] = applied.failed;
                if !c.fs.crashed() {
                    // Written down, and only then the old files go.
                    saved = c.saved.clone();
                    c.clear(applied.old);
                }
                for (id, new) in applied.settled {
                    if !lossy || rng.chance(0.8) {
                        let t = c.tend(&id, new)?;
                        fill(&c.fs, t);
                    }
                }
            }
            Ok(())
        })();
        if self.clients[i].fs.reboot() {
            self.clients[i].saved = saved;
            self.clients[i].restart(now).map_err(|e| format!("restart: {e}"))?;
            return Ok(());
        }
        run.map_err(|e| format!("device {i}: {e}"))
    }

    /// Where the directory is that a device has instead of the whole folder, as far as it knows.
    fn top_path(&self, i: usize) -> Result<Option<String>, ()> {
        let st = &self.clients[i].saved.st;
        let Some(top) = &st.top else { return Ok(None) };
        match st.remote.get(top) {
            Some(r) if !r.deleted => Ok(Some(top.clone())),
            _ => Err(()),
        }
    }

    /// The index as a device has it at the end, if it leaves out nothing. `None` if its directory is gone.
    fn index_for(&self, i: usize) -> Option<Vec<(String, Option<Vec<u8>>)>> {
        let index = self.index_tree();
        let Some(top) = &self.clients[i].saved.st.top else { return Some(index) };
        let e = self.db.read(|c| index::entry(c, top)).unwrap().filter(|e| e.deleted_at.is_none())?;
        let p = self.db.read(|c| index::path(c, e.parent.as_deref(), &e.name)).unwrap();
        let above = format!("{}/", &p[1..]);
        Some(index.into_iter().filter_map(|(p, d)| Some((p.strip_prefix(&above)?.to_string(), d))).collect())
    }

    /// Everything can be read, everything arrives.
    fn calm(&mut self, rounds: usize) -> Result<bool, Failure> {
        let mut quiet = 0;
        for _ in 0..rounds {
            self.t += 4_000_000; // Past every retry delay.
            let before = self.db.read(|c| index::head(c, FOLDER)).unwrap();
            self.library(false, false)?;
            for i in 0..self.clients.len() {
                self.device(i, 9, false, false)?;
            }
            self.library(false, false)?;
            let after = self.db.read(|c| index::head(c, FOLDER)).unwrap();
            if before == after
                && self.shelf.idle()
                && self.touched.is_empty()
                && self.clients.iter().all(|c| c.idle().unwrap() && c.saved.position.cursor == after)
            {
                quiet += 1;
                if quiet == 3 {
                    return Ok(true);
                }
            } else {
                quiet = 0;
            }
        }
        Ok(false)
    }

    /// Somebody leaves out a directory of the server on a device, or wants one back.
    fn choose(&mut self, i: usize) -> Result<(), Failure> {
        let c = &mut self.clients[i];
        let mut ids = c.saved.st.skipped.clone();
        let mut out: Vec<String> = ids.iter().cloned().collect();
        out.sort();
        if !out.is_empty() && self.r.chance(0.4) {
            ids.remove(self.r.pick(&out));
        } else {
            let remote = c.saved.st.remote.values();
            let mut dirs: Vec<_> =
                remote.filter(|r| !r.deleted && r.kind.is_dir()).map(|r| r.id.clone()).collect();
            dirs.retain(|d| Some(d) != c.saved.st.top.as_ref());
            dirs.sort();
            if dirs.is_empty() {
                return Ok(());
            }
            ids.insert(self.r.pick(&dirs).clone());
        }
        if self.w.trace {
            println!("  d{i} leaves out {ids:?}");
        }
        c.skip(ids).map(drop).map_err(|e| format!("skip: {e}"))
    }

    /// What a device should have: the index without what it leaves out.
    fn wanted_tree(&self, i: usize) -> Vec<(String, Option<Vec<u8>>)> {
        let st = &self.clients[i].saved;
        let mut out: Vec<String> = Vec::new();
        for id in &st.st.skipped {
            if let Some(e) = self.db.read(|c| index::entry(c, id)).unwrap().filter(|e| e.deleted_at.is_none())
            {
                let p = self.db.read(|c| index::path(c, e.parent.as_deref(), &e.name)).unwrap();
                out.push(p[1..].to_string());
            }
        }
        let above = st.st.top.as_ref().map(|top| {
            let e = self.db.read(|c| index::entry(c, top)).unwrap().unwrap();
            let p = self.db.read(|c| index::path(c, e.parent.as_deref(), &e.name)).unwrap();
            format!("{}/", &p[1..])
        });
        let above = above.unwrap_or_default();
        out.retain(|p| !above.starts_with(&format!("{p}/")));
        let inside = |p: &str| out.iter().any(|o| p == o || p.starts_with(&format!("{o}/")));
        let mine = self.index_tree().into_iter().filter(|(p, _)| p.starts_with(&above) && !inside(p));
        mine.map(|(p, d)| (p[above.len()..].to_string(), d)).collect()
    }

    fn sendable(&self, data: &[u8]) -> bool {
        let hash = Content::of(data).hash;
        let place = self.db.read(|c| trove_server::shelf::locate(&self.shelf.fs, c, FOLDER, &hash)).unwrap();
        place.is_some_and(|p| self.shelf.fs.data(&p.path).is_ok_and(|d| d == data))
    }

    fn index_tree(&self) -> Vec<(String, Option<Vec<u8>>)> {
        self.db
            .read(|c| {
                let mut v = Vec::new();
                for e in index::entries(c, "WHERE folder_id=?1 AND deleted_at IS NULL", [FOLDER])? {
                    let p = index::path(c, e.parent.as_deref(), &e.name)?;
                    v.push((p[1..].to_string(), e.content.map(|h| self.w.contents[&h].clone())));
                }
                v.sort();
                Ok(v)
            })
            .unwrap()
    }
}

/// `data` is `None` if sending it would mean downloading it first.
fn upload(db: &Db, fs: &MemFs, content: &Content, data: Option<&Vec<u8>>, now: i64) -> bool {
    db.write_at(now, Actor::none(), |tx| {
        if index::available(tx.c, FOLDER, &content.hash)? {
            return Ok(());
        }
        let Some(data) = data else {
            return Err(trove_server::error::ApiError::invalid("it is not here"));
        };
        index::put_content(tx.c, &content.hash, content.size, &content.blocks)?;
        fs.write(&part(&content.hash), data, 0)?;
        tx.c.execute(
            "INSERT INTO upload VALUES (?1, ?2, x'', 1, ?3) ON CONFLICT DO UPDATE SET complete=1",
            (FOLDER, content.hash.as_bytes(), now),
        )?;
        Ok(())
    })
    .is_ok()
}

fn fill(fs: &MemFs, t: Tended) {
    if let Tended::Fill(path, _) = t {
        fs.open(&path);
    }
}

fn show(t: &[(String, Option<Vec<u8>>)]) -> String {
    let one = |(p, d): &(String, Option<Vec<u8>>)| match d {
        None => format!("{p}/"),
        Some(d) => format!("{p}={}", String::from_utf8_lossy(d)),
    };
    t.iter().map(one).collect::<Vec<_>>().join(" ")
}

/// How many runs with a part ended with that part still there.
static WITH_PART: AtomicU64 = AtomicU64::new(0);

fn run(seed: u64, trace: bool, part: bool) -> Result<(), Failure> {
    trove_core::id::fix_random_for_tests(seed);
    let mut s = Sim::new(seed, trace, part);
    let steps = *s.r.pick(&[30, 120, 300]);
    let crashes = s.r.chance(0.5);
    for _ in 0..steps {
        s.t += s.r.below(20_000) as i64;
        let who = s.r.below(s.clients.len() + 1);
        for (i, c) in s.clients.iter().enumerate() {
            c.fs.set_time(s.t + s.skew[i]);
        }
        s.shelf.fs.set_time(s.t);
        let crash = crashes && s.r.chance(0.08);
        let what = s.r.below(100);
        if who == s.clients.len() {
            // The server's disk is changed by other programs too.
            if what < 45 {
                s.say("server disk");
                let fs = &s.shelf.fs;
                fs.outside(|| act(fs, &mut s.r, &mut s.w, s.t));
            } else {
                s.say("library");
                s.library(true, crash)?;
            }
            continue;
        }
        if s.skips && s.r.chance(0.05) {
            s.choose(who)?;
        }
        match what {
            0..50 => {
                s.say(&format!("d{who}"));
                let now = s.t + s.skew[who];
                let fs = &s.clients[who].fs;
                act(fs, &mut s.r, &mut s.w, now);
                if fs.on_demand() {
                    // The system frees some files, and people open and right-click others.
                    let r = &mut s.r;
                    if r.chance(0.3) {
                        fs.free_some(|| r.chance(0.5));
                    }
                    for (p, _) in fs.tree() {
                        match r.below(20) {
                            0 | 1 => fs.open(&p),
                            2 => fs.wish(&p, true),
                            3 => fs.wish(&p, false),
                            _ => {}
                        }
                    }
                }
            }
            50..62 => s.device(who, 0, true, crash)?,
            62..74 => s.device(who, 1, true, crash)?,
            74..86 => s.device(who, 2, true, crash)?,
            86..96 => s.device(who, 3, true, crash)?,
            _ if !s.w.sent.is_empty() => {
                // An old request arrives late.
                let (d, body) = s.r.pick(&s.w.sent).clone();
                let mut net = Net {
                    db: &s.db,
                    device: d,
                    now: s.t,
                    lossy: false,
                    rng: &mut s.r,
                    w: &mut s.w,
                    touched: &mut s.touched,
                };
                net.deliver(d, &body);
            }
            _ => {}
        }
    }

    if part {
        // Renaming a directory on a disk that cannot tell is deleting it and making another.
        s.calm(1)?;
        if (0..s.clients.len()).any(|i| s.top_path(i).is_err()) {
            return Ok(());
        }
    }
    if s.skips {
        // With nothing stuck, a device has exactly what it did not leave out. What people made under the
        // name of something left out stays where it is, and does not sync.
        let poison = std::mem::take(&mut s.w.poison);
        let quiet = s.calm(40)?;
        // A change that was stuck until now can have deleted that directory. The app then only listens.
        if (0..s.clients.len()).any(|i| s.top_path(i).is_err()) {
            return Ok(());
        }
        if !quiet {
            let mut why = "does not come to rest with directories left out".to_string();
            for (i, c) in s.clients.iter().enumerate() {
                for id in c.saved.pending.iter() {
                    let (b, r) = (c.saved.base(id).unwrap(), c.saved.remote(id).unwrap());
                    let hidden = c.saved.hidden(id).unwrap();
                    why += &format!("\n d{i} waits for {id}, hidden {hidden}\n  {b:?}\n  {r:?}");
                }
            }
            return Err(why);
        }
        for (i, c) in s.clients.iter().enumerate() {
            let opt = Options { settle_ms: 0, ..Options::new(s.t) };
            let d = trove_engine::scan::scan(&c.fs, &c.saved, &Marks::everything(), &opt).unwrap();
            let own: Vec<String> =
                d.issues.iter().filter(|i| i.issue == "name_skipped").map(|i| i.path.clone()).collect();
            let mut tree = c.fs.tree();
            tree.retain(|(p, _)| !own.iter().any(|o| p == o || p.starts_with(&format!("{o}/"))));
            let wanted = s.wanted_tree(i);
            if tree != wanted {
                return Err(format!("d{i} leaves out the wrong things{}", compare(&wanted, &tree)));
            }
        }
        s.w.poison = poison;
        for c in &mut s.clients {
            c.skip([]).map_err(|e| format!("skip: {e}"))?;
        }
    }

    // Some items are still stuck. Everything else has to get through.
    s.calm(12)?;
    let index = s.index_tree();
    let held = |d: &Option<Vec<u8>>| d.as_ref().is_some_and(|d| s.w.poison.contains(d));
    let on_server: HashSet<_> = index.iter().filter_map(|t| t.1.clone()).collect();
    let disks: Vec<(String, Vec<_>)> = s
        .clients
        .iter()
        .enumerate()
        .map(|(i, c)| (format!("d{i}"), c.fs.tree()))
        .chain([("server disk".to_string(), s.shelf.fs.tree())])
        .collect();
    let expected = |n: &str| match n.strip_prefix('d').and_then(|i| i.parse().ok()) {
        Some(i) => s.index_for(i),
        None => Some(index.clone()),
    };
    for (n, tree) in &disks {
        let Some(index) = expected(n) else { return Ok(()) };
        for (p, d) in tree {
            if let Some(data) = d
                && !held(d)
                && !s.w.killed.contains(data)
                && !on_server.contains(data)
            {
                return Err(format!(
                    "held up by a stuck item: {p} on {n} ({})",
                    String::from_utf8_lossy(data)
                ));
            }
        }
        // A stuck edit on the server's own disk leaves nothing to send for that file.
        let sendable = index.iter().all(|t| t.1.as_ref().is_none_or(|d| s.sendable(d)));
        if sendable && !tree.iter().any(|t| held(&t.1)) && !index.iter().any(|t| held(&t.1)) && *tree != index
        {
            return Err(format!(
                "{n} has nothing stuck but differs{}\n issues {:?}",
                compare(&index, tree),
                s.clients
                    .iter()
                    .map(|c| (&c.saved.pending, c.outgoing().unwrap().is_some()))
                    .collect::<Vec<_>>()
            ));
        }
    }

    // Once they can be read, everything has to agree.
    s.w.poison.clear();
    let quiet = s.calm(40)?;
    if trace {
        s.db.read(|c| {
            let mut q =
                c.prepare("SELECT seq, type, message, data FROM event WHERE type LIKE 'file.%' ORDER BY id")?;
            let mut rows = q.query([])?;
            while let Some(r) = rows.next()? {
                let (seq, m, d): (Option<i64>, String, String) = (r.get(0)?, r.get(2)?, r.get(3)?);
                let d: serde_json::Value = serde_json::from_str(&d)?;
                let hash = d["content_hash"].as_str().and_then(|h| h.parse::<Hash>().ok());
                let data = hash.map(|h| String::from_utf8_lossy(&s.w.contents[&h]).into_owned());
                println!("event {seq:?} {m} {}", data.unwrap_or_default());
            }
            Ok(())
        })
        .unwrap();
    }
    for (i, c) in s.clients.iter().enumerate() {
        let t = c.fs.tree();
        let Some(index) = s.index_for(i) else { return Ok(()) };
        if t != index {
            return Err(format!("d{i} differs{}\n issues {:?}", compare(&index, &t), s.failed[i]));
        }
        // Everything in an on-demand folder ends up marked, with the user's wishes fulfilled.
        for (p, _) in t.iter().filter(|_| c.fs.on_demand()) {
            let m = c.fs.stat(p).unwrap().unwrap().cloud;
            if !m.is_settled() {
                return Err(format!("d{i} has not tended to {p}: {m:?}"));
            }
        }
        // Freeing everything looks like nothing at all.
        if c.fs.on_demand() {
            c.fs.free_some(|| true);
            let opt = Options { settle_ms: 0, ..Options::new(s.t) };
            let d = trove_engine::scan::scan(&c.fs, &c.saved, &Marks::everything(), &opt).unwrap();
            if !d.is_clean() || !d.issues.is_empty() || !d.unsettled.is_empty() {
                return Err(format!(
                    "d{i} sees changes after freeing: {:?} {:?} {:?}",
                    d.gone, d.modified, d.issues
                ));
            }
        }
    }
    if part {
        WITH_PART.fetch_add(1, Ordering::Relaxed);
    }
    let index = s.index_tree();
    let t = s.shelf.fs.tree();
    if t != index {
        return Err(format!(
            "server disk differs{}\n issues {:?}\n pending {:?}",
            compare(&index, &t),
            s.shelf.issues,
            s.shelf.pending
        ));
    }
    if !quiet {
        return Err("does not come to rest".into());
    }
    let live: HashSet<_> = index.iter().filter_map(|t| t.1.clone()).collect();
    let lost: Vec<_> =
        s.w.made
            .iter()
            .filter(|d| !live.contains(*d) && !s.w.killed.contains(*d))
            .map(|d| String::from_utf8_lossy(d))
            .collect();
    if !lost.is_empty() {
        return Err(format!("lost {lost:?}\n index {}", show(&index)));
    }
    if let Some((p, _)) = index.iter().find(|t| t.0.contains(".trove-move-") || t.0.contains("recovered-")) {
        return Err(format!("temporary name left behind: {p}"));
    }
    // Every old version is where the index says, with the right bytes.
    s.db.read(|c| {
        let mut q = c.prepare("SELECT version_id, content_hash, placed FROM version")?;
        let rows = q.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, index::hash_col(r, 1)?.unwrap(), r.get::<_, bool>(2)?))
        })?;
        for r in rows {
            let (id, hash, placed) = r?;
            let data = s.shelf.fs.data(&trove_server::shelf::version_path(&id)).ok();
            if !placed || data.as_ref() != Some(&s.w.contents[&hash]) {
                return Err(trove_server::error::ApiError::invalid(format!(
                    "version {id} placed={placed} {data:?}"
                )));
            }
        }
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    let left: Vec<_> =
        s.shelf.fs.names(STAGING).unwrap().into_iter().filter(|n| !n.ends_with(".part")).collect();
    if !left.is_empty() {
        return Err(format!("left in staging: {left:?}"));
    }
    Ok(())
}

/// What is only in the index, and only on a disk.
fn compare(index: &[(String, Option<Vec<u8>>)], disk: &[(String, Option<Vec<u8>>)]) -> String {
    let only = |a: &[(String, Option<Vec<u8>>)], b: &[(String, Option<Vec<u8>>)]| {
        show(&a.iter().filter(|x| !b.contains(x)).cloned().collect::<Vec<_>>())
    };
    format!("\n only in the index: {}\n only on disk: {}", only(index, disk), only(disk, index))
}

fn show_ops(ops: &[Op]) -> String {
    let one = |o: &Op| match o {
        Op::Create { entry_id, parent_id, name, .. } => format!("create {entry_id} {name} in {parent_id:?}"),
        Op::Move { entry_id, parent_id, name } => format!("move {entry_id} {name} in {parent_id:?}"),
        Op::Modify { entry_id, .. } => format!("modify {entry_id}"),
        Op::Delete { entry_id, .. } => format!("delete {entry_id}"),
    };
    ops.iter().map(one).collect::<Vec<_>>().join("; ")
}

fn guarded(seed: u64, trace: bool, part: bool) -> Result<(), Failure> {
    std::panic::catch_unwind(|| run(seed, trace, part)).unwrap_or_else(|e| {
        let m =
            e.downcast_ref::<String>().cloned().or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()));
        Err(format!("panic: {}", m.unwrap_or_default()))
    })
}

#[test]
fn all_disks_converge_and_nothing_is_lost() {
    converge(false);
}

/// The same when some devices have only one directory of the folder, which can be moved and renamed.
#[test]
fn a_part_converges_with_the_whole() {
    converge(true);
    assert!(std::env::var("TROVE_SEED").is_ok() || WITH_PART.load(Ordering::Relaxed) > 100);
}

fn converge(part: bool) {
    if let Ok(seed) = std::env::var("TROVE_SEED") {
        guarded(seed.parse().unwrap(), true, part).unwrap();
        return;
    }
    let n: u64 = std::env::var("TROVE_SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(600);
    let first: u64 = std::env::var("TROVE_FIRST").ok().and_then(|s| s.parse().ok()).unwrap_or(0);
    let next = AtomicU64::new(first);
    let failed: Mutex<BTreeMap<u64, Failure>> = Mutex::default();
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    let seed = next.fetch_add(1, Ordering::Relaxed);
                    if seed >= first + n {
                        return;
                    }
                    if let Err(e) = guarded(seed, false, part) {
                        failed.lock().unwrap().insert(seed, e);
                    }
                }
            });
        }
    });
    let failed = failed.into_inner().unwrap();
    for (seed, e) in failed.iter().take(6) {
        println!("seed {seed}: {e}\n");
    }
    println!("part still there in {WITH_PART:?}");
    assert!(failed.is_empty(), "{} of {n} runs failed: {:?}", failed.len(), failed.keys());
}

/// Someone edits a file on the server's disk and renames it, while a device changes the same file. The scan
/// that finds the new name does not get to the end, so it takes the file for a new one.
#[test]
fn an_edit_renamed_in_an_unfinished_scan_is_kept() {
    for identity in [false, true] {
        let mut s = Sim::new(1, false, false);
        s.shelf = Shelf::new(MemFs::new(identity), folder());
        s.shelf.grace_ms = 0;
        let scan = |s: &mut Sim, max_new: usize| {
            s.t += 100_000;
            s.shelf.fs.set_time(s.t);
            let opt = Options { settle_ms: 0, max_new, ..Options::new(s.t) };
            s.shelf.scan(&s.db, &Marks::everything(), &opt).unwrap();
        };
        let put = |s: &Sim, path: &str, data: &[u8]| {
            s.shelf.fs.outside(|| s.shelf.fs.write(path, data, s.t).unwrap());
        };
        put(&s, "A", b"old");
        s.shelf.fs.mkdir("dir").unwrap();
        scan(&mut s, 1000);
        put(&s, "A", b"mine");
        scan(&mut s, 1000);

        let entry =
            s.db.read(|c| index::entries(c, "WHERE folder_id=?1 AND name='A'", [FOLDER])).unwrap().remove(0);
        let theirs = Content::of(b"theirs");
        assert!(upload(&s.db, &s.shelf.fs, &theirs, Some(&b"theirs".to_vec()), s.t));
        let op = Op::Modify {
            entry_id: entry.id,
            base_content: Content::of(b"old").hash,
            data: trove_core::proto::Data::new(&theirs, s.t),
        };
        let body = serde_json::to_vec(&Batch { batch: 1, ops: vec![op] }).unwrap();
        s.db.write_at(s.t, actor(0), |tx| sync::submit(tx, folder(), "dev_0", &body)).unwrap();
        s.shelf.fs.outside(|| s.shelf.fs.rename("A", "a").unwrap());

        scan(&mut s, 1);
        for _ in 0..4 {
            scan(&mut s, 1000);
            s.shelf.pending.extend(s.db.read(|c| trove_server::shelf::differing(c, FOLDER)).unwrap());
            s.shelf.apply(&s.db, s.t).unwrap();
        }
        let tree = s.shelf.fs.tree();
        for data in ["mine", "theirs"] {
            assert!(
                tree.iter().any(|t| t.1.as_deref() == Some(data.as_bytes())),
                "identity {identity}, lost {data}: {}",
                show(&tree)
            );
        }
    }
}

/// Two devices move two directories into each other. One of them had to step aside first.
#[test]
fn a_move_that_would_cycle_leaves_no_temporary_name() {
    let s = Sim::new(1, false, false);
    let send = |batch: u64, ops: Vec<Op>| -> BatchResponse {
        let body = serde_json::to_vec(&Batch { batch, ops }).unwrap();
        let r = s.db.write_at(s.t, actor(0), |tx| sync::submit(tx, folder(), "dev_0", &body)).unwrap();
        serde_json::from_slice(&r.0).unwrap()
    };
    let (a, b) = (trove_core::id::new("ent_", T0), trove_core::id::new("ent_", T0));
    let make = |id: &String, name: &str| Op::Create {
        entry_id: id.clone(),
        kind: trove_core::proto::Kind::Dir,
        parent_id: None,
        name: name.into(),
        data: None,
    };
    let to = |id: &String, parent_id: Option<&String>, name: &str| Op::Move {
        entry_id: id.clone(),
        parent_id: parent_id.cloned(),
        name: name.into(),
    };
    send(1, vec![make(&a, "a"), make(&b, "b"), to(&b, Some(&a), "b")]);
    let temp = format!("{}{a}", trove_core::name::TEMP_PREFIX);
    send(2, vec![to(&a, None, &temp), to(&a, Some(&b), "new")]);
    assert_eq!(s.index_tree(), [("new".to_string(), None), ("new/b".to_string(), None)]);
}
