//! Turns differences into operations that are valid when replayed in order (docs/protocol.md §7.3).

use crate::{
    Result,
    scan::Diff,
    state::{Parent, State},
};
use std::collections::{HashMap, HashSet, VecDeque};
use trove_core::{
    id::EntryId,
    name::{self, TEMP_PREFIX},
    proto::{Kind, Op},
};

/// `base` as it will be after the operations planned so far.
struct Sim<'a, S: State> {
    st: &'a S,
    /// Entries that differ from `base`; `None` when deleted.
    changed: HashMap<EntryId, Option<(Parent, String)>>,
    names: HashMap<(Parent, String), Vec<EntryId>>,
    counts: HashMap<Parent, i64>,
}

impl<S: State> Sim<'_, S> {
    fn get(&self, id: &str) -> Result<Option<(Parent, String)>> {
        match self.changed.get(id) {
            Some(v) => Ok(v.clone()),
            None => Ok(self.st.base(id)?.map(|b| (b.parent, b.name))),
        }
    }
    fn count(&mut self, dir: &Parent) -> Result<i64> {
        if let Some(n) = self.counts.get(dir) {
            return Ok(*n);
        }
        let n = self.st.base_child_count(dir.as_deref())? as i64;
        self.counts.insert(dir.clone(), n);
        Ok(n)
    }
    fn at(&self, dir: &Parent, key: &str, except: &str) -> Result<Option<EntryId>> {
        if let Some(v) = self.names.get(&(dir.clone(), key.into()))
            && let Some(id) = v.iter().find(|i| *i != except)
        {
            return Ok(Some(id.clone()));
        }
        let b = self.st.base_child(dir.as_deref(), key)?;
        Ok(b.map(|b| b.id).filter(|id| id != except && !self.changed.contains_key(id)))
    }
    fn set(&mut self, id: &EntryId, to: Option<(Parent, String)>) -> Result<()> {
        if let Some((p, n)) = self.get(id)? {
            self.count(&p)?;
            *self.counts.get_mut(&p).expect("just counted") -= 1;
            if let Some(v) = self.names.get_mut(&(p, name::key(&n))) {
                v.retain(|i| i != id);
            }
        }
        if let Some((p, n)) = &to {
            self.count(p)?;
            *self.counts.get_mut(p).expect("just counted") += 1;
            self.names.entry((p.clone(), name::key(n))).or_default().push(id.clone());
        }
        self.changed.insert(id.clone(), to);
        Ok(())
    }
    /// The entries on the way from `dir` to the top, if `id` is among them.
    fn loop_through(&self, id: &str, dir: &Parent) -> Result<Option<Vec<EntryId>>> {
        let (mut path, mut next) = (Vec::new(), dir.clone());
        while let Some(d) = next {
            if d == id {
                return Ok(Some(path));
            }
            if path.len() > name::MAX_DEPTH * 4 {
                break;
            }
            next = self.get(&d)?.and_then(|(p, _)| p);
            path.push(d);
        }
        Ok(None)
    }
    /// What has to happen before this operation can go. Empty when nothing does.
    fn blockers(&mut self, op: &Op) -> Result<Vec<Wait>> {
        let (id, parent, n) = match op {
            Op::Modify { .. } => return Ok(vec![]),
            Op::Delete { entry_id, .. } => {
                let dir = Some(entry_id.clone());
                return Ok(if self.count(&dir)? > 0 { vec![Wait::Empty(entry_id.clone())] } else { vec![] });
            }
            Op::Create { entry_id, parent_id, name, .. } | Op::Move { entry_id, parent_id, name } => {
                (entry_id, parent_id, name)
            }
        };
        if let Some(p) = parent
            && p != id
            && self.get(p)?.is_none()
        {
            return Ok(vec![Wait::On(p.clone())]);
        }
        if let Some(path) = self.loop_through(id, parent)? {
            return Ok(path.into_iter().map(Wait::On).collect());
        }
        Ok(self.at(parent, &name::key(n), id)?.map(Wait::On).into_iter().collect())
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Wait {
    /// This entry has to exist, move or go.
    On(EntryId),
    /// This directory has to become empty.
    Empty(EntryId),
}

fn target(op: &Op) -> Option<(&Parent, &String)> {
    match op {
        Op::Create { parent_id, name, .. } | Op::Move { parent_id, name, .. } => Some((parent_id, name)),
        _ => None,
    }
}

/// Lists every difference, in no particular order.
fn differences<S: State>(st: &S, d: &Diff) -> Result<Vec<Op>> {
    let mut ops = Vec::new();
    for n in &d.new {
        ops.push(Op::Create {
            entry_id: n.id.clone(),
            kind: n.kind,
            parent_id: n.parent.clone(),
            name: n.name.clone(),
            data: n.data.clone(),
        });
    }
    for m in &d.moved {
        ops.push(Op::Move { entry_id: m.id.clone(), parent_id: m.parent.clone(), name: m.name.clone() });
    }
    for m in &d.modified {
        ops.push(Op::Modify { entry_id: m.id.clone(), base_content: m.base, data: m.data.clone() });
    }
    for id in &d.gone {
        if let Some(b) = st.base(id)? {
            ops.push(Op::Delete { entry_id: id.clone(), base_content: b.content });
        }
    }
    Ok(ops)
}

/// `hold` says which operations must wait, because their content is not uploaded or they failed before.
pub fn plan<S: State>(st: &S, diff: &Diff, mut hold: impl FnMut(&Op) -> bool) -> Result<Vec<Op>> {
    let mut sim = Sim { st, changed: HashMap::new(), names: HashMap::new(), counts: HashMap::new() };
    let mut pending: Vec<Option<Op>> =
        differences(st, diff)?.into_iter().filter(|o| !hold(o)).map(Some).collect();
    let mut left = pending.iter().flatten().count();
    let mut ready: VecDeque<usize> = (0..pending.len()).collect();
    let mut waiting: HashMap<Wait, Vec<usize>> = HashMap::new();
    let mut out = Vec::with_capacity(left);
    loop {
        while let Some(i) = ready.pop_front() {
            let Some(op) = &pending[i] else { continue };
            let blockers = sim.blockers(op)?;
            if !blockers.is_empty() {
                for b in blockers {
                    waiting.entry(b).or_default().push(i);
                }
                continue;
            }
            let op = pending[i].take().expect("checked above");
            left -= 1;
            emit(&mut sim, op, &mut out, &mut waiting, &mut ready)?;
        }
        if left == 0 {
            return Ok(out);
        }
        // Nothing can go next.
        let Some(op) = unblock(&mut sim, &mut pending, &mut left)? else { return Ok(out) };
        emit(&mut sim, op, &mut out, &mut waiting, &mut ready)?;
    }
}

fn emit<S: State>(
    sim: &mut Sim<'_, S>,
    op: Op,
    out: &mut Vec<Op>,
    waiting: &mut HashMap<Wait, Vec<usize>>,
    ready: &mut VecDeque<usize>,
) -> Result<()> {
    let id = op.entry_id().clone();
    let old_parent = sim.get(&id)?.and_then(|(p, _)| p);
    match &op {
        Op::Modify { .. } => {}
        Op::Delete { .. } => sim.set(&id, None)?,
        _ => {
            let (p, n) = target(&op).expect("creates and moves have one");
            let to = (p.clone(), n.clone());
            sim.set(&id, Some(to))?;
        }
    }
    out.push(op);
    ready.extend(waiting.remove(&Wait::On(id)).into_iter().flatten());
    if let Some(p) = old_parent
        && sim.count(&Some(p.clone()))? == 0
    {
        ready.extend(waiting.remove(&Wait::Empty(p)).into_iter().flatten());
    }
    Ok(())
}

/// Breaks a loop of moves, or lends a stuck new item another name. `None` when all that remains must wait.
fn unblock<S: State>(
    sim: &mut Sim<'_, S>,
    pending: &mut [Option<Op>],
    left: &mut usize,
) -> Result<Option<Op>> {
    // Drop, in turn, whatever waits on something that is not itself waiting to change.
    let mut live = Vec::new();
    for (i, op) in pending.iter().enumerate() {
        if let Some(op) = op {
            live.push((i, op.entry_id().clone(), sim.blockers(op)?));
        }
    }
    loop {
        let ids: HashSet<EntryId> = live.iter().map(|(_, id, _)| id.clone()).collect();
        // How many entries can leave each directory. One that has to stay keeps the directory, so nothing may
        // step aside for it to go: it would be left with its temporary name.
        let mut leaving: HashMap<EntryId, i64> = HashMap::new();
        for (i, id, _) in &live {
            let away = match pending[*i].as_ref().expect("still pending") {
                Op::Move { parent_id, .. } => Some(parent_id.as_ref()),
                Op::Delete { .. } => Some(None),
                Op::Create { .. } | Op::Modify { .. } => None,
            };
            if let (Some(to), Some((Some(p), _))) = (away, sim.get(id)?)
                && to != Some(&p)
            {
                *leaving.entry(p).or_default() += 1;
            }
        }
        let mut keep = Vec::new();
        for l in &live {
            let op = pending[l.0].as_ref().expect("still pending");
            let mut ok = false;
            for w in &l.2 {
                ok |= match w {
                    Wait::On(b) => ids.contains(b),
                    Wait::Empty(d) => leaving.get(d) == Some(&sim.count(&Some(d.clone()))?),
                };
            }
            if let Some((Some(p), _)) = target(op) {
                ok &= ids.contains(p) || sim.get(p)?.is_some();
            }
            if ok {
                keep.push(l.clone());
            }
        }
        let same = keep.len() == live.len();
        live = keep;
        if same {
            break;
        }
    }
    for (i, id, _) in &live {
        if matches!(pending[*i], Some(Op::Move { .. }))
            && let Some((_, n)) = sim.get(id)?
            && !n.starts_with(TEMP_PREFIX)
        {
            return Ok(Some(Op::Move {
                entry_id: id.clone(),
                parent_id: None,
                name: format!("{TEMP_PREFIX}{id}"),
            }));
        }
    }
    for slot in pending.iter_mut() {
        let Some(Op::Create { entry_id, parent_id, name, kind, .. }) = slot else { continue };
        let there = match parent_id {
            None => true,
            Some(p) => sim.get(p)?.is_some(),
        };
        if !there {
            continue;
        }
        let free = name::free_conflict(name, *kind == Kind::Dir, |c| {
            sim.at(parent_id, &name::key(c), entry_id).map(|o| o.is_some())
        })?;
        *name = free;
        *left -= 1;
        return Ok(slot.take());
    }
    Ok(None)
}
