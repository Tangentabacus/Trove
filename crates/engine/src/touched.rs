//! Turns news from a file watcher into directories to look at.

use crate::{
    Result,
    fs::{FileKind, Fs, split},
    scan::Marks,
    state::{Parent, State},
};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use trove_core::name;

/// A path is looked at once it has been quiet for this long,
const QUIET: Duration = Duration::from_secs(2);
/// or after this long if it never is.
const PATIENCE: Duration = Duration::from_secs(30);
const MOST: usize = 100_000;

/// Paths with news from the watcher: when it began, and the latest.
#[derive(Default)]
pub struct Touched(HashMap<String, (Instant, Instant)>);

impl Touched {
    /// Returns false if there is so much news that comparing everything is less work.
    pub fn add(&mut self, path: String) -> bool {
        let now = Instant::now();
        self.0.entry(path).or_insert((now, now)).1 = now;
        if self.0.len() > MOST {
            self.0.clear();
        }
        !self.0.is_empty()
    }
    /// Looks at a path again later, unless there is newer news about it.
    pub fn again(&mut self, path: String) {
        let now = Instant::now();
        self.0.entry(path).or_insert((now, now));
    }
    pub fn clear(&mut self) {
        self.0.clear();
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn due(&self) -> Option<Instant> {
        self.0.values().map(|(a, b)| (*b + QUIET).min(*a + PATIENCE)).min()
    }

    /// The directories of paths that have gone quiet. Paths that are as `base` has them are left out,
    /// because that is what the engine itself just wrote.
    pub fn sort<F: Fs, S: State>(&mut self, fs: &F, st: &S) -> Result<Marks> {
        let now = Instant::now();
        let mut due = Vec::new();
        self.0.retain(|p, (a, b)| {
            let ready = now >= (*b + QUIET).min(*a + PATIENCE);
            if ready {
                due.push(p.clone());
            }
            !ready
        });
        let mut marks = Marks::default();
        for path in due {
            let (parent, whole) = nearest(st, split(&path).0)?;
            if whole {
                let name = split(&path).1;
                let known = st.base_child(parent.as_deref(), &name::key(name))?;
                let there = fs.stat(&path).unwrap_or(None);
                let same = match (&known, &there) {
                    (None, None) => true,
                    (Some(b), Some(m)) if b.name == name => match m.kind {
                        FileKind::File => !b.kind.is_dir() && m.stat.unchanged(&b.stat),
                        FileKind::Dir => b.kind.is_dir() && m.stat.file_id == b.stat.file_id,
                        FileKind::Other | FileKind::Away => false,
                    },
                    _ => false,
                };
                // The user may have asked to keep it here or to free it, which changes nothing else.
                let settled = !fs.on_demand() || there.is_none_or(|m| m.cloud.is_settled());
                if same && settled {
                    continue;
                }
            }
            marks.dirs.insert(parent);
        }
        Ok(marks)
    }
}

/// The deepest directory on the way to `dir` that `base` knows, and whether that is `dir` itself.
pub fn nearest<S: State>(st: &S, dir: &str) -> Result<(Parent, bool)> {
    let mut at: Parent = None;
    for part in dir.split('/').filter(|p| !p.is_empty()) {
        match st.base_child(at.as_deref(), &name::key(part))? {
            Some(b) if b.kind.is_dir() => at = Some(b.id),
            _ => return Ok((at, false)),
        }
    }
    Ok((at, true))
}
