//! Wire types of the sync protocol (docs/protocol.md §4 to §6).

use crate::hash::{Content, Hash, block_count};
use crate::id::EntryId;
use serde::{Deserialize, Serialize};

/// What a server says at an address that it does not have. An app that is newer than its server recognises
/// this by the words, because 0.3.0 gives no other sign. So they must stay as they are.
pub const NO_SUCH_ADDRESS: &str = "There is nothing at this address.";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    File,
    Dir,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        if self == Kind::Dir { "dir" } else { "file" }
    }
    pub fn is_dir(self) -> bool {
        self == Kind::Dir
    }
}

/// The new bytes of a file, as sent in an operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Data {
    pub size: u64,
    #[serde(with = "crate::time::text")]
    pub mtime: i64,
    pub content_hash: Hash,
    pub blocks: Vec<Hash>,
}

impl Data {
    pub fn new(c: &Content, mtime: i64) -> Data {
        Data { size: c.size, mtime, content_hash: c.hash, blocks: c.blocks.clone() }
    }
    /// Whether hash, size and blocks agree.
    pub fn consistent(&self) -> bool {
        self.blocks.len() as u64 == block_count(self.size)
            && crate::hash::content_hash(self.size, &self.blocks) == self.content_hash
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    Create {
        entry_id: EntryId,
        #[serde(rename = "type")]
        kind: Kind,
        parent_id: Option<EntryId>,
        name: String,
        #[serde(flatten, skip_serializing_if = "Option::is_none")]
        data: Option<Data>,
    },
    Modify {
        entry_id: EntryId,
        base_content: Hash,
        #[serde(flatten)]
        data: Data,
    },
    Move {
        entry_id: EntryId,
        parent_id: Option<EntryId>,
        name: String,
    },
    Delete {
        entry_id: EntryId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_content: Option<Hash>,
    },
}

impl Op {
    pub fn entry_id(&self) -> &EntryId {
        match self {
            Op::Create { entry_id, .. }
            | Op::Modify { entry_id, .. }
            | Op::Move { entry_id, .. }
            | Op::Delete { entry_id, .. } => entry_id,
        }
    }
    pub fn data(&self) -> Option<&Data> {
        match self {
            Op::Create { data, .. } => data.as_ref(),
            Op::Modify { data, .. } => Some(data),
            _ => None,
        }
    }
    /// Replaces references to IDs that an earlier batch merged into others.
    pub fn rewrite(&mut self, alias: impl Fn(&str) -> Option<EntryId>) {
        let fix = |id: &mut EntryId| {
            if let Some(a) = alias(id) {
                *id = a;
            }
        };
        match self {
            Op::Create { parent_id, .. } => parent_id.iter_mut().for_each(fix),
            Op::Move { entry_id, parent_id, .. } => {
                fix(entry_id);
                parent_id.iter_mut().for_each(fix);
            }
            Op::Modify { entry_id, .. } | Op::Delete { entry_id, .. } => fix(entry_id),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Batch {
    pub batch: u64,
    pub ops: Vec<Op>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Applied,
    Merged,
    ConflictWon,
    ConflictLost,
    Superseded,
    Rejected,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpResult {
    pub status: Status,
    pub entry_id: EntryId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy_id: Option<EntryId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchResponse {
    pub batch: u64,
    pub cursor: String,
    pub results: Vec<OpResult>,
}

/// The current state of one entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub entry_id: EntryId,
    pub rev: i64,
    #[serde(rename = "type")]
    pub kind: Kind,
    pub parent_id: Option<EntryId>,
    pub name: String,
    pub deleted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none", with = "crate::time::opt_text")]
    pub mtime: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<Hash>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocks: Option<Vec<Hash>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lost_at: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChangePage {
    pub changes: Vec<Change>,
    pub cursor: String,
    pub has_more: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UploadRequest {
    pub contents: Vec<UploadContent>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UploadContent {
    pub content_hash: Hash,
    pub size: u64,
    pub blocks: Vec<Hash>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadNeed {
    pub content_hash: Hash,
    /// Inclusive ranges of block positions.
    pub needed: Vec<(u32, u32)>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UploadResponse {
    pub uploads: Vec<UploadNeed>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_form() {
        let c = Content::of(b"hello\n");
        let op = Op::Create {
            entry_id: "ent_1".into(),
            kind: Kind::File,
            parent_id: None,
            name: "a".into(),
            data: Some(Data::new(&c, 0)),
        };
        let v = serde_json::to_value(&op).unwrap();
        assert_eq!(v["op"], "create");
        assert_eq!(v["type"], "file");
        assert_eq!(v["mtime"], "1970-01-01T00:00:00.000Z");
        assert_eq!(serde_json::from_value::<Op>(v).unwrap(), op);
        let dir =
            r#"{"op":"create","entry_id":"e","type":"dir","parent_id":null,"name":"Taxes","new_field":1}"#;
        let Op::Create { data: None, kind: Kind::Dir, .. } = serde_json::from_str(dir).unwrap() else {
            panic!()
        };
    }
}
