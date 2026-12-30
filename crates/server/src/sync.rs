//! Batches from devices, with replay protection (docs/protocol.md §6.1).

use crate::{
    db::Tx,
    error::{ApiError, Code, Result},
    event::Event,
    guard::Guard,
    index::{Commit, Folder, head},
};
use rusqlite::{OptionalExtension, params};
use serde_json::json;
use trove_core::proto::{Batch, BatchResponse};

pub const MAX_OPS: usize = 1000;

/// Commits a batch, or returns the stored response if this is a repeat. The response is raw JSON.
pub fn submit(tx: &mut Tx, folder: Folder, device: &str, body: &[u8]) -> Result<Vec<u8>> {
    submit_guarded(tx, folder, device, body, &parse(body)?, &mut None)
}

pub fn parse(body: &[u8]) -> Result<Batch> {
    serde_json::from_slice(body).map_err(|e| ApiError::invalid(format!("The batch is malformed: {e}")))
}

/// The same with a guard, which is still there afterwards with what it learned.
pub fn submit_guarded(
    tx: &mut Tx,
    folder: Folder,
    device: &str,
    body: &[u8],
    batch: &Batch,
    guard: &mut Option<Guard>,
) -> Result<Vec<u8>> {
    if batch.ops.len() > MAX_OPS {
        return Err(ApiError::invalid("A batch holds at most 1,000 operations"));
    }
    if batch.batch == 0 || batch.batch > i64::MAX as u64 {
        return Err(ApiError::invalid("batch must be a positive number"));
    }
    let hash = blake3::hash(body);
    type Last = (i64, Option<Vec<u8>>, Option<Vec<u8>>);
    let last: Option<Last> = tx
        .c
        .query_row(
            "SELECT last_batch, batch_hash, batch_response FROM device_folder WHERE device_id=?1 AND folder_id=?2",
            [device, &folder.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    if let Some((n, h, response)) = last {
        if (batch.batch as i64) < n {
            return Err(ApiError::of(Code::BatchStale));
        }
        if batch.batch as i64 == n {
            return match (h, response) {
                (Some(h), Some(r)) if h == hash.as_bytes() => {
                    tx.logged = true;
                    Ok(r)
                }
                _ => Err(ApiError::of(Code::BatchReused)),
            };
        }
    }
    if let Some(g) = guard.as_mut() {
        g.open(tx, &folder, &batch.ops)?;
    }
    let mut commit = Commit::new(tx, folder.clone())?;
    commit.guard = guard.take();
    let results = commit.submit(&batch.ops)?;
    *guard = commit.guard.take();
    let counts: serde_json::Map<_, _> = commit
        .counts
        .iter()
        .map(|(s, n)| {
            (serde_json::to_value(s).expect("a name").as_str().expect("a name").to_string(), json!(n))
        })
        .collect();
    let answer = BatchResponse { batch: batch.batch, cursor: head(tx.c, &folder.id)?, results };
    let answer = serde_json::to_vec(&answer)?;
    tx.c.execute(
        "INSERT INTO device_folder (device_id, folder_id, last_batch, batch_hash, batch_response) VALUES (?1,?2,?3,?4,?5)
         ON CONFLICT DO UPDATE SET last_batch=?3, batch_hash=?4, batch_response=?5",
        params![device, folder.id, batch.batch as i64, hash.as_bytes(), answer],
    )?;
    let n = batch.ops.len();
    let msg = format!(
        "{} sent {n} change{} to {}{}",
        tx.who.label(),
        if n == 1 { "" } else { "s" },
        folder.name,
        tx.who.from()
    );
    tx.event(
        Event::new("sync.pushed", msg)
            .folder(&folder.id, &folder.name)
            .data(json!({"batch": batch.batch, "counts": counts})),
    )?;
    Ok(answer)
}
