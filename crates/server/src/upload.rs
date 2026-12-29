//! Receiving contents (docs/protocol.md §4, docs/storage.md §3).

use crate::error::Result;
use rusqlite::{Connection, params};
use trove_core::hash::Hash;

/// Remembers where a folder has each block, so that it need not be sent again.
pub fn index_blocks(c: &Connection, folder: &str, content: &Hash, blocks: &[Hash]) -> Result<()> {
    // A file of one block is found by its content hash.
    if blocks.len() < 2 {
        return Ok(());
    }
    let mut q = c.prepare_cached(
        "INSERT INTO block (folder_id, hash, content_hash, position) VALUES (?1,?2,?3,?4)
         ON CONFLICT DO UPDATE SET content_hash=?3, position=?4",
    )?;
    for (i, b) in blocks.iter().enumerate() {
        q.execute(params![folder, b.as_bytes(), content.as_bytes(), i as i64])?;
    }
    Ok(())
}
