//! How hard this machine works, and what holds it back (docs/live.md). Everything is read from files that the
//! kernel keeps anyway, so looking costs next to nothing, also on a very old machine.

use crate::meter::Sample;
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    time::Instant,
};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Cpu {
    total: u64,
    idle: u64,
    count: u64,
}

fn read_cpu(text: &str) -> Option<Cpu> {
    let mut lines = text.lines();
    // The columns after the eighth are counted in the first two already.
    let n: Vec<u64> = lines
        .next()?
        .strip_prefix("cpu ")?
        .split_whitespace()
        .take(8)
        .map_while(|x| x.parse().ok())
        .collect();
    let count = lines.take_while(|l| l.starts_with("cpu")).count().max(1) as u64;
    // Waiting for a disk is not work for the processor.
    Some(Cpu { total: n.iter().sum(), idle: n.get(3)? + n.get(4).unwrap_or(&0), count })
}

/// Processor time that Trove has used, from `/proc/self/stat`.
fn read_own(text: &str) -> Option<u64> {
    // The name comes in brackets and may hold anything.
    let n: Vec<&str> = text.rsplit_once(')')?.1.split_whitespace().collect();
    Some(n.get(11)?.parse::<u64>().ok()? + n.get(12)?.parse::<u64>().ok()?)
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Disk {
    ops: u64,
    read: u64,
    written: u64,
    /// Milliseconds that requests took, all added up.
    waited: u64,
    /// Milliseconds with at least one request under way.
    busy: u64,
}

fn read_disks(text: &str) -> Vec<(&str, Disk)> {
    text.lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace().skip(2);
            let name = f.next()?;
            let n: Vec<u64> = f.map_while(|x| x.parse().ok()).collect();
            // A sector is 512 bytes here, whatever the disk says.
            Some((
                name,
                Disk {
                    ops: n.first()? + n.get(4)?,
                    read: n[2] * 512,
                    written: n.get(6)? * 512,
                    waited: n[3] + n.get(7)?,
                    busy: *n.get(9)?,
                },
            ))
        })
        .collect()
}

fn field(text: &str, name: &str) -> Option<u64> {
    text.lines()
        .find_map(|l| l.strip_prefix(name)?.trim_start_matches(':').split_whitespace().next()?.parse().ok())
}

/// Memory in use in percent of what the container may use, by the newer or the older way that Linux tells it.
fn contained(at: &Path) -> Option<f32> {
    let ways = [
        ("memory.max", "memory.current", "memory.stat", ""),
        ("memory/memory.limit_in_bytes", "memory/memory.usage_in_bytes", "memory/memory.stat", "total_"),
    ];
    ways.iter().find_map(|(max, now, stat, all)| {
        let n = |f: &str| fs::read_to_string(at.join(f)).ok()?.trim().parse::<u64>().ok();
        let (max, now) = (n(max)?, n(now)?);
        let stat = fs::read_to_string(at.join(stat)).ok()?;
        // Copies of files give way when memory is needed.
        let cache =
            field(&stat, &format!("{all}inactive_file "))? + field(&stat, &format!("{all}active_file "))?;
        Some(share(now.saturating_sub(cache) as f64, max as f64))
    })
}

/// Memory in use in percent, by the machine or by the container if that has a limit of its own.
fn memory() -> Option<f32> {
    let text = fs::read_to_string("/proc/meminfo").ok()?;
    let total = field(&text, "MemTotal:")?;
    // Very old kernels do not say what is available.
    let free = field(&text, "MemAvailable:")
        .or_else(|| Some(field(&text, "MemFree:")? + field(&text, "Buffers:")? + field(&text, "Cached:")?))?;
    let all = 100.0 - share(free as f64, total as f64);
    Some(contained(Path::new("/sys/fs/cgroup")).map_or(all, |o| all.max(o)))
}

fn share(part: f64, of: f64) -> f32 {
    if of > 0.0 { (part / of * 100.0).clamp(0.0, 100.0) as f32 } else { 0.0 }
}

/// Whether a disk is at its limit. One without moving parts does many things at once, so for it, always having
/// something to do does not mean that. Long waits do.
fn full(busy: f32, wait: f32, spins: bool) -> bool {
    busy >= FULL && (spins || wait >= 30.0)
}
/// Whether one disk, by how busy and whether full, matters more than another. A full one always does.
fn worse(a: (f32, bool), b: (f32, bool)) -> bool {
    (a.1, a.0) > (b.1, b.0)
}

/// Received and sent bytes of real network ports, and how fast the fastest is in bits per second. In most
/// containers there are none to see.
fn ports() -> Option<(u64, u64, u64)> {
    let text = fs::read_to_string("/proc/net/dev").ok()?;
    let (mut received, mut sent, mut speed, mut any) = (0, 0, 0, false);
    for l in text.lines() {
        let Some((name, rest)) = l.split_once(':') else { continue };
        let at = Path::new("/sys/class/net").join(name.trim());
        if !at.join("device").exists() {
            continue;
        }
        let n: Vec<u64> = rest.split_whitespace().map_while(|x| x.parse().ok()).collect();
        let (Some(r), Some(s)) = (n.first(), n.get(8)) else { continue };
        (received, sent, any) = (received + r, sent + s, true);
        // No cable gives -1, and Wi-Fi an error.
        let mbit = fs::read_to_string(at.join("speed")).ok().and_then(|s| s.trim().parse::<u64>().ok());
        speed = speed.max(mbit.unwrap_or(0) * 1_000_000);
    }
    any.then_some((received, sent, speed))
}

/// The disks that a file system is on, or `None` if that cannot be told.
fn disks_of(path: &Path) -> Option<Vec<String>> {
    use std::os::unix::fs::MetadataExt;
    let dev = fs::metadata(path).ok()?.dev();
    let at = format!("/sys/dev/block/{}:{}", rustix::fs::major(dev), rustix::fs::minor(dev));
    let sys = fs::canonicalize(at).ok()?;
    let mut out = Vec::new();
    under(&sys, &mut out, 0);
    (!out.is_empty()).then_some(out)
}
/// Goes from partitions, RAID and encryption down to the disks themselves.
fn under(sys: &Path, out: &mut Vec<String>, depth: u32) {
    let below: Vec<PathBuf> = fs::read_dir(sys.join("slaves"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| fs::canonicalize(e.path()).ok())
        .collect();
    if below.is_empty() || depth > 5 {
        let whole = if sys.join("partition").exists() { sys.parent().unwrap_or(sys) } else { sys };
        out.extend(whole.file_name().map(|n| n.to_string_lossy().into_owned()));
    }
    below.iter().for_each(|b| under(b, out, depth + 1));
}

/// What the machine did before the present moment, to compare with.
#[derive(Default)]
pub struct Gauge {
    at: Option<Instant>,
    cpu: Option<Cpu>,
    own: Option<u64>,
    disks: HashMap<String, Disk>,
    /// Whether a name is a disk that one can touch, and whether that spins.
    kinds: HashMap<String, Option<bool>>,
    swapped: Option<u64>,
    ports: Option<(u64, u64, u64)>,
    own_disk: Option<u64>,
}

impl Gauge {
    /// Adds the state of the machine since the last call. `cores` is how many Trove may use, and `ours` are the
    /// disks that hold its files, if they are known.
    pub fn read(&mut self, s: &mut Sample, cores: usize, ours: Option<&[String]>) {
        let now = Instant::now();
        let secs = self.at.replace(now).map_or(0.0, |t| (now - t).as_secs_f64());
        let first = secs <= 0.0;
        let text = |p: &str| fs::read_to_string(p).unwrap_or_default();

        let (cpu, own) = (read_cpu(&text("/proc/stat")), read_own(&text("/proc/self/stat")));
        if let (Some(a), Some(b)) = (self.cpu, cpu) {
            let total = b.total.saturating_sub(a.total) as f64;
            s.cpu = Some(share(total - b.idle.saturating_sub(a.idle) as f64, total));
            if let (Some(x), Some(y)) = (self.own, own) {
                let mine = y.saturating_sub(x) as f64;
                s.own_cpu = Some(share(mine, total));
                // A container can be allowed less than the whole machine.
                s.own_limit = Some(share(mine * b.count as f64, total * cores.max(1) as f64));
            }
        }
        (self.cpu, self.own) = (cpu, own);

        let mut busiest: Option<(f32, bool, String)> = None;
        for (name, d) in read_disks(&text("/proc/diskstats")) {
            let kind = self.kinds.entry(name.into()).or_insert_with(|| {
                let at = Path::new("/sys/block").join(name);
                let spins = || fs::read_to_string(at.join("queue/rotational")).is_ok_and(|v| v.trim() == "1");
                at.join("device").exists().then(spins)
            });
            if kind.is_none() {
                continue;
            }
            let Some(was) = self.disks.insert(name.into(), d).filter(|_| !first) else { continue };
            let (read, written) = (d.read.saturating_sub(was.read), d.written.saturating_sub(was.written));
            s.disk_read += (read as f64 / secs) as f32;
            s.disk_write += (written as f64 / secs) as f32;
            if ours.is_some_and(|o| !o.iter().any(|x| x == name)) {
                continue;
            }
            let busy = share(d.busy.saturating_sub(was.busy) as f64 / 1000.0, secs);
            let ops = d.ops.saturating_sub(was.ops);
            let wait = if ops > 0 { d.waited.saturating_sub(was.waited) as f32 / ops as f32 } else { 0.0 };
            let spins = *kind == Some(true);
            if busiest.as_ref().is_none_or(|b| worse((busy, full(busy, wait, spins)), (b.0, b.1))) {
                busiest = Some((busy, full(busy, wait, spins), name.into()));
            }
        }
        if let Some((busy, full, name)) = busiest {
            (s.disk, s.disk_full, s.disk_name) = (Some(busy), full, Some(name));
        }

        s.memory = memory();
        let vm = text("/proc/vmstat");
        let swapped = field(&vm, "pswpin ").zip(field(&vm, "pswpout ")).map(|(a, b)| (a + b) * 4096);
        if let Some((a, b)) = self.swapped.zip(swapped).filter(|_| !first) {
            s.swapped = (b.saturating_sub(a) as f64 / secs) as f32;
        }
        self.swapped = swapped;

        let ports = ports();
        if let Some((a, b)) = self.ports.zip(ports).filter(|_| !first) {
            let (r, t) = (b.0.saturating_sub(a.0) as f64 / secs, b.1.saturating_sub(a.1) as f64 / secs);
            s.network = Some([r as f32, t as f32]);
            s.link = (b.2 > 0).then(|| share(r.max(t) * 8.0, b.2 as f64));
        }
        self.ports = ports;

        let io = text("/proc/self/io");
        let own_disk = field(&io, "read_bytes:").zip(field(&io, "write_bytes:")).map(|(a, b)| a + b);
        if let Some((a, b)) = self.own_disk.zip(own_disk).filter(|_| !first) {
            s.own_disk = (b.saturating_sub(a) as f64 / secs) as f32;
        }
        self.own_disk = own_disk;
    }
}

/// The disks that hold these directories, or `None` if that cannot be told for each.
pub fn ours<'a>(paths: impl Iterator<Item = &'a Path>) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for p in paths {
        out.extend(disks_of(p)?);
    }
    out.sort();
    out.dedup();
    Some(out)
}

/// Memory that Trove itself uses.
pub fn own_memory() -> Option<u64> {
    field(&fs::read_to_string("/proc/self/status").ok()?, "VmRSS:").map(|k| k * 1024)
}

/// From how many percent something counts as full.
const FULL: f32 = 90.0;

/// One thing that is at its limit.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Strain {
    pub kind: &'static str,
    pub title: &'static str,
    /// What it means and what helps, in plain English and without names of files.
    pub text: String,
}

/// What holds the server back, by the average of a minute. The likeliest cause of the others comes first.
/// `spinning` says that Trove's own database is on a hard disk.
pub fn judge(s: &Sample, spinning: bool) -> Vec<Strain> {
    let mut out = Vec::new();
    let mut add = |kind, title, text: String| out.push(Strain { kind, title, text });
    let moved = s.upload + s.download;
    if s.memory.is_some_and(|m| m >= 97.0) || (s.memory.is_some_and(|m| m >= 85.0) && s.swapped > 2e6) {
        add("memory", "The memory is full", "The server has hardly any free memory left, which slows down everything on it, syncing too. Stop programs on it that you do not need, or give it more memory.".into());
    }
    if s.disk_full {
        let all = s.disk_read + s.disk_write;
        // Through Unraid's shares another program does the writing, so what was sent and received counts too.
        let whose = if s.own_disk.max(moved) * 3.0 >= all {
            "Trove is using most of it. Syncing goes only as fast as the disk, and everything arrives in the end."
        } else {
            "Other programs on the server are using most of it, so syncing gets what is left until they are done."
        };
        let name = s.disk_name.as_deref().unwrap_or("of the server");
        add(
            "disk",
            "A disk is at its limit",
            format!("The disk {name} is working as fast as it can. {whose}"),
        );
    }
    if s.cpu.is_some_and(|c| c >= FULL) || s.own_limit.is_some_and(|c| c >= FULL) {
        let own = s.own_limit.is_some_and(|c| c >= FULL)
            || s.own_cpu.zip(s.cpu).is_some_and(|(mine, all)| mine * 2.0 >= all);
        let text = if own {
            "Trove has all of the processor busy, with encrypting and checking files. Syncing goes on, only slower, until it has caught up."
        } else {
            "Other programs on the server keep the processor busy, so there is little left for syncing until they are done."
        };
        add("processor", "The processor is at its limit", text.into());
    }
    if s.database >= FULL {
        let mut text = String::from(
            "So many small changes arrive at once that writing them down takes all the time there is. They wait for their turn, and none is lost.",
        );
        if spinning {
            text += " Trove's own data is on a hard disk. On an SSD this goes many times faster.";
        }
        add("database", "Trove's database is at its limit", text);
    }
    if s.link.is_some_and(|l| l >= FULL) {
        add("network", "The network connection is full", "The server's network port is sending or receiving as fast as it can. Syncing goes only as fast as that.".into());
    }
    // One in a whole minute may be a stray.
    if s.refused > 0.05 {
        add("connections", "Too many connections", "More computers want to connect than this server can take at the same time, so some have to try again later.".into());
    }
    if s.waiting >= 1.0 {
        add("queue", "Uploads are waiting", "More uploads arrive at once than the server's memory has room for, so they take turns. Each still gets through.".into());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_kernels_figures_are_read() {
        let c = read_cpu("cpu  100 5 50 800 40 1 4 0 7 7\ncpu0 1 1\ncpu1 1 1\nintr 5\n").unwrap();
        assert_eq!(c, Cpu { total: 1000, idle: 840, count: 2 });
        let own = "7 (a) b) S 1 2 3 4 5 6 7 8 9 10 30 12 0 0 20 0";
        assert_eq!(read_own(own), Some(42));
        let d = read_disks("   8       0 sda 10 0 200 40 5 0 100 60 0 70 100 0 0 0 0\n   8 1 short 1\n");
        assert_eq!(d, [("sda", Disk { ops: 15, read: 102_400, written: 51_200, waited: 100, busy: 70 })]);
        assert_eq!(field("MemFree:  5 kB\nMemTotal:       99 kB\n", "MemTotal:"), Some(99));
        assert_eq!(field("pswpin 3\npswpout 4\n", "pswpout "), Some(4));
    }

    #[test]
    fn this_machine_can_be_measured() {
        let (mut g, mut s) = (Gauge::default(), Sample::default());
        g.read(&mut s, 1, None);
        assert!(s.cpu.is_none() && s.memory.is_some_and(|m| m > 0.0 && m <= 100.0));
        std::thread::sleep(std::time::Duration::from_millis(50));
        g.read(&mut s, 1, None);
        assert!(s.cpu.is_some_and(|c| (0.0..=100.0).contains(&c)));
        assert!(own_memory().is_some_and(|m| m > 1 << 20));
    }

    #[test]
    fn a_full_disk_is_not_hidden_by_a_busy_one() {
        // An SSD that always has something to do, and a hard disk that cannot keep up.
        let (ssd, disk) = ((100.0, full(100.0, 1.0, false)), (95.0, full(95.0, 8.0, true)));
        assert_eq!((ssd.1, disk.1, full(95.0, 40.0, false)), (false, true, true));
        assert!(worse(disk, ssd) && !worse(ssd, disk));
        assert!(worse((60.0, false), (50.0, false)));
    }

    #[test]
    fn containers_of_both_kinds() {
        let d = std::env::temp_dir().join(format!("trove-cgroup-{}", std::process::id()));
        let put = |f: &str, t: &str| fs::write(d.join(f), t).unwrap();
        fs::create_dir_all(d.join("memory")).unwrap();
        assert_eq!(contained(&d), None);
        put("memory/memory.limit_in_bytes", "1000\n");
        put("memory/memory.usage_in_bytes", "950\n");
        put(
            "memory/memory.stat",
            "inactive_file 1\nactive_file 1\ntotal_inactive_file 100\ntotal_active_file 50\n",
        );
        assert_eq!(contained(&d), Some(80.0));
        put("memory.max", "max\n");
        put("memory.current", "500\n");
        put("memory.stat", "inactive_file 60\nactive_file 40\n");
        // Without a limit of the newer kind.
        assert_eq!(contained(&d), Some(80.0));
        put("memory.max", "800\n");
        assert_eq!(contained(&d), Some(50.0));
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_cause_is_named() {
        let kinds = |s: &Sample| judge(s, false).iter().map(|x| x.kind).collect::<Vec<_>>();
        // Hard work alone is no trouble.
        let calm = Sample { cpu: Some(70.0), memory: Some(80.0), disk: Some(100.0), ..Sample::default() };
        assert_eq!(kinds(&calm), [""; 0]);
        let disk = Sample { disk_full: true, disk_write: 9e7, upload: 8e7, database: 95.0, ..calm.clone() };
        assert_eq!(kinds(&disk), ["disk", "database"]);
        assert!(judge(&disk, false)[0].text.contains("Trove is using most"));
        assert!(judge(&Sample { upload: 1e6, ..disk.clone() }, false)[0].text.contains("Other programs"));
        assert!(judge(&disk, true)[1].text.contains("SSD") && !judge(&disk, false)[1].text.contains("SSD"));

        let cpu = |all, own| Sample {
            cpu: Some(all),
            own_cpu: Some(own),
            own_limit: Some(own),
            ..Sample::default()
        };
        assert!(judge(&cpu(99.0, 80.0), false)[0].text.starts_with("Trove"));
        assert!(judge(&cpu(99.0, 5.0), false)[0].text.starts_with("Other"));
        // A container that may use one core of many.
        let small = Sample { own_limit: Some(99.0), ..cpu(12.0, 10.0) };
        assert!(judge(&small, false)[0].text.starts_with("Trove"));
        assert_eq!(kinds(&Sample { memory: Some(90.0), swapped: 5e6, ..Sample::default() }), ["memory"]);
        assert_eq!(
            kinds(&Sample { refused: 1.0, waiting: 2.0, link: Some(97.0), ..Sample::default() }),
            ["network", "connections", "queue"]
        );
    }
}
