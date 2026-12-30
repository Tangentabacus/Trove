//! Writes the answers to a batch into `base` (docs/protocol.md §7.3, Record).

use crate::{
    Issue, Result,
    fs::{Fs, STAGING, Stat, join, split},
    scan::Diff,
    state::{Base, State},
};
use std::{
    collections::{HashMap, HashSet},
    io,
};
use trove_core::{
    hash::Hash,
    id::EntryId,
    name,
    proto::{Kind, Op, OpResult, Status},
};

/// Two local items turned out to be one entry, so the disk has to change.
#[derive(Clone, Debug)]
pub enum Fix {
    /// The server has this file's content under an entry that is elsewhere on this disk.
    DropFile { path: String, stat: Stat, content: Hash, twin: EntryId },
    /// Put the contents of this directory into the entry `into`, and that entry in its place.
    /// `was` is where that entry is, as far as `base` knew.
    MergeDir { path: String, into: EntryId, was: Option<String> },
}

pub struct Recorded {
    pub fixes: Vec<Fix>,
    pub issues: Vec<(EntryId, Issue)>,
    /// Contents the server says it does not have.
    pub missing: Vec<Hash>,
    /// Changes that wait on the server until somebody says that they are meant.
    pub held: Vec<EntryId>,
    /// Entries whose `base` changed.
    pub touched: Vec<EntryId>,
}

/// `alias` carries merged IDs from one batch of a plan to the next.
pub fn record<S: State>(
    st: &mut S,
    diff: &Diff,
    ops: &[Op],
    results: &[OpResult],
    alias: &mut HashMap<EntryId, EntryId>,
) -> Result<Recorded> {
    let mut r = Recorded { fixes: vec![], issues: vec![], missing: vec![], held: vec![], touched: vec![] };
    let gone: HashSet<&EntryId> = diff.gone.iter().collect();
    for (op, res) in ops.iter().zip(results) {
        let al = |id: &str| alias.get(id).cloned().unwrap_or_else(|| id.into());
        let id = al(op.entry_id());
        r.touched.push(res.entry_id.clone());
        if res.status == Status::Rejected {
            let path = diff.seen.get(op.entry_id()).map_or("", |s| &s.path);
            match (res.reason.as_deref(), op.data()) {
                (Some("missing_content"), Some(d)) => r.missing.push(d.content_hash),
                (Some("held"), _) => r.held.push(op.entry_id().clone()),
                (Some("invalid_name" | "too_deep"), _) => {
                    let i = Issue::new("name_invalid", path, "The server does not accept this name");
                    r.issues.push((op.entry_id().clone(), i));
                }
                (reason, _) => {
                    let i = Issue::new("server_refused", path, reason.unwrap_or("refused"));
                    r.issues.push((op.entry_id().clone(), i));
                }
            }
            continue;
        }
        match op {
            Op::Create { entry_id, kind, parent_id, name, data } => {
                let Some(seen) = diff.seen.get(entry_id) else { continue };
                let stat = match kind {
                    Kind::File => seen.stat.clone(),
                    Kind::Dir => Stat { file_id: seen.stat.file_id.clone(), ..Stat::default() },
                };
                let sent = Base {
                    id: res.entry_id.clone(),
                    parent: parent_id.as_deref().map(al),
                    name: name.clone(),
                    kind: *kind,
                    content: data.as_ref().map(|d| d.content_hash),
                    stat,
                };
                let twin = if res.entry_id == *entry_id { None } else { st.base(&res.entry_id)? };
                if res.entry_id != *entry_id {
                    alias.insert(entry_id.clone(), res.entry_id.clone());
                }
                match twin.filter(|t| !gone.contains(&t.id)) {
                    None => st.put_base(sent)?,
                    Some(t) if *kind == Kind::Dir && t.kind == Kind::Dir => {
                        let was = st.base_path(Some(&t.id))?;
                        r.fixes.push(Fix::MergeDir { path: seen.path.clone(), into: t.id.clone(), was });
                        // Inside itself it cannot go. Then it stays, and takes in what the new one has.
                        if !inside(st, sent.parent.as_deref(), &t.id)? {
                            st.put_base(Base { parent: sent.parent, name: sent.name, ..t })?;
                        }
                    }
                    Some(_) => {
                        if let (Some(d), Status::Merged | Status::ConflictWon) = (data, res.status) {
                            r.fixes.push(Fix::DropFile {
                                path: seen.path.clone(),
                                stat: seen.stat.clone(),
                                content: d.content_hash,
                                twin: res.entry_id.clone(),
                            });
                        }
                    }
                }
            }
            Op::Modify { data, .. } => {
                if let (Some(b), Some(seen)) = (st.base(&id)?, diff.seen.get(op.entry_id())) {
                    st.put_base(Base { content: Some(data.content_hash), stat: seen.stat.clone(), ..b })?;
                }
            }
            Op::Move { parent_id, name, .. } => {
                let merged_away = res.status == Status::Superseded && alias.values().any(|v| *v == id);
                if let (Some(b), false) = (st.base(&id)?, merged_away) {
                    let parent = parent_id.as_deref().map(al);
                    st.put_base(Base { parent, name: name.clone(), ..b })?;
                }
            }
            // What went is back under this entry, when a new item was merged into it.
            Op::Delete { .. } if alias.values().any(|v| *v == id) => {}
            Op::Delete { .. } => st.del_base(&id)?,
        }
        r.touched.push(id);
    }
    Ok(r)
}

fn inside<S: State>(st: &S, dir: Option<&str>, id: &str) -> Result<bool> {
    let mut next = dir.map(String::from);
    for _ in 0..name::MAX_DEPTH * 4 {
        match next {
            None => return Ok(false),
            Some(d) if d == id => return Ok(true),
            Some(d) => next = st.base(&d)?.and_then(|b| b.parent),
        }
    }
    Ok(true)
}

/// Carries out fixes. A fix that fails is found again by the next scan. `keep` takes a file's content
/// before the file goes, when nobody else has it. Returns entries that `base` has to forget, because their
/// file is not where it says.
pub fn fix<F: Fs, S: State>(
    fs: &F,
    st: &S,
    diff: &Diff,
    fixes: Vec<Fix>,
    mut keep: impl FnMut(&str, &Hash) -> Result<()>,
) -> Result<Vec<EntryId>> {
    let mut forget = Vec::new();
    let mut dirs = Vec::new();
    for f in fixes {
        match f {
            Fix::DropFile { path, stat, content, twin } => {
                let there = match (st.base_path(Some(&twin))?, st.base(&twin)?) {
                    (Some(p), Some(b)) if p != path => {
                        matches!(fs.stat(&p), Ok(Some(m)) if m.stat.unchanged(&b.stat))
                    }
                    _ => false,
                };
                if !there {
                    // This may be the only copy there is. The next scan binds it to the entry.
                    forget.push(twin);
                } else if matches!(fs.stat(&path), Ok(Some(m)) if m.stat.same_times(&stat)) {
                    let _ = keep(&path, &content);
                }
            }
            Fix::MergeDir { path, into, was } => dirs.push((path, into, was)),
        }
    }
    // Inner directories first, so that the paths of outer ones stay right.
    dirs.sort_by_key(|(p, ..)| std::cmp::Reverse(p.matches('/').count()));
    for (from, into, was) in dirs {
        let to = match diff.seen.get(&into) {
            Some(s) => s.path.clone(),
            // `base` already names the new place, so look the old one up by identity.
            None => match find_dir(fs, st, &into)?.or(was) {
                Some(p) => p,
                None => continue,
            },
        };
        let _ = merge_dir(fs, &from, &to);
    }
    Ok(forget)
}

fn find_dir<F: Fs, S: State>(fs: &F, st: &S, id: &str) -> Result<Option<String>> {
    let Some(want) = st.base(id)?.filter(|b| b.stat.has_identity()) else { return Ok(None) };
    let mut todo = vec![String::new()];
    while let Some(d) = todo.pop() {
        for l in fs.list(&d).unwrap_or_default() {
            if let (Ok(n), Ok(m)) = (l.name, l.meta)
                && m.kind == crate::fs::FileKind::Dir
                && !name::ignored(&n)
            {
                if m.stat.file_id == want.stat.file_id {
                    return Ok(Some(join(&d, &n)));
                }
                todo.push(join(&d, &n));
            }
        }
    }
    Ok(None)
}

/// Moves what is in `from` into `to`, then `to` into the place of `from`.
fn merge_dir<F: Fs>(fs: &F, from: &str, to: &str) -> io::Result<()> {
    if from == to {
        return Ok(());
    }
    if from.starts_with(&format!("{to}/")) {
        empty_into(fs, from, to)?;
        return fs.rmdir(from);
    }
    // `to` may be inside `from`, so it steps aside first.
    fs.list(from)?;
    let temp = format!("{STAGING}/merge-{}", split(to).1);
    fs.rename(to, &temp)?;
    let done =
        empty_into(fs, from, &temp).and_then(|()| fs.rmdir(from)).and_then(|()| fs.rename(&temp, from));
    if done.is_err() {
        crate::apply::put_back(fs, &temp, to);
    }
    done
}

fn empty_into<F: Fs>(fs: &F, from: &str, to: &str) -> io::Result<()> {
    let mut taken: HashSet<String> = fs.names(to)?.iter().map(|n| name::key(n)).collect();
    for l in fs.list(from)? {
        let Ok(n) = l.name else { continue };
        if name::ignored(&n) {
            fs.remove(&join(from, &n))?;
            continue;
        }
        let is_dir = l.meta.is_ok_and(|m| m.kind == crate::fs::FileKind::Dir);
        let free = if taken.contains(&name::key(&n)) {
            name::free_conflict(&n, is_dir, |c| Ok::<_, io::Error>(taken.contains(&name::key(c))))?
        } else {
            n.clone()
        };
        fs.rename(&join(from, &n), &join(to, &free))?;
        taken.insert(name::key(&free));
    }
    Ok(())
}
