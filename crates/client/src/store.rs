//! What the engine remembers about one folder, in a database of its own (docs/protocol.md §7.1).

use crate::Result;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, params};
use std::{collections::HashSet, path::Path};
use trove_core::{
    hash::{Content, Hash},
    id::EntryId,
    name,
    proto::{Change, Kind},
};
use trove_engine::{
    client::{Outbox, Position, Store},
    fs::Stat,
    state::{Base, Remote, State, seen_from},
};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS base (
  entry_id TEXT PRIMARY KEY, parent TEXT NOT NULL, name TEXT NOT NULL, name_key TEXT NOT NULL, kind TEXT NOT NULL,
  content BLOB, size INTEGER NOT NULL, mtime_ns INTEGER NOT NULL, change_ns INTEGER NOT NULL, file_id BLOB NOT NULL,
  -- The server's rev that this was taken from. 0 if it came from this computer.
  rev INTEGER NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS base_place ON base (parent, name_key);
CREATE INDEX IF NOT EXISTS base_file ON base (file_id);
CREATE TABLE IF NOT EXISTS remote (
  entry_id TEXT PRIMARY KEY, parent TEXT, name TEXT NOT NULL, kind TEXT NOT NULL, content BLOB, mtime INTEGER NOT NULL,
  deleted INTEGER NOT NULL, rev INTEGER NOT NULL, lost_at INTEGER
) STRICT;
CREATE INDEX IF NOT EXISTS remote_content ON remote (content);
CREATE INDEX IF NOT EXISTS remote_parent ON remote (parent);
-- Directories that this computer leaves out, as far as `pending` knows about them.
CREATE TABLE IF NOT EXISTS skip (entry_id TEXT PRIMARY KEY) STRICT;
CREATE TABLE IF NOT EXISTS content (hash BLOB PRIMARY KEY, size INTEGER NOT NULL, blocks BLOB NOT NULL) STRICT;
CREATE TABLE IF NOT EXISTS pending (entry_id TEXT PRIMARY KEY) STRICT;
-- Large files that were read but are not on the server yet, so that a restart does not read them again.
CREATE TABLE IF NOT EXISTS hashed (path TEXT PRIMARY KEY, stat TEXT NOT NULL, size INTEGER NOT NULL, blocks BLOB NOT NULL) STRICT;
CREATE TABLE IF NOT EXISTS note (name TEXT PRIMARY KEY, value TEXT NOT NULL) STRICT;
";
/// Goes up only when an older Trove could not use the database any more.
const FORMAT: i64 = 1;

pub struct Sql {
    c: Connection,
    skipped: HashSet<EntryId>,
    top: Option<EntryId>,
}

/// A directory of the server, to choose from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Subfolder {
    pub id: EntryId,
    pub name: String,
    /// Whether there are directories in it.
    pub more: bool,
    pub files: u64,
    pub bytes: u64,
}

const BASE: &str = "entry_id, parent, name, kind, content, size, mtime_ns, change_ns, file_id";

fn hash(r: &Row, i: usize) -> rusqlite::Result<Option<Hash>> {
    Ok(r.get_ref(i)?.as_blob_or_null()?.and_then(Hash::from_slice))
}
fn kind(r: &Row, i: usize) -> rusqlite::Result<Kind> {
    Ok(if r.get_ref(i)?.as_str()? == "dir" { Kind::Dir } else { Kind::File })
}
fn base_row(r: &Row) -> rusqlite::Result<Base> {
    Ok(Base {
        id: r.get(0)?,
        parent: Some(r.get::<_, String>(1)?).filter(|p| !p.is_empty()),
        name: r.get(2)?,
        kind: kind(r, 3)?,
        content: hash(r, 4)?,
        stat: Stat {
            size: r.get::<_, i64>(5)? as u64,
            mtime_ns: r.get(6)?,
            change_ns: r.get(7)?,
            file_id: r.get(8)?,
        },
    })
}
fn pack(blocks: &[Hash]) -> Vec<u8> {
    blocks.iter().flat_map(|h| h.0).collect()
}
fn unpack(size: i64, blocks: &[u8]) -> Option<Content> {
    Content::new(size as u64, blocks.as_chunks::<32>().0.iter().map(|b| Hash(*b)).collect())
}

impl Sql {
    pub fn open(path: &Path) -> Result<Sql> {
        Sql::start(Connection::open(path)?)
    }
    pub fn in_memory() -> Result<Sql> {
        Sql::start(Connection::open_in_memory()?)
    }
    fn start(c: Connection) -> Result<Sql> {
        c.busy_timeout(std::time::Duration::from_secs(10))?;
        c.set_prepared_statement_cache_capacity(64);
        c.pragma_update(None, "journal_mode", "WAL")?;
        c.pragma_update(None, "synchronous", "FULL")?;
        let format: i64 = c.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if format > FORMAT {
            return Err("a newer Trove was used on this computer before. Update Trove".into());
        }
        c.execute_batch(SCHEMA)?;
        c.pragma_update(None, "user_version", FORMAT)?;
        Sql::with_skipped(c)
    }
    fn with_skipped(c: Connection) -> Result<Sql> {
        let skipped = c
            .prepare("SELECT entry_id FROM skip")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Sql { c, skipped, top: None })
    }
    /// Has the same directory at the top level from the first use on, or the whole folder.
    pub fn with_top(self, top: Option<EntryId>) -> Sql {
        Sql { top, ..self }
    }
    /// Where a directory is on the server, from the top of its folder. `None` if it is deleted or unknown.
    pub fn server_path(&self, id: &str) -> Result<Option<String>> {
        let mut q =
            self.c.prepare_cached("SELECT name, parent FROM remote WHERE entry_id=?1 AND NOT deleted")?;
        let (mut names, mut next) = (Vec::new(), Some(id.to_string()));
        while let Some(id) = next {
            let row = q.query_row([id], |r| Ok((r.get::<_, String>(0)?, r.get(1)?))).optional()?;
            let Some((name, parent)) = row.filter(|_| names.len() <= name::MAX_DEPTH * 2) else {
                return Ok(None);
            };
            names.push(name);
            next = parent;
        }
        names.reverse();
        Ok(Some(names.join("/")))
    }
    pub fn begin(&self) -> Result<()> {
        Ok(self.c.execute_batch("BEGIN IMMEDIATE")?)
    }
    pub fn commit(&self) -> Result<()> {
        Ok(self.c.execute_batch("COMMIT")?)
    }
    pub fn rollback(&self) {
        if !self.c.is_autocommit() {
            let _ = self.c.execute_batch("ROLLBACK");
        }
    }

    /// Starts over with what is on disk, for when the server does not know our position any more
    /// (docs/protocol.md §8). Everything here is then offered again, and nothing is deleted.
    pub fn reset(&mut self) -> Result<()> {
        let batch = self.position()?.batch;
        for t in ["base", "remote", "content", "pending"] {
            self.c.execute(&format!("DELETE FROM {t}"), [])?;
        }
        self.set_outbox(None)?;
        self.set_position(&Position { batch, ..Position::default() })
    }

    /// Only for looking things up, beside the connection that writes.
    pub fn open_to_read(path: &Path) -> Result<Sql> {
        let c = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        c.busy_timeout(std::time::Duration::from_secs(10))?;
        Sql::with_skipped(c)
    }

    /// What the folder remembers about its check-ups.
    pub fn checkup(&self) -> Result<Option<String>> {
        let q = "SELECT value FROM note WHERE name='checkup'";
        Ok(self.c.query_row(q, [], |r| r.get(0)).optional()?)
    }
    pub fn set_checkup(&self, text: &str) -> Result<()> {
        self.c.execute("INSERT OR REPLACE INTO note VALUES ('checkup', ?1)", [text])?;
        Ok(())
    }
    /// The files here whose ID comes after another one.
    pub fn files_after(&self, id: &str, most: usize) -> Result<Vec<Base>> {
        let mut q = self.c.prepare_cached(&format!(
            "SELECT {BASE} FROM base WHERE entry_id>?1 AND kind='file' ORDER BY entry_id LIMIT ?2"
        ))?;
        Ok(q.query_map(params![id, most as i64], base_row)?.collect::<rusqlite::Result<_>>()?)
    }
    /// The same for everything that the server has or had.
    pub fn remote_after(&self, id: &str, most: usize) -> Result<Vec<EntryId>> {
        let mut q = self
            .c
            .prepare_cached("SELECT entry_id FROM remote WHERE entry_id>?1 ORDER BY entry_id LIMIT ?2")?;
        Ok(q.query_map(params![id, most as i64], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    }
    /// Whether this computer remembers an entry just as the server tells it, or a later state of it.
    pub fn knows(&self, c: &Change) -> Result<bool> {
        let mut q = self.c.prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM remote WHERE entry_id=?1 AND (rev>?2 OR (rev=?2 AND parent IS ?3 AND name=?4
             AND kind=?5 AND content IS ?6 AND deleted=?7)))",
        )?;
        let content = c.content_hash.as_ref().map(|h| &h.0[..]);
        let row = params![c.entry_id, c.rev, c.parent_id, c.name, c.kind.as_str(), content, c.deleted];
        Ok(q.query_row(row, |r| r.get(0))?)
    }
    /// The server's rev of an entry, as far as this computer has heard.
    pub fn rev(&self, id: &str) -> Result<Option<i64>> {
        let mut q = self.c.prepare_cached("SELECT rev FROM remote WHERE entry_id=?1")?;
        Ok(q.query_row([id], |r| r.get(0)).optional()?)
    }
    /// Whether the server has the file at a path as this computer has it, so that it can do without its copy.
    pub fn is_safe(&self, path: &str) -> Result<bool> {
        let (dir, file) = trove_engine::fs::split(path);
        let (parent, whole) = trove_engine::touched::nearest(self, dir)?;
        let b = self.base_child(parent.as_deref(), &name::key(file))?.filter(|b| whole && b.name == file);
        let Some(b) = b else { return Ok(false) };
        let same = self.remote(&b.id)?.is_some_and(|r| !r.deleted && r.content == b.content);
        Ok(same && !self.precious(&b.id)?)
    }
    pub fn is_pending(&self, id: &str) -> Result<bool> {
        let mut q = self.c.prepare_cached("SELECT EXISTS (SELECT 1 FROM pending WHERE entry_id=?1)")?;
        Ok(q.query_row([id], |r| r.get(0))?)
    }

    /// Whether the folder was an on-demand folder the last time.
    pub fn was_on_demand(&self) -> Result<bool> {
        Ok(self.c.query_row("SELECT EXISTS (SELECT 1 FROM note WHERE name='on_demand')", [], |r| r.get(0))?)
    }
    pub fn set_on_demand(&self, on: bool) -> Result<()> {
        let q = if on {
            "INSERT OR REPLACE INTO note VALUES ('on_demand', '1')"
        } else {
            "DELETE FROM note WHERE name='on_demand'"
        };
        Ok(self.c.execute_batch(q)?)
    }

    /// How many files there are here, and their size.
    pub fn count(&self) -> Result<(u64, u64)> {
        Ok(self.c.query_row("SELECT count(*), ifnull(sum(size),0) FROM base WHERE kind='file'", [], |r| {
            Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64))
        })?)
    }

    /// The directories that the server has in a directory, with all that is in them.
    pub fn subfolders(&self, parent: Option<&str>) -> Result<Vec<Subfolder>> {
        let parent = parent.or(self.top.as_deref());
        let mut q = self.c.prepare(
            "WITH RECURSIVE t (top, id, kind, content) AS (
               SELECT entry_id, entry_id, kind, NULL FROM remote WHERE parent IS ?1 AND kind='dir' AND NOT deleted
               UNION SELECT t.top, r.entry_id, r.kind, r.content FROM t JOIN remote r ON r.parent=t.id
               WHERE t.kind='dir' AND NOT r.deleted)
             SELECT top, (SELECT name FROM remote WHERE entry_id=top), sum(t.kind='dir')>1, sum(t.kind='file'),
             ifnull(sum(size),0) FROM t LEFT JOIN content ON hash=t.content GROUP BY top",
        )?;
        let row = |r: &Row| {
            Ok(Subfolder {
                id: r.get(0)?,
                name: r.get(1)?,
                more: r.get(2)?,
                files: r.get::<_, i64>(3)? as u64,
                bytes: r.get::<_, i64>(4)? as u64,
            })
        };
        let mut all: Vec<Subfolder> = q.query_map([parent], row)?.collect::<rusqlite::Result<_>>()?;
        all.sort_by_cached_key(|s| (name::key(&s.name), s.id.clone()));
        Ok(all)
    }

    /// The files here that have one of these contents, as far as this computer knows.
    pub fn having(&self, wanted: &HashSet<Hash>) -> Result<Vec<Base>> {
        let sql = format!("SELECT {BASE} FROM base WHERE kind='file' ORDER BY entry_id");
        let mut q = self.c.prepare(&sql)?;
        let mut rows = q.query([])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            if hash(r, 4)?.is_some_and(|h| wanted.contains(&h)) {
                out.push(base_row(r)?);
            }
        }
        Ok(out)
    }

    /// Files and directories that got a name for conflicts, as far as this computer has them.
    pub fn conflicts(&self) -> Result<Vec<Base>> {
        let sql = format!("SELECT {BASE} FROM base WHERE name LIKE '% (conflict copy%' ORDER BY entry_id");
        let mut q = self.c.prepare_cached(&sql)?;
        Ok(q.query_map([], base_row)?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn remember_read(&self, path: &str, stat: &Stat, c: &Content) -> Result<()> {
        self.c.execute(
            "INSERT OR REPLACE INTO hashed VALUES (?1,?2,?3,?4)",
            params![path, serde_json::to_string(stat)?, c.size as i64, pack(&c.blocks)],
        )?;
        Ok(())
    }
    pub fn forget_read(&self, path: &str) -> Result<()> {
        self.c.prepare_cached("DELETE FROM hashed WHERE path=?1")?.execute([path])?;
        Ok(())
    }
    pub fn reads(&self) -> Result<Vec<(String, Stat, Content)>> {
        let mut q = self.c.prepare("SELECT path, stat, size, blocks FROM hashed")?;
        let mut rows = q.query([])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let stat = serde_json::from_str(r.get_ref(1)?.as_str()?)?;
            if let Some(c) = unpack(r.get(2)?, r.get_ref(3)?.as_blob()?) {
                out.push((r.get(0)?, stat, c));
            }
        }
        Ok(out)
    }
    /// Drops what nothing refers to any more.
    pub fn tidy(&self) -> Result<()> {
        self.c.execute(
            "DELETE FROM content WHERE hash NOT IN (SELECT content FROM remote WHERE content IS NOT NULL)
             AND hash NOT IN (SELECT content FROM base WHERE content IS NOT NULL)",
            [],
        )?;
        Ok(())
    }
}

impl State for Sql {
    fn base(&self, id: &str) -> Result<Option<Base>> {
        let mut q = self.c.prepare_cached(&format!("SELECT {BASE} FROM base WHERE entry_id=?1"))?;
        Ok(q.query_row([id], base_row).optional()?)
    }
    fn base_children(&self, parent: Option<&str>) -> Result<Vec<Base>> {
        let mut q =
            self.c.prepare_cached(&format!("SELECT {BASE} FROM base WHERE parent=?1 ORDER BY entry_id"))?;
        Ok(q.query_map([parent.unwrap_or("")], base_row)?.collect::<rusqlite::Result<_>>()?)
    }
    fn base_child(&self, parent: Option<&str>, key: &str) -> Result<Option<Base>> {
        let mut q = self.c.prepare_cached(&format!(
            "SELECT {BASE} FROM base WHERE parent=?1 AND name_key=?2 ORDER BY entry_id LIMIT 1"
        ))?;
        Ok(q.query_row([parent.unwrap_or(""), key], base_row).optional()?)
    }
    fn base_child_count(&self, parent: Option<&str>) -> Result<usize> {
        let mut q = self.c.prepare_cached("SELECT count(*) FROM base WHERE parent=?1")?;
        Ok(q.query_row([parent.unwrap_or("")], |r| r.get::<_, i64>(0))? as usize)
    }
    fn base_by_file_id(&self, file_id: &[u8]) -> Result<Vec<Base>> {
        let mut q =
            self.c.prepare_cached(&format!("SELECT {BASE} FROM base WHERE file_id=?1 ORDER BY entry_id"))?;
        Ok(q.query_map([file_id], base_row)?.collect::<rusqlite::Result<_>>()?)
    }
    fn remote(&self, id: &str) -> Result<Option<Remote>> {
        let mut q = self.c.prepare_cached(
            "SELECT entry_id, parent, name, kind, content, mtime, deleted FROM remote WHERE entry_id=?1",
        )?;
        let row = |r: &Row| {
            Ok(Remote {
                id: r.get(0)?,
                parent: seen_from(self.top.as_deref(), r.get(1)?),
                name: r.get(2)?,
                kind: kind(r, 3)?,
                content: hash(r, 4)?,
                mtime: r.get(5)?,
                deleted: r.get(6)?,
            })
        };
        Ok(q.query_row([id], row).optional()?)
    }
    fn content(&self, h: &Hash) -> Result<Option<Content>> {
        let row: Option<(i64, Vec<u8>)> = self
            .c
            .prepare_cached("SELECT size, blocks FROM content WHERE hash=?1")?
            .query_row([h.as_bytes()], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        Ok(row.and_then(|(size, b)| unpack(size, &b)))
    }
    fn top(&self) -> Option<&str> {
        self.top.as_deref()
    }
    fn skipped(&self) -> Option<&HashSet<EntryId>> {
        Some(&self.skipped)
    }
    fn remote_children(&self, id: &str) -> Result<Vec<EntryId>> {
        let mut q = self.c.prepare_cached("SELECT entry_id FROM remote WHERE parent=?1")?;
        Ok(q.query_map([id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    }
    fn put_base(&mut self, b: Base) -> Result<()> {
        self.c
            .prepare_cached(
                "INSERT OR REPLACE INTO base VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,
                 ifnull((SELECT rev FROM remote WHERE entry_id=?1 AND content IS ?6), 0))",
            )?
            .execute(params![
                b.id,
                b.parent.as_deref().unwrap_or(""),
                b.name,
                name::key(&b.name),
                b.kind.as_str(),
                b.content.as_ref().map(|h| &h.0[..]),
                b.stat.size as i64,
                b.stat.mtime_ns,
                b.stat.change_ns,
                b.stat.file_id,
            ])?;
        Ok(())
    }
    fn del_base(&mut self, id: &str) -> Result<()> {
        self.c.prepare_cached("DELETE FROM base WHERE entry_id=?1")?.execute([id])?;
        Ok(())
    }
}

impl Store for Sql {
    fn position(&self) -> Result<Position> {
        let v: Option<String> =
            self.c.query_row("SELECT value FROM note WHERE name='position'", [], |r| r.get(0)).optional()?;
        Ok(v.map(|v| serde_json::from_str(&v)).transpose()?.unwrap_or_default())
    }
    fn set_position(&mut self, p: &Position) -> Result<()> {
        let v = serde_json::to_string(p)?;
        self.c.prepare_cached("INSERT OR REPLACE INTO note VALUES ('position', ?1)")?.execute([v])?;
        Ok(())
    }
    fn outbox(&self) -> Result<Option<Outbox>> {
        let v: Option<String> =
            self.c.query_row("SELECT value FROM note WHERE name='outbox'", [], |r| r.get(0)).optional()?;
        Ok(v.map(|v| serde_json::from_str(&v)).transpose()?)
    }
    fn set_outbox(&mut self, o: Option<&Outbox>) -> Result<()> {
        match o {
            Some(o) => {
                let v = serde_json::to_string(o)?;
                self.c.execute("INSERT OR REPLACE INTO note VALUES ('outbox', ?1)", [v])?
            }
            None => self.c.execute("DELETE FROM note WHERE name='outbox'", [])?,
        };
        Ok(())
    }
    fn pending(&self) -> Result<Vec<EntryId>> {
        let mut q = self.c.prepare_cached("SELECT entry_id FROM pending ORDER BY entry_id")?;
        Ok(q.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    }
    fn add_pending(&mut self, id: &str) -> Result<()> {
        self.c.prepare_cached("INSERT OR IGNORE INTO pending VALUES (?1)")?.execute([id])?;
        Ok(())
    }
    fn del_pending(&mut self, id: &str) -> Result<()> {
        self.c.prepare_cached("DELETE FROM pending WHERE entry_id=?1")?.execute([id])?;
        Ok(())
    }
    fn put_change(&mut self, c: Change) -> Result<()> {
        if let (Some(h), Some(size), Some(blocks)) = (&c.content_hash, c.size, &c.blocks) {
            self.c.prepare_cached("INSERT OR IGNORE INTO content VALUES (?1,?2,?3)")?.execute(params![
                h.as_bytes(),
                size as i64,
                pack(blocks)
            ])?;
        }
        self.c.prepare_cached("INSERT OR REPLACE INTO remote VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)")?.execute(
            params![
                c.entry_id,
                c.parent_id,
                c.name,
                c.kind.as_str(),
                c.content_hash.as_ref().map(|h| &h.0[..]),
                c.mtime.unwrap_or(0),
                c.deleted,
                c.rev,
                c.lost_at
            ],
        )?;
        Ok(())
    }
    fn on_server(&self, h: &Hash) -> Result<bool> {
        let mut q = self.c.prepare_cached("SELECT EXISTS (SELECT 1 FROM remote WHERE content=?1)")?;
        Ok(q.query_row([h.as_bytes()], |r| r.get(0))?)
    }
    fn precious(&self, id: &str) -> Result<bool> {
        // A change made directly on the server's disk destroyed what was there, after this was synced. Or what
        // is here is nothing that the server ever named, because the disk altered it.
        let mut q = self.c.prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM base JOIN remote USING (entry_id) WHERE entry_id=?1 AND (base.rev<lost_at
             OR (base.content IS NOT NULL AND NOT EXISTS (SELECT 1 FROM content WHERE hash=base.content))))",
        )?;
        Ok(q.query_row([id], |r| r.get(0))?)
    }
    fn set_skipped(&mut self, ids: HashSet<EntryId>) -> Result<()> {
        self.c.execute("DELETE FROM skip", [])?;
        for id in &ids {
            self.c.prepare_cached("INSERT INTO skip VALUES (?1)")?.execute([id])?;
        }
        self.skipped = ids;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use trove_engine::client::Saved;

    #[test]
    fn a_newer_database_is_left_alone() -> Result<()> {
        let c = Connection::open_in_memory()?;
        c.pragma_update(None, "user_version", FORMAT + 1)?;
        assert!(Sql::start(c).is_err());
        Ok(())
    }

    /// The database gives the same answers as the state in memory that the sync rules are tested with.
    #[test]
    fn like_memory() -> Result<()> {
        for top in [None, Some("e1".to_string())] {
            like_memory_with(top)?;
        }
        Ok(())
    }
    fn like_memory_with(top: Option<String>) -> Result<()> {
        let (mut a, mut b) = (Saved::default(), Sql::in_memory()?.with_top(top.clone()));
        a.st.top = top;
        let mut seed = 7u64;
        let mut roll = |n: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        for i in 0..5000 {
            let id = format!("e{}", roll(30));
            let parent = (roll(3) > 0).then(|| format!("e{}", roll(4)));
            let (name, h) =
                (["A.txt", "a.TXT", "ä", "b"][roll(4) as usize].to_string(), Hash([roll(5) as u8; 32]));
            let file = roll(4) > 0;
            let kind = if file { Kind::File } else { Kind::Dir };
            match roll(6) {
                0..=2 => {
                    let stat = Stat {
                        size: roll(100),
                        mtime_ns: i,
                        file_id: vec![roll(6) as u8],
                        ..Stat::default()
                    };
                    let content = file.then_some(h);
                    let one = Base { id: id.clone(), parent, name, kind, content, stat };
                    a.put_base(one.clone())?;
                    b.put_base(one)?;
                }
                3 => {
                    a.del_base(&id)?;
                    b.del_base(&id)?;
                }
                4 => {
                    let c = Content::new(5, vec![h]).filter(|_| file);
                    let c = Change {
                        entry_id: id.clone(),
                        rev: i,
                        kind,
                        parent_id: parent,
                        name,
                        deleted: roll(5) == 0,
                        size: c.as_ref().map(|c| c.size),
                        mtime: c.as_ref().map(|_| i),
                        content_hash: c.as_ref().map(|c| c.hash),
                        blocks: c.map(|c| c.blocks),
                        lost_at: None,
                    };
                    a.put_change(c.clone())?;
                    b.put_change(c)?;
                }
                _ => {
                    a.add_pending(&id)?;
                    b.add_pending(&id)?;
                    let gone = format!("e{}", roll(30));
                    a.del_pending(&gone)?;
                    b.del_pending(&gone)?;
                }
            }
            let (id, p) = (format!("e{}", roll(30)), (roll(3) > 0).then(|| format!("e{}", roll(4))));
            let p = p.as_deref();
            let sorted = |mut v: Vec<Base>| {
                v.sort_by(|a, b| a.id.cmp(&b.id));
                v
            };
            assert_eq!(a.base(&id)?, b.base(&id)?);
            assert_eq!(a.remote(&id)?, b.remote(&id)?);
            assert_eq!(sorted(a.base_children(p)?), b.base_children(p)?);
            assert_eq!(a.base_child_count(p)?, b.base_child_count(p)?);
            for k in ["a.txt", "ä", "b"] {
                assert_eq!(a.base_child(p, k)?.is_some(), b.base_child(p, k)?.is_some());
            }
            assert_eq!(sorted(a.base_by_file_id(&[3])?), b.base_by_file_id(&[3])?);
            assert_eq!(a.pending()?, b.pending()?);
            if roll(50) == 0 {
                let ids: HashSet<EntryId> = (0..roll(3)).map(|_| format!("e{}", roll(30))).collect();
                a.set_skipped(ids.clone())?;
                b.set_skipped(ids)?;
            }
            assert_eq!(a.hidden(&id)?, b.hidden(&id)?);
            assert_eq!(a.name_is_hidden(p, "b")?, b.name_is_hidden(p, "b")?);
        }
        b.tidy()?;
        b.reset()?;
        assert!(b.base_children(None)?.is_empty() && b.pending()?.is_empty());
        Ok(())
    }
}
