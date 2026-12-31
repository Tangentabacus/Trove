# Sync protocol

Operations are named here and defined in [api.md](api.md).

## 1. Overview

```
        device                                            server
  watch local folder ── begin_uploads ────────────▶  which blocks do I lack?
                     ── upload_blocks ────────────▶  check, write to staging
                     ── submit_ops (batch) ───────▶  commit in order, resolve conflicts
  apply to disk     ◀── stream_heads ─────────────  "folder X has news"
                    ◀── list_changes (cursor) ────  current state of what changed
                    ◀── get_content ──────────────  data
```

The server's index holds the truth and orders everything. A device repeats one loop: pull, push, pull, apply. An item that fails is set aside and the loop goes on without it.

The server's own disk is a device too. It follows the same loop, without the network ([storage.md §2](storage.md#2-the-library-is-a-device)).

## 2. Connection

HTTP/2 over TLS 1.3 with the device token as a bearer credential. TLS pinning is in [keys.md §7](keys.md#7-tls-and-trust).

`stream_heads` is a long-lived server-sent event stream, one per device. It carries hints and never data:

| Event | Data | The device then |
|---|---|---|
| `head` | `{"folder_id"}` | pulls that folder |
| `wanted` | `{"folder_id"}` | calls `list_wanted_contents`, as it also does after connecting and once an hour ([storage.md §6](storage.md#6-verification)) |
| `access` | `{}` | calls `get_self`, because its folders, roles or settings changed |
| `bye` | `{"reason"}` | for `shutdown`, reconnects; for `revoked`, follows [client.md §4](client.md#4-staying-connected) |

On connecting, the server sends one `head` per readable folder. A comment line every 25 seconds keeps the connection alive. A lost hint does no harm, because devices also pull every 5 minutes, or every 60 seconds while the stream is down.

## 3. Content

A file is described as blocks of exactly 4 MiB (4,194,304 bytes); only the last may be shorter. An empty file has no blocks. Blocks exist for transfer and checking only. On every disk, the server's included, a file is one ordinary file.

- **Block hash**: `BLAKE3(block bytes)`
- **Content hash**: `BLAKE3(size as u64 little-endian ‖ block hashes as raw bytes, in order)`

The content hash identifies the whole file. Test vectors:

| Input | Block hashes | Content hash |
|---|---|---|
| empty | none | `71e0a99173564931c0b8acc52d2685a8e39c64dc52e3d02390fdac2a12b155cb` |
| `hello\n` (6 bytes) | `8e4c7c1b99dbfd50e7a95185fead5ee1448fa904a2fdd778eaf5f2dbfd629a99` | `d99226fe01b10345f8f813927166fdfb0616e220b18af1277ed52fec4f7dcb14` |
| 4 MiB of zero bytes | `04e52cd2da6a0e1f338b0078369130d96585c1de65057da5dd1283b12fb853e1` | `ac5b22c7c6e5557eb2a0cac37888fe53c899714f0b37c67e829e79337e0e3180` |
| 4 MiB + 1 zero bytes | the previous hash, then `2d3adedff11b61f14c886e35afa036736dcd87a74d27b5c1510225d0f592e213` | `1b38a1127902d752bc52be0f04629584ab2381482fcdd5b6c4335097049694ab` |

## 4. Moving data

Everything here is within one folder. What exists in other folders is never revealed or used.

**Upload.** `begin_uploads` takes up to 1,000 contents, each with its hash, size and block hashes. For each, the server answers with the ranges of block positions it still needs:

```json
{ "uploads": [ { "content_hash": "1b38…", "needed": [[0, 1]] },
               { "content_hash": "d992…", "needed": [] } ] }
```

An empty list means the content is ready to use in a batch. The server fills in blocks it already has in the folder. The device sends the rest with `upload_blocks`, in any order and in parallel. After an interruption of any length up to 7 days, calling `begin_uploads` again returns what is left. That is the whole resume mechanism, on every client including the browser.

**Download.** `get_content` returns a file's bytes and accepts `Range`. `fetch_contents` returns many small files in one response. The device writes the file from start to end into `.trove/staging/`, verifies each block, and after an interruption checks what is there and goes on behind it. Blocks that the previous version of the file has are copied from there, wherever in it they are, and only the others are requested, with one `Range` for each run of them. The old file may change or go meanwhile, so what is copied is verified too, and downloaded if it is not right. A change that shifts everything behind it, such as a byte inserted at the start, leaves no block as it was.

**Framing.** `upload_blocks` requests and `fetch_contents` responses are a sequence of frames, with nothing before, between or after:

```
32 bytes   content hash
 4 bytes   block position, u32 little-endian
 4 bytes   length, u32 little-endian
 n bytes   data
```

In a response, length `0xFFFFFFFF` with no data means that content is unavailable. An empty file is one frame with position 0 and length 0. In an upload, a length of 0 or above 4 MiB fails the request with `invalid_request`. The server checks blocks as they arrive and keeps no more than a few in memory, so a request may be of any length. A request that fails may leave some of its blocks unrecorded; `begin_uploads` says which.

**No compression.** Large files are mostly compressed already, and a LAN outruns the compressor.

## 5. The change feed

`list_changes` returns entries of one folder whose `rev` is above the cursor, in `rev` order, each in its current state:

```json
{
  "changes": [
    { "entry_id": "ent_01J…", "rev": 5121, "type": "file", "parent_id": "ent_01H…",
      "name": "budget.xlsx", "deleted": false, "size": 48211, "mtime": "2026-12-29T08:00:00.000Z",
      "content_hash": "d992…", "blocks": ["8e4c…"] }
  ],
  "cursor": "5121-9f3a21bc",
  "has_more": false
}
```

- Cursor `"0"` starts from the beginning. That is the first sync.
- An entry changed ten times appears once. One changed while the device is paging moves to a later page.
- Deleted entries appear as tombstones, with `deleted: true` and no `blocks`.
- `lost_at` is the `rev` of the latest change made directly on the server's disk that destroyed earlier content (§7.4). It covers all such changes before it, so none is missed when several are read as one.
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
      "size": 6, "mtime": "…", "content_hash": "d992…", "blocks": ["8e4c…"] },
    { "op": "modify", "entry_id": "ent_01A…", "base_content": "71e0…",
      "size": 6, "mtime": "…", "content_hash": "d992…", "blocks": ["8e4c…"] },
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
| `superseded` | Not done, because something newer takes precedence; `reason` is `content_changed`, `not_empty`, `deleted`, `would_cycle` or `joined` |
| `rejected` | Not possible; `reason` is `missing_content`, `invalid_name`, `invalid_content`, `unknown_entry`, `unknown_parent`, `too_deep` or `held` ([§6.5](#65-mass-changes)) |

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
| Live, but a new file of the same batch was merged into it | The new content becomes a conflict copy beside it, because these are two files. `conflict_lost` |
| Live, other content, which loses | Replace; the old content becomes a conflict copy beside it. `conflict_won` |
| Live, other content, which wins | The new content becomes a conflict copy beside it. `conflict_lost` |

**`move`** covers renames. The last one committed wins, because no data is at stake.

| Case | Result |
|---|---|
| The entry is deleted | `superseded: deleted` |
| The target is inside the entry itself | `superseded: would_cycle`. An entry with a temporary name (§7.3) gets the name that was sent, where it is |
| The target name is taken | Move it under a conflict name. `applied` |
| Otherwise | `applied` |

**`delete`**

| Case | Result |
|---|---|
| Already deleted | `merged` |
| A new item of the same batch was merged into it | `superseded: joined` |
| A directory with live children | `superseded: not_empty` |
| A file whose content differs from `base_content` | `superseded: content_changed` |
| Otherwise | Becomes a tombstone; the content stays recoverable. `applied` |

A device deletes a directory by deleting its contents first, deepest first.

Every change to an entry gets the next `seq`, writes a `change` row and an event, and sets the entry's `rev`. The `change.kind` is derived: a move within the same parent is `rename`, and a tombstone brought back is `restore`.

Content is accepted only if it is already in the folder or its upload is complete. `begin_uploads` has checked that the hash, size and blocks agree.

### 6.4 Conflict names

`report.pdf` becomes `report (conflict copy).pdf`, then `report (conflict copy 2).pdf`, using the first free name. The suffix goes before the last dot, unless that dot is the first character. Directories get it at the end. A name that would pass 255 bytes has its stem shortened on a character boundary.

The name carries no device or date. The `file.conflict` event records both sides.

### 6.5 Mass changes

Ransomware, a broken program or a wrong click can change or delete thousands of files at once, and sync would carry that to every computer within minutes. So the server counts what each computer does in each folder, over the last hour, and holds back what goes too far:

| Kind | Held from |
|---|---|
| `damaged` | 50 files that could be recognised by their contents (pictures, documents, archives, text and more) and now cannot |
| `changed` | 1,000 files with new contents |
| `deleted` | 1,000 files, or 100 if that is more than half of the folder |

Files whose contents came less than an hour ago count only as `damaged`, so unpacking an archive and deleting it again is no mass change. Creating, renaming and moving are never held, and the browser and the API are not counted, because a person decides there.

**Only that change waits.** A held operation is `rejected` with `held`. Operations of that kind on other files of the same computer in the same folder are held too, and everything else goes on: new files, other kinds of change, other folders and other computers. Every version of the app tries a rejected operation again later, at most an hour apart, so older ones need no update. Newer ones show the question.

**The answer.** The computer, the web page and alerts ask ([api.md](api.md), `list_holds`). `allow` lets this kind through. `undo` brings back what got through before it was noticed, and does the same with the rest when the computer sends it: the operation is applied and reverted in the same transaction. The computer then downloads the old contents like any other change, and what it had is kept as an old version. After `undo` of `damaged` or `changed`, new names from up to 10 minutes before are reverted as well, because ransomware renames too. What other computers did to the same files stays. An answer lapses 3 hours after the computer has come back to it. Without an answer the change stays held, also over a restart.

Not seen: files changed directly on the server's disk, for example through a network share. No computer sent them, and the old contents are already gone ([storage.md §5](storage.md#5-old-versions-and-trash)). Ransomware that leaves the first bytes of files as they were is noticed only as `changed`.

## 7. The client

### 7.1 Local state

A SQLite file in the platform's application data directory holds, per folder:

| | |
|---|---|
| **base** | For each entry: parent, name, content and `rev` as last agreed with the server, plus the local file's size, mtime, change time and file ID |
| **remote** | For each entry: the server's latest state, from the feed |
| **cursor** | How far `remote` has been read |
| **outbox** | The batch awaiting an answer, if any |

Inside the synced folder, `.trove/` holds `staging/`, `kept/` and a `root` file naming the folder. **If `.trove/root` is missing or names another folder, that folder stops syncing.** This stops an unmounted disk from looking like a mass deletion.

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

- An operation with content is *ready* once its upload is complete. Until then it is left out of the batch.
- An item with a problem (§9) is left out, reported, and retried after 1 minute, doubling to 1 hour, and at once when the file changes. The user never has to dismiss anything for syncing to continue.
- Only true dependents wait with it: the contents of a new directory that cannot be created.
- At least half of the transfer slots (8 by default) are kept for files under 64 MiB while any are waiting, so large files cannot crowd out small ones.
- If the server answers a batch with an error, nothing in it was committed. The device retries, and after the third `internal` or `invalid_request` it splits the batch in half under new numbers, and again, until the operation at fault is alone. That one becomes a `server_refused` issue and the rest go through.

Only these stop a whole folder: the user paused it, the device lost access, the folder's location is missing (§7.1), or the server cannot be reached or trusted. A full disk stops only the direction that needs the space.

### 7.3 Push

**Scan.** The watcher marks paths, and a path is examined after 2 quiet seconds, or 30 seconds if it never goes quiet. Unchanged size, mtime, change time and file ID mean unchanged. Otherwise the file is hashed. (The change time is the one the file system sets itself on every write, `ctime` or its Windows equivalent. Programs that put the old mtime back cannot hide an edit from it.) A full rescan runs at start, when the watcher reports an overflow, and every hour. Once a week, a check-up hashes every file that is on the device ([client.md §14](client.md#14-check-up)).

**Damage is not an edit.** If the hash differs while all four of those are unchanged, the disk altered the file, or a program that hides its changes did. The check-up finds this. The file is not pushed, and its space is not freed by Trove, until the user says which version is right: the server's, which moves the odd one to `.trove/kept/` once the good one has been downloaded, or the one that is here, which is then sent as an edit; the server's own disk follows [storage.md §6](storage.md#6-verification). On file systems with no change time the two cases look alike, so the odd bytes are uploaded as a conflict copy and the original content is restored.

**Match.** A local file is the same entry if its file ID matches `base`, even at a new path. That is how renames are found. A new file ID at a path where an entry was, as editors create when saving, is that entry with new content. A file that vanished from one path while another with the same content appeared elsewhere in the same scan is a move. Missing a rename is safe: it costs a delete and a create, and the server already has the blocks.

**Upload.** Changed files are queued for upload. If a file changes while being read, it starts again.

**Plan.** The difference between disk and `base`, less what is not ready, becomes operations. They are ordered so that each is valid when replayed in sequence against `base`: parents before children, a name vacated before it is reused, a directory emptied before it is deleted. A `base` parent that no longer exists counts as nowhere. When no operation can go next:

1. If moves form a loop, such as two files swapping names, one goes first to a temporary top-level name, `.trove-move-<entry_id>`. This is done only when nothing in the loop is held back, so that the real name follows.
2. If a new item is waiting only for its name, because the item that had it is stuck, create it under a conflict name (§6.4). Its data is then safe. Its local name is unchanged, so a later loop renames it on the server once the name is free.
3. Otherwise, what remains waits for the next loop.

A long list is split into several batches.

**Record.** For every status except `rejected`, `base` takes the value that was sent, whoever won. The server has the device's data, so the local file is now clean, and the next apply brings in the final outcome. Two exceptions:

- If the server answered with a different `entry_id`, the local file takes that ID.
- If that ID already belongs to another local item, the two are one entry. For identical files, remove the newer duplicate. For directories, put the already-known directory where the new one is, unless that is inside itself, and move the new one's children into it, using conflict names where they clash. If that directory's own move was `superseded` in the same batch, ignore that result.

For `missing_content`, upload it and try again in a new batch. Other rejections become issues.

### 7.4 Apply

An entry is **clean** when its place and content on disk equal `base`. Only clean entries, and entries new to this device, are changed. A dirty entry waits until it has been pushed.

1. Take every clean entry where `remote` differs from `base`. An entry inside a skipped subfolder (§7.6) counts as deleted here. Queue downloads for contents this device lacks.
2. Drop those that cannot be done yet: the content is still downloading, the target name is held by an item not in this set, the parent is not on this device, a directory to delete still has other children, or a directory would end up inside itself. Repeat until nothing more drops. A later loop handles them. If all that keeps a deleted directory is something that can never be pushed, such as a link or a viewer's own files, it leaves `base` and stays on this disk as a new directory. An editor's device then pushes it again, without what was deleted from it.
3. Move aside everything that moves or is deleted, then place everything, parents first.
4. Update `base` for each entry as it is finished.

If one entry fails to apply, such as a file open in another program, it becomes an issue and the others continue.

**Never overwrite blindly.** Before replacing or deleting a file, check that its size, mtime, change time and file ID still match. Then rename the old file into `staging/`, put the new one in place without replacing anything that has appeared there, and check the old one again. If it changed at the last moment, put it back under a conflict name, and the next scan uploads it. Only then discard it, with two exceptions: the server keeps it as an old version, and any device moves it to `.trove/kept/` for 30 days if its `base` is older than the entry's `lost_at`, or during a reconcile (§8), because the server may have no copy. New files are flushed to disk before `base` is updated.

The old file leaves `staging/` only after the round is safely written down in `base`. After a crash, items left in `staging/` are compared with `base` and either finished or put back. Without the old file, a name that now holds another file would look like an edit by the user. `base` is never ahead of the disk, so the worst case is repeated work.

### 7.5 Viewers

A device whose role is `viewer` never pushes. If a synced file was edited locally, the edit is kept beside it under a conflict name and the server's version is put back. Files the user added are left alone. Both are reported as `read_only` issues.

### 7.6 Skipped subfolders

A device can skip any directory of a folder, chosen by `entry_id`, so a rename does not bring it back.

- `remote` still tracks everything. Skipped directories and all below them are treated as absent when applying, so they are removed from this device's disk by the normal apply step, with its checks.
- An entry removed that way also leaves `base`. The device therefore never mistakes the absence for a deletion by the user.
- **Nothing below a skipped directory is ever pushed as a deletion.** An entry that is in `base` and gone from the disk just leaves `base`. This is how it looks when the power fails between removing a file and noting it. When a skip ends, entries still in `base` that are not on the disk leave it as well, for the same reason.
- What is new or changed in a directory that is being removed is pushed first, and then removed.
- Something moved into a skipped directory leaves this device. Something moved out arrives, with everything in it.
- A new local directory whose name belongs to a skipped one is not pushed, nor is anything in it. It becomes a `name_skipped` issue. A new file of that name is pushed, and gets a conflict name like any other (§6.4).
- What can never be pushed, such as a link or a viewer's own files, keeps its directory on the disk. That directory leaves `base` and becomes a `name_skipped` issue.
- Deleting a directory that has a skipped one in it deletes the rest. The directory itself stays on the server, because it is not empty there, and comes back.
- Stopping the skip makes the entries differ from `base` again, and they download.

### 7.7 One directory instead of the folder

A device can have one directory of a folder, the *top*, in place of the whole, and several of them in several places ([client.md §5](client.md#5-desktop-documents-and-other-personal-folders)). To the server nothing is different.

- Each place has a loop, `base` and `remote` of its own. `remote` tracks the whole folder, so a directory that is moved in arrives with everything in it.
- When `remote` is read, a parent that is the top counts as the top level, and everything outside the top counts as skipped (§7.6). What is moved out therefore leaves the disk, and is never pushed as a deletion.
- When a batch is sent, the top level becomes the top.
- While the top is deleted, the place only pulls. It applies and pushes nothing.
- Every place skips the tops of the others. Skips above its own top mean nothing to it.
- The server numbers batches and keeps the status for each device and folder. Places in one folder therefore take turns: a batch that was not sent yet gets a higher number if another place was faster. One that may have been sent keeps its number, and `batch_stale` is dealt with as always (§6.1). They report one status, with the worst state and all issues.

### 7.8 Around the loop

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

The server's library usually survives with the newer files, so its content is normally the same as the device's. Where it is older, a conflict copy of the old content appears. That is deliberate: the server's content may equally be another device's new work, and a later `mtime` cannot tell the two apart.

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
| `name_skipped` | The name belongs to a subfolder this device skips (§7.6) |
| `link_skipped` | A symbolic link or special file |
| `file_busy` | The file is locked, or kept changing for 10 minutes |
| `cloud_only` | The file is online only and there is no data to read: it belongs to another sync program, or the server no longer has it |
| `server_refused` | The server failed on this one operation (§7.2) |
| `too_large` | Above the size limit |
| `damaged` | The content changed although nothing says that the file was changed (§7.3) |
| `read_only` | A change by a viewer (§7.5) |
| `no_permission` | The operating system refused access |
| `disk_full` | No room on this device |
| `conflict` | Both versions of a file are there, and nobody has chosen yet. `path` is the copy. Both sync, every device that may write reports it, and it makes no event |

**Ignored**, without an issue: `.trove`, `.DS_Store`, `Thumbs.db`, `desktop.ini`, Nextcloud's own `.sync_*.db*` and `.nextcloudsync.log`, and the hidden compatibility links Windows puts in user folders, such as `My Music`. The list is fixed.

## 10. Limits

| | |
|---|---|
| Operations per batch | 1,000 |
| `submit_ops` body | 40 MiB |
| File size | 2 TiB, or 524,288 blocks |
| Contents per `begin_uploads` | 1,000, within 40 MiB |
| `upload_blocks` body | 17 MiB, which fits four full blocks |
| Contents per `fetch_contents` | 1,000, each of one block at most |

## 11. When things fail

| Event | Recovery |
|---|---|
| Device killed while uploading | Asks which blocks are still needed and continues |
| Device killed after sending a batch | Resends it and gets the stored response |
| Device killed while downloading | Continues the `.part` file |
| Device killed while applying | §7.4 |
| Server killed while receiving a block | The block is not marked done, and the device sends it again |
| Server killed after a commit, before the file is in place | The file is served from staging, and apply finishes the move |
| A file is changed on the server's disk while a device changes it too | The conflict rules keep both |
| Server killed during a commit | SQLite rolls back; the resent batch commits once |
| Server disk full | `disk_full`; uploads wait and retry, while downloads, moves and deletes continue |
| One file cannot be read, stored or sent | It becomes an issue; everything else continues (§7.2) |
| File damaged on the server's disk | [storage.md §6](storage.md#6-verification) |
| Block damaged in transit | The hash check fails and it is sent again |
| Old request replayed | §6.1 |
| Server restored from backup | §8 |

## 12. Versions

**The promise.** The app and the server work together whichever of the two is newer, from 0.3.0 on. People update them at different times and in any order, and syncing goes on meanwhile. What is new in one of them may have to wait for the other.

The version of the protocol is the `v1` in the path. A change that keeps the promise stays in `v1`:

| Change | Allowed in `v1` | Because |
|---|---|---|
| A new operation | Yes | An older server answers `not_found` with fixed words. The app then says that the server needs an update, and does not take it for a missing file |
| A new field in an answer, a new event in `stream_heads`, a new error code | Yes | Older apps ignore the first two, and treat an unknown code as any other error |
| A new parameter that may be left out | Yes, but the app sends it only if the `version` in `get_self` knows it | Servers refuse parameters they do not know. Ignoring one could do something else than was asked |
| A new `op`, `type`, `status` or framing in §4 to §6 | No | An older app or server could not read the rest of the message either |
| Removing or renaming anything, a new required parameter, a new meaning | No | |

Anything else becomes `v2`, and the server keeps `v1` beside it for at least a year. A server answers `unsupported_version` for a version that it does not have, whether it is too old or too new for it. The app then keeps its files and its connection, asks the user to update, and goes on by itself afterwards.

**Data on disk** follows the same idea. A newer Trove takes over the database of an older one. The format number goes up only when an older version could not use the database any more, and that older version then refuses to open it and changes nothing.

**Checked on every change.** `deploy/versions.sh` takes the oldest and the latest released version, updates the server before the app and the app before the server, and syncs in both directions after each step.
