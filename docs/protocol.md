# Sync protocol

Operations are named here and defined in [api.md](api.md).

## 1. Overview

```
        device                                            server
  watch local folder ── find_missing_chunks ──────▶  which do I lack?
                     ── upload_chunks ────────────▶  store, verify
                     ── submit_ops (batch) ───────▶  commit in order, resolve conflicts
  apply to disk     ◀── stream_heads ─────────────  "folder X has news"
                    ◀── list_changes (cursor) ────  current state of what changed
                    ◀── fetch_chunks ─────────────  data
```

The server holds the truth and orders everything. A device repeats one loop: pull, push, pull, apply. An item that fails is set aside and the loop goes on without it.

## 2. Connection

HTTP/2 over TLS 1.3 with the device token as a bearer credential. TLS pinning is in [keys.md §7](keys.md#7-tls-and-trust).

`stream_heads` is a long-lived server-sent event stream, one per device. It carries hints and never data:

| Event | Data | The device then |
|---|---|---|
| `head` | `{"folder_id"}` | pulls that folder |
| `wanted` | `{"folder_id"}` | calls `list_wanted_chunks` |
| `access` | `{}` | calls `get_self`, because its folders or roles changed |
| `bye` | `{"reason"}` | for `shutdown`, reconnects; for `revoked`, follows [client.md §4](client.md#4-staying-connected) |

On connecting, the server sends one `head` per readable folder. A comment line every 25 seconds keeps the connection alive. A lost hint does no harm, because devices also pull every 5 minutes, or every 60 seconds while the stream is down.

## 3. Content

A file is cut into chunks of exactly 4 MiB (4,194,304 bytes); only the last may be shorter. An empty file has no chunks.

- **Chunk hash**: `BLAKE3(chunk bytes)`
- **Content hash**: `BLAKE3(size as u64 little-endian ‖ chunk hashes as raw bytes, in order)`

The content hash identifies the whole file, and the server can check it without reading any data. Test vectors:

| Input | Chunk hashes | Content hash |
|---|---|---|
| empty | none | `71e0a99173564931c0b8acc52d2685a8e39c64dc52e3d02390fdac2a12b155cb` |
| `hello\n` (6 bytes) | `8e4c7c1b99dbfd50e7a95185fead5ee1448fa904a2fdd778eaf5f2dbfd629a99` | `d99226fe01b10345f8f813927166fdfb0616e220b18af1277ed52fec4f7dcb14` |
| 4 MiB of zero bytes | `04e52cd2da6a0e1f338b0078369130d96585c1de65057da5dd1283b12fb853e1` | `ac5b22c7c6e5557eb2a0cac37888fe53c899714f0b37c67e829e79337e0e3180` |
| 4 MiB + 1 zero bytes | the previous hash, then `2d3adedff11b61f14c886e35afa036736dcd87a74d27b5c1510225d0f592e213` | `1b38a1127902d752bc52be0f04629584ab2381482fcdd5b6c4335097049694ab` |

## 4. Moving chunks

**Framing.** `upload_chunks` requests and `fetch_chunks` responses are a sequence of frames, with nothing before, between or after:

```
32 bytes   chunk hash
 4 bytes   length, u32 little-endian
 n bytes   data
```

In a response, length `0xFFFFFFFF` with no data means the chunk is unavailable. In an upload, a length of 0 or above 4 MiB fails the request with `invalid_request`. This parser is the first fuzz target.

**Upload.** The device sends its hashes to `find_missing_chunks` and uploads those returned. A hash is reported missing unless the chunk is healthy and either is used in a folder this key can read, or is leased by this key ([D8](decisions.md#d8-presence-checks-never-reveal-other-peoples-data)). An interrupted upload resumes by asking again. The server commits an upload request as a whole; slow connections should send one chunk per request so that a break costs at most 4 MiB.

**Download.** The device writes to `.trove/staging/<entry_id>.part`, verifies each chunk's hash, and records it as done. After an interruption it requests only the rest. `get_chunk` accepts `Range` for the remainder of a partial chunk. Chunks already on the device, in any file it has synced, should be copied locally and not fetched.

**No compression.** Large files are mostly compressed already, and a LAN outruns the compressor.

## 5. The change feed

`list_changes` returns entries of one folder whose `rev` is above the cursor, in `rev` order, each in its current state:

```json
{
  "changes": [
    { "entry_id": "ent_01J…", "rev": 5121, "type": "file", "parent_id": "ent_01H…",
      "name": "budget.xlsx", "deleted": false, "size": 48211, "mtime": "2026-12-29T08:00:00.000Z",
      "content_hash": "d992…", "chunks": ["8e4c…"] }
  ],
  "cursor": "5121-9f3a21bc",
  "has_more": false
}
```

- Cursor `"0"` starts from the beginning. That is the first sync.
- An entry changed ten times appears once. One changed while the device is paging moves to a later page.
- Deleted entries appear as tombstones, with `deleted: true` and no `chunks`.
- A page ends at 1,000 entries or 8 MiB, and always holds at least one entry.
- A child can arrive before its parent. Devices therefore collect pages and apply only after `has_more` is false.

The cursor is `<seq>-<tag>`, where the tag is stored with that change. If the server has no such pair, it was restored from a backup, and it answers `cursor_invalid`. The device then reconciles (§8). Devices treat cursors as opaque.

## 6. Submitting changes

### 6.1 Batches

```json
{ "batch": 42,
  "ops": [
    { "op": "create", "entry_id": "ent_01J…", "type": "dir", "parent_id": null, "name": "Taxes" },
    { "op": "create", "entry_id": "ent_01K…", "type": "file", "parent_id": "ent_01J…", "name": "2026.pdf",
      "size": 6, "mtime": "…", "content_hash": "d992…", "chunks": ["8e4c…"] },
    { "op": "modify", "entry_id": "ent_01A…", "base_content": "71e0…",
      "size": 6, "mtime": "…", "content_hash": "d992…", "chunks": ["8e4c…"] },
    { "op": "move",   "entry_id": "ent_01B…", "parent_id": null, "name": "notes.txt" },
    { "op": "delete", "entry_id": "ent_01C…", "base_content": "d992…" }
  ] }
```

`base_content` is the content hash the device last synced for that entry. It is omitted when deleting a directory. The device generates the IDs of entries it creates, so later operations can refer to them.

A batch is one transaction. Its operations run in order, and one failing does not stop the others. If the whole request gets an error response, nothing in it was committed.

**Replay protection.** Batch numbers rise by any amount, per device and folder. The device saves a batch to disk before sending it, has one outstanding per folder, and resends the same bytes until it is answered.

| Received | Server does |
|---|---|
| Higher than the last | Commits it, and stores the response in the same transaction |
| Equal, same body | Returns the stored response |
| Equal, different body | `batch_reused` |
| Lower | `batch_stale`; the device ignores the answer |

The response has one result per operation, plus the folder's cursor after the commit:

```json
{ "batch": 42, "cursor": "5140-77ab01cd",
  "results": [ { "status": "applied", "entry_id": "ent_01J…" },
               { "status": "conflict_lost", "entry_id": "ent_01A…", "copy_id": "ent_01Q…" } ] }
```

### 6.2 Results

| Status | Meaning |
|---|---|
| `applied` | Done as asked |
| `merged` | The server already had this; `entry_id` is the entry to use |
| `conflict_won` | Your content is current; the other content was kept as `copy_id` |
| `conflict_lost` | The other content is current; yours was kept as `copy_id` |
| `superseded` | Not done, because something newer takes precedence; `reason` is `content_changed`, `not_empty`, `deleted` or `would_cycle` |
| `rejected` | Not possible; `reason` is `missing_chunks`, `invalid_name`, `invalid_content`, `unknown_entry`, `unknown_parent` or `too_deep` |

### 6.3 Commit rules

**Finding the parent.** Every operation that places an entry first resolves its parent:

1. The top level, or a live directory: use it.
2. A deleted directory: resolve its own parent the same way. If a live directory with the same name is there, use that one; otherwise restore the deleted one.
3. Unknown, or not a directory: `rejected`.

If an earlier operation in the batch was merged into another entry, later references to its ID mean that entry.

**Picking a winner.** The content with the later `mtime` wins, each capped at the server's current time. On a tie, the server's wins.

**`create`**. If the given `entry_id` is already in use, for example because a device lost track of an earlier batch, the server picks a new one and carries on.

| At that name there is | Result |
|---|---|
| Nothing | Create it. `applied` |
| A directory, and this is a directory | `merged` |
| A file with the same content | `merged` |
| A file with other content, which loses | That entry takes the new content; its old content becomes a new conflict copy. `conflict_won`, with the existing `entry_id` |
| A file with other content, which wins | The new entry is created under a conflict name. `conflict_lost`; `entry_id` and `copy_id` are both the new entry |
| A file against a directory | The new entry is created under a conflict name. `conflict_lost`, as above |

**`modify`**

| The entry is | Result |
|---|---|
| Deleted | Restore it with the new content. `applied` |
| Live, already with this content | `merged` |
| Live, content equals `base_content` | Replace. `applied` |
| Live, other content, which loses | Replace; the old content becomes a conflict copy beside it. `conflict_won` |
| Live, other content, which wins | The new content becomes a conflict copy beside it. `conflict_lost` |

**`move`** covers renames. The last one committed wins, because no data is at stake.

| Case | Result |
|---|---|
| The entry is deleted | `superseded: deleted` |
| The target is inside the entry itself | `superseded: would_cycle` |
| The target name is taken | Move it under a conflict name. `applied` |
| Otherwise | `applied` |

**`delete`**

| Case | Result |
|---|---|
| Already deleted | `merged` |
| A directory with live children | `superseded: not_empty` |
| A file whose content differs from `base_content` | `superseded: content_changed` |
| Otherwise | Becomes a tombstone; the content stays recoverable. `applied` |

A device deletes a directory by deleting its contents first, deepest first.

Every change to an entry gets the next `seq`, writes a `change` row and an event, and sets the entry's `rev`. The `change.kind` is derived: a move within the same parent is `rename`, and a tombstone brought back is `restore`.

Content is accepted only if every chunk is present and readable or leased by this key, every chunk but the last is 4 MiB, the sizes add up, and the content hash matches.

### 6.4 Conflict names

`report.pdf` becomes `report (conflict copy).pdf`, then `report (conflict copy 2).pdf`, using the first free name. The suffix goes before the last dot, unless that dot is the first character. Directories get it at the end. A name that would pass 255 bytes has its stem shortened on a character boundary.

The name carries no device or date. The `file.conflict` event records both sides.

## 7. The client

### 7.1 Local state

A SQLite file in the platform's application data directory holds, per folder:

| | |
|---|---|
| **base** | For each entry: parent, name and content as last agreed with the server, plus the local file's size, mtime and file ID |
| **remote** | For each entry: the server's latest state, from the feed |
| **cursor** | How far `remote` has been read |
| **outbox** | The batch awaiting an answer, if any |

Inside the synced folder, `.trove/` holds `staging/` and a `root` file naming the folder. **If `.trove/root` is missing or names another folder, that folder stops syncing.** This stops an unmounted disk from looking like a mass deletion.

### 7.2 The loop

Each folder has its own loop, independent of the others. It runs on a local change, on a hint, on a timer, at start, and whenever a transfer finishes:

1. **Pull** `list_changes` until `has_more` is false.
2. **Push**, if the outbox is empty: scan, plan a batch from what is ready, save it, send it. If the outbox is full, resend it.
3. **Pull** again, at least to the cursor returned by the push.
4. **Apply** what is ready, only if the outbox is empty and the cursor from every earlier push has been reached.
5. Repeat until there is nothing ready to push or apply.

The condition in step 4 matters. Applying before then would briefly undo the device's own change on disk.

**The loop never waits for file data.** Uploads and downloads run beside it. A batch carries only metadata, so it takes moments, whatever the size of the files.

**One item never holds up another.** An item that cannot proceed is set aside, and everything else carries on:

- An operation with content is *ready* once all its chunks are on the server. Until then it is left out of the batch.
- An item with a problem (§9) is left out, reported, and retried after 1 minute, doubling to 1 hour, and at once when the file changes. The user never has to dismiss anything for syncing to continue.
- Only true dependents wait with it: the contents of a new directory that cannot be created.
- At least half of the transfer slots (8 by default) are kept for files under 64 MiB while any are waiting, so large files cannot crowd out small ones.
- If the server answers a batch with an error, nothing in it was committed. The device retries, and after the third `internal` or `invalid_request` it splits the batch in half under new numbers, and again, until the operation at fault is alone. That one becomes a `server_refused` issue and the rest go through.

Only these stop a whole folder: the user paused it, the device lost access, the folder's location is missing (§7.1), or the server cannot be reached or trusted. A full disk stops only the direction that needs the space.

### 7.3 Push

**Scan.** The watcher marks paths, and a path is examined after 2 quiet seconds, or 30 seconds if it never goes quiet. An unchanged size, mtime and file ID means unchanged. Otherwise the file is hashed. A full rescan runs at start, when the watcher reports an overflow, and daily; a weekly one hashes every file.

**Match.** A local file is the same entry if its file ID matches `base`, even at a new path. That is how renames are found. A new file ID at a path where an entry was, as editors create when saving, is that entry with new content. A file that vanished from one path while another with the same content appeared elsewhere in the same scan is a move. Missing a rename is safe: it costs a delete and a create, and the chunks are already on the server.

**Upload.** Changed files are queued for upload. If a file changes while being read, it starts again.

**Plan.** The difference between disk and `base`, less what is not ready, becomes operations. They are ordered so that each is valid when replayed in sequence against `base`: parents before children, a name vacated before it is reused, a directory emptied before it is deleted. A `base` parent that no longer exists counts as nowhere. When no operation can go next:

1. If moves form a loop, such as two files swapping names, one goes first to a temporary top-level name, `.trove-move-<entry_id>`.
2. If a new item is waiting only for its name, because the item that had it is stuck, create it under a conflict name (§6.4). Its data is then safe. Its local name is unchanged, so a later loop renames it on the server once the name is free.
3. Otherwise, what remains waits for the next loop.

A long list is split into several batches.

**Record.** For every status except `rejected`, `base` takes the value that was sent, whoever won. The server has the device's data, so the local file is now clean, and the next apply brings in the final outcome. Two exceptions:

- If the server answered with a different `entry_id`, the local file takes that ID.
- If that ID already belongs to another local item, the two are one entry. For identical files, remove the newer duplicate. For directories, put the already-known directory where the new one is, unless that is inside itself, and move the new one's children into it, using conflict names where they clash. If that directory's own move was `superseded` in the same batch, ignore that result.

For `missing_chunks`, upload them and try again in a new batch. Other rejections become issues.

### 7.4 Apply

An entry is **clean** when its place and content on disk equal `base`. Only clean entries, and entries new to this device, are changed. A dirty entry waits until it has been pushed.

1. Take every clean entry where `remote` differs from `base`. Queue downloads for contents this device lacks.
2. Drop those that cannot be done yet: the content is still downloading, the target name is held by an item not in this set, the parent is not on this device, a directory to delete still has other children, or a directory would end up inside itself. Repeat until nothing more drops. A later loop handles them.
3. Move aside everything that moves or is deleted, then place everything, parents first.
4. Update `base` for each entry as it is finished.

If one entry fails to apply, such as a file open in another program, it becomes an issue and the others continue.

**Never overwrite blindly.** Before replacing or deleting a file, check that its size, mtime and file ID still match. Then rename the old file into `staging/`, put the new one in place without replacing anything that has appeared there, and check the old one again. If it changed at the last moment, put it back under a conflict name, and the next scan uploads it. Only then discard it. New files are flushed to disk before `base` is updated.

After a crash, items left in `staging/` are compared with `base` and either finished or put back. `base` is never ahead of the disk, so the worst case is repeated work.

### 7.5 Viewers

A device whose role is `viewer` never pushes. If a synced file was edited locally, the edit is kept beside it under a conflict name and the server's version is put back. Files the user added are left alone. Both are reported as `read_only` issues.

### 7.6 Around the loop

How the client starts, stays connected, retries, pauses and reports is in [client.md](client.md).

## 8. Reconcile

On `cursor_invalid`, the server has older knowledge than the device. The device pulls again from cursor `"0"` into an empty `remote`, compares by content and not by `rev`, and then resumes the normal loop:

| `base` has the entry, and the server | Device does |
|---|---|
| Has the same content | Nothing |
| Has different content | Submits `modify` with the device's own `base_content`, whichever is newer. The conflict rules then keep both |
| Has a tombstone | Deletes locally if clean, as usual |
| Has never heard of it | Submits `create` with the same `entry_id` |

Where only the name or parent differs, the server's is used, unless it was changed locally and not yet pushed.

Keeping both can leave a conflict copy of the old content for each file edited after the snapshot. That is deliberate: the server's content may equally be another device's new work, and a later `mtime` cannot tell the two apart.

The last row of the table is why tombstones are kept forever. They separate "deleted" from "lost in the restore".

A device that lost its own state simply registers again and starts at cursor `"0"`. Its files are submitted as creates, which merge with what the server has.

## 9. Names

**Rules.** 1 to 255 bytes of UTF-8. Not `.` or `..`. No `/`, `\`, NUL or control characters. Stored as given; at most 128 levels deep.

**Uniqueness.** Two live siblings may not share a `name_key`, which is the name after Unicode NFC normalisation, default case folding, and NFC again. `Readme` and `README` therefore collide on every platform, as they would on Windows and macOS.

**Issues.** Some items cannot sync everywhere. A device never skips one silently, and never lets one stop the rest (§7.2). It lists each in `report_status`:

| Issue | Cause |
|---|---|
| `name_unsupported` | This platform cannot store the name, such as `a:b` on Windows |
| `name_clash` | Two local names share a `name_key`; the first in byte order syncs |
| `name_invalid` | The local name breaks the rules above |
| `link_skipped` | A symbolic link or special file |
| `file_busy` | The file is locked, or kept changing for 10 minutes |
| `cloud_only` | Another sync program keeps this file online only, so there is no data to read |
| `server_refused` | The server failed on this one operation (§7.2) |
| `too_large` | Above the size limit |
| `read_only` | A change by a viewer (§7.5) |
| `no_permission` | The operating system refused access |
| `disk_full` | No room on this device |

**Ignored**, without an issue: `.trove`, `.DS_Store`, `Thumbs.db`, `desktop.ini`, and the hidden compatibility links Windows puts in user folders, such as `My Music`. The list is fixed.

## 10. Limits

| | |
|---|---|
| Operations per batch | 1,000 |
| `submit_ops` body | 40 MiB |
| File size | 2 TiB, or 524,288 chunks |
| Hashes per `find_missing_chunks` | 10,000 |
| `upload_chunks` body | 17 MiB, which fits four full chunks |
| Hashes per `fetch_chunks` | 1,000 |

## 11. When things fail

| Event | Recovery |
|---|---|
| Device killed while uploading | Asks which chunks are missing and continues |
| Device killed after sending a batch | Resends it and gets the stored response |
| Device killed while downloading | Continues the `.part` file |
| Device killed while applying | §7.4 |
| Server killed while receiving a chunk | The part file is discarded and the device retries |
| Server killed during a commit | SQLite rolls back; the resent batch commits once |
| Server disk full | `disk_full`; uploads wait and retry, while downloads, moves and deletes continue |
| One file cannot be read, stored or sent | It becomes an issue; everything else continues (§7.2) |
| Chunk corrupted on the server | [storage.md §7](storage.md#7-scrub) |
| Chunk corrupted in transit | The hash check fails and it is sent again |
| Old request replayed | §6.1 |
| Server restored from backup | §8 |

## 12. Versioning

The protocol version is the `v1` in the path. Additions that old clients can ignore keep it. Anything else becomes `v2`, served alongside. An unsupported version gets `unsupported_version`, and the client asks the user to update.
