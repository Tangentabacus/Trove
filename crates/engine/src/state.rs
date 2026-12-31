//! What the engine remembers: `base`, the state last agreed with the server, and `remote`, the
//! server's latest (docs/protocol.md §7.1).

use crate::{Result, fs::Stat};
use std::collections::{BTreeMap, HashMap, HashSet};
use trove_core::{
    hash::{Content, Hash},
    id::EntryId,
    name,
    proto::Kind,
};

pub type Parent = Option<EntryId>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Base {
    pub id: EntryId,
    pub parent: Parent,
    pub name: String,
    pub kind: Kind,
    pub content: Option<Hash>,
    pub stat: Stat,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Remote {
    pub id: EntryId,
    pub parent: Parent,
    pub name: String,
    pub kind: Kind,
    pub content: Option<Hash>,
    pub mtime: i64,
    pub deleted: bool,
}

impl Remote {
    pub fn matches(&self, b: &Base) -> bool {
        !self.deleted && self.parent == b.parent && self.name == b.name && self.content == b.content
    }
}

/// Stands for everything in the server's folder that is not in [`State::top`].
pub const OUTSIDE: &str = "-";

/// Where the server's parent of an entry is for a device that has only the directory `top`.
pub fn seen_from(top: Option<&str>, parent: Parent) -> Parent {
    match (top, parent) {
        (None, p) => p,
        (Some(t), Some(p)) if p == t => None,
        (Some(_), None) => Some(OUTSIDE.into()),
        (_, p) => p,
    }
}

pub trait State {
    fn base(&self, id: &str) -> Result<Option<Base>>;
    fn base_children(&self, parent: Option<&str>) -> Result<Vec<Base>>;
    fn base_child(&self, parent: Option<&str>, name_key: &str) -> Result<Option<Base>>;
    fn base_child_count(&self, parent: Option<&str>) -> Result<usize>;
    fn base_by_file_id(&self, file_id: &[u8]) -> Result<Vec<Base>>;
    fn remote(&self, id: &str) -> Result<Option<Remote>>;
    /// The blocks of a content that the server has.
    fn content(&self, _hash: &Hash) -> Result<Option<Content>> {
        Ok(None)
    }
    fn put_base(&mut self, b: Base) -> Result<()>;
    fn del_base(&mut self, id: &str) -> Result<()>;

    /// The directory of the server's folder that is the top level here, if not all of the folder is
    /// (docs/protocol.md §7.7). `remote` gives parents as [`seen_from`] it.
    fn top(&self) -> Option<&str> {
        None
    }
    /// Directories that this device leaves out, with all that is in them (docs/protocol.md §7.6).
    fn skipped(&self) -> Option<&HashSet<EntryId>> {
        None
    }
    /// What the server has in a directory. Only needed where directories can be left out.
    fn remote_children(&self, _id: &str) -> Result<Vec<EntryId>> {
        Ok(Vec::new())
    }

    /// Whether an entry is in a directory that this device leaves out, or is one.
    fn hidden(&self, id: &str) -> Result<bool> {
        let Some(skipped) = self.skipped().filter(|s| !s.is_empty()) else { return Ok(false) };
        let mut next = Some(id.to_string());
        for _ in 0..name::MAX_DEPTH * 4 {
            let Some(id) = next else { break };
            if skipped.contains(&id) {
                return Ok(true);
            }
            next = match self.remote(&id)? {
                Some(r) => r.parent,
                None => self.base(&id)?.and_then(|b| b.parent),
            };
        }
        Ok(false)
    }

    /// Whether a name belongs to a directory of the server that is left out here and not on this disk. A new
    /// directory of that name must not be sent, because it would become one with the other.
    fn name_is_hidden(&self, parent: Option<&str>, name_key: &str) -> Result<bool> {
        let Some(skipped) = self.skipped().filter(|s| !s.is_empty()) else { return Ok(false) };
        let some = match parent {
            Some(p) if self.hidden(p)? => self.remote_children(p)?,
            _ => skipped.iter().cloned().collect(),
        };
        for id in some {
            if let Some(r) = self.remote(&id)?
                && !r.deleted
                && r.kind.is_dir()
                && r.parent.as_deref() == parent
                && name::key(&r.name) == name_key
                && self.base(&id)?.is_none()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Where an entry is on disk according to `base`. `None` if it, or a directory above it, is unknown.
    fn base_path(&self, id: Option<&str>) -> Result<Option<String>> {
        let Some(id) = id else { return Ok(Some(String::new())) };
        let mut names = Vec::new();
        let mut next = Some(id.to_string());
        while let Some(id) = next {
            let Some(b) = self.base(&id)? else { return Ok(None) };
            if names.len() > name::MAX_DEPTH * 2 {
                return Ok(None);
            }
            names.push(b.name);
            next = b.parent;
        }
        names.reverse();
        Ok(Some(names.join("/")))
    }
}

/// State held in memory, for tests and small folders.
#[derive(Clone, Default)]
pub struct MemState {
    base: HashMap<EntryId, Base>,
    children: HashMap<Parent, BTreeMap<EntryId, ()>>,
    names: HashMap<(Parent, String), HashSet<EntryId>>,
    /// As the server has them, whatever `top` is.
    pub remote: HashMap<EntryId, Remote>,
    pub top: Option<EntryId>,
    pub skipped: HashSet<EntryId>,
}

impl MemState {
    pub fn ids(&self) -> impl Iterator<Item = &EntryId> {
        self.base.keys()
    }
}

impl State for MemState {
    fn base(&self, id: &str) -> Result<Option<Base>> {
        Ok(self.base.get(id).cloned())
    }
    fn base_children(&self, parent: Option<&str>) -> Result<Vec<Base>> {
        let kids = self.children.get(&parent.map(String::from));
        Ok(kids.into_iter().flat_map(|k| k.keys()).map(|id| self.base[id].clone()).collect())
    }
    fn base_child(&self, parent: Option<&str>, key: &str) -> Result<Option<Base>> {
        let ids = self.names.get(&(parent.map(String::from), key.into()));
        Ok(ids.and_then(|s| s.iter().min()).map(|id| self.base[id].clone()))
    }
    fn base_child_count(&self, parent: Option<&str>) -> Result<usize> {
        Ok(self.children.get(&parent.map(String::from)).map_or(0, |k| k.len()))
    }
    fn base_by_file_id(&self, file_id: &[u8]) -> Result<Vec<Base>> {
        let mut v: Vec<_> = self.base.values().filter(|b| b.stat.file_id == file_id).cloned().collect();
        v.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(v)
    }
    fn remote(&self, id: &str) -> Result<Option<Remote>> {
        Ok(self.remote.get(id).cloned().map(|r| Remote { parent: seen_from(self.top(), r.parent), ..r }))
    }
    fn top(&self) -> Option<&str> {
        self.top.as_deref()
    }
    fn skipped(&self) -> Option<&HashSet<EntryId>> {
        Some(&self.skipped)
    }
    fn remote_children(&self, id: &str) -> Result<Vec<EntryId>> {
        Ok(self.remote.values().filter(|r| r.parent.as_deref() == Some(id)).map(|r| r.id.clone()).collect())
    }
    fn put_base(&mut self, b: Base) -> Result<()> {
        self.del_base(&b.id)?;
        self.children.entry(b.parent.clone()).or_default().insert(b.id.clone(), ());
        self.names.entry((b.parent.clone(), name::key(&b.name))).or_default().insert(b.id.clone());
        self.base.insert(b.id.clone(), b);
        Ok(())
    }
    fn del_base(&mut self, id: &str) -> Result<()> {
        if let Some(b) = self.base.remove(id) {
            self.children.get_mut(&b.parent).expect("indexed").remove(id);
            self.names.get_mut(&(b.parent, name::key(&b.name))).expect("indexed").remove(id);
        }
        Ok(())
    }
}
