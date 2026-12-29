//! The engine's state for the server's own disk: `base` is the `library` table and `remote` is the index.

use crate::index::{self, hash_col};
use rusqlite::{Connection, OptionalExtension, Row, params};
use trove_core::{name, proto::Kind};
use trove_engine::{
    Result,
    fs::Stat,
    state::{Base, Remote, State},
};

pub struct LibState<'a> {
    pub c: &'a Connection,
    pub folder: &'a str,
}

const COLS: &str = "entry_id, parent_id, name, type, content_hash, size, mtime_ns, change_ns, file_id";

fn row(r: &Row) -> rusqlite::Result<Base> {
    Ok(Base {
        id: r.get(0)?,
        parent: r.get(1)?,
        name: r.get(2)?,
        kind: if r.get_ref(3)?.as_str()? == "dir" { Kind::Dir } else { Kind::File },
        content: hash_col(r, 4)?,
        stat: Stat {
            size: r.get::<_, i64>(5)? as u64,
            mtime_ns: r.get(6)?,
            change_ns: r.get(7)?,
            file_id: r.get(8)?,
        },
    })
}

impl State for LibState<'_> {
    fn base(&self, id: &str) -> Result<Option<Base>> {
        let mut q = self.c.prepare_cached(&format!("SELECT {COLS} FROM library WHERE entry_id=?1"))?;
        Ok(q.query_row([id], row).optional()?)
    }
    fn base_children(&self, parent: Option<&str>) -> Result<Vec<Base>> {
        let mut q = self.c.prepare_cached(&format!(
            "SELECT {COLS} FROM library WHERE folder_id=?1 AND ifnull(parent_id,'')=?2"
        ))?;
        Ok(q.query_map(params![self.folder, parent.unwrap_or("")], row)?.collect::<rusqlite::Result<_>>()?)
    }
    fn base_child(&self, parent: Option<&str>, key: &str) -> Result<Option<Base>> {
        let mut q = self.c.prepare_cached(&format!(
            "SELECT {COLS} FROM library WHERE folder_id=?1 AND ifnull(parent_id,'')=?2 AND name_key=?3 LIMIT 1"
        ))?;
        Ok(q.query_row(params![self.folder, parent.unwrap_or(""), key], row).optional()?)
    }
    fn base_child_count(&self, parent: Option<&str>) -> Result<usize> {
        let mut q = self
            .c
            .prepare_cached("SELECT count(*) FROM library WHERE folder_id=?1 AND ifnull(parent_id,'')=?2")?;
        Ok(q.query_row(params![self.folder, parent.unwrap_or("")], |r| r.get::<_, i64>(0))? as usize)
    }
    fn base_by_file_id(&self, file_id: &[u8]) -> Result<Vec<Base>> {
        let mut q = self.c.prepare_cached(&format!(
            "SELECT {COLS} FROM library WHERE file_id=?1 AND folder_id=?2 ORDER BY entry_id"
        ))?;
        Ok(q.query_map(params![file_id, self.folder], row)?.collect::<rusqlite::Result<_>>()?)
    }
    fn remote(&self, id: &str) -> Result<Option<Remote>> {
        Ok(index::entry(self.c, id)?.map(|e| Remote {
            id: e.id,
            parent: e.parent,
            name: e.name,
            kind: e.kind,
            content: e.content,
            mtime: e.mtime,
            deleted: e.deleted_at.is_some(),
        }))
    }
    fn put_base(&mut self, b: Base) -> Result<()> {
        // A changed file starts afresh: verified when written, and not damaged.
        self.c
            .prepare_cached(
                "INSERT INTO library (entry_id, folder_id, parent_id, name, name_key, type, content_hash, size, mtime_ns,
                 change_ns, file_id, verified_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
                 ON CONFLICT (entry_id) DO UPDATE SET parent_id=?3, name=?4, name_key=?5,
                 damaged=CASE WHEN content_hash IS ?7 AND change_ns=?10 THEN damaged ELSE 0 END,
                 verified_at=CASE WHEN content_hash IS ?7 AND change_ns=?10 THEN verified_at ELSE ?12 END,
                 content_hash=?7, size=?8, mtime_ns=?9, change_ns=?10, file_id=?11",
            )?
            .execute(params![
                b.id,
                self.folder,
                b.parent,
                b.name,
                name::key(&b.name),
                b.kind.as_str(),
                b.content.as_ref().map(|h| &h.0[..]),
                b.stat.size as i64,
                b.stat.mtime_ns,
                b.stat.change_ns,
                b.stat.file_id,
                trove_core::time::now_ms(),
            ])?;
        Ok(())
    }
    fn del_base(&mut self, id: &str) -> Result<()> {
        self.c.prepare_cached("DELETE FROM library WHERE entry_id=?1")?.execute([id])?;
        Ok(())
    }
}
