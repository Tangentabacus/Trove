# Storage

Tables are defined in [schema.sql](schema.sql). This document covers everything around them.

## 1. Data directory

```
/data
├── trove.db              live database (WAL mode: also trove.db-wal, trove.db-shm)
├── chunks/ab/cd/<hash>   one file per chunk, by the first two byte pairs of its hash
├── tmp/                  uploads in progress, as <random>.part; emptied at start
├── quarantine/<hash>     chunks that failed verification
├── backup/trove.db       latest consistent snapshot
└── tls/                  cert.pem and key.pem
```

Everything the server owns is here, and all of it must be on one filesystem so that renames are atomic. The directory contains the TLS private key and all file data, so a backup of it is as sensitive as the server.

## 2. SQLite settings

`journal_mode=WAL`, `synchronous=FULL`, `foreign_keys=ON`. All writes go through one writer task; reads use a pool. The server refuses to start if `meta.schema_version` is newer than it knows, and migrates forward in one transaction if it is older, after taking a snapshot.

## 3. Writing a chunk

1. Stream the bytes to `tmp/<random>.part` while hashing.
2. If the hash does not match, delete the part and fail with `chunk_mismatch`.
3. Flush the file, rename it into `chunks/`, flush the directory.
4. Insert the `chunk` row and a `chunk_lease` for the uploading key.
5. Respond.

Flushes are combined across all chunks in one request. A chunk exists only if it has a row, so a crash at any step leaves at most an orphan file, which the scrub removes. If the chunk already exists, only the lease is written.

**Performance gate.** Many small files on a hard disk are the hard case, because each chunk is its own file. Phase 1 must measure 100,000 files of 20 KiB on a hard disk. If that takes more than 10 minutes, pack small chunks into larger files. The protocol does not expose chunk layout, so clients would not notice.

## 4. References and leases

- `chunk_ref` counts, per folder, how many versions use a chunk. It answers both "may this key read this chunk?" and "is this chunk in use?".
- `chunk_lease` protects chunks that are uploaded and not yet committed. A lease lasts 7 days and is renewed whenever the key asks about or uploads the chunk. A first sync that takes weeks therefore never loses progress.

## 5. Retention

`retention_days` (default 30) governs both old versions and deleted entries.

- A version that has not been current for that long is purged: its row goes and its chunk references are released.
- A deleted entry loses its last version on the same schedule. Its `entry` row stays forever as a tombstone, so that a device returning after a year deletes its copy instead of bringing the file back.
- A deleted folder can be restored for that long, then its entries, versions and roles are purged. Its events and changes stay.

## 6. Garbage collection

Runs daily. A chunk is collected when it has no references, no live lease, and has been unreferenced for at least 48 hours. The row is deleted first and the file second, while holding an in-process lock on that hash so a simultaneous upload cannot be unlinked.

The 48-hour delay is what makes live backups safe (§8).

## 7. Scrub

Every `scrub_interval_days` (default 30) the server reads every chunk and checks its hash. It also removes files in `chunks/` that have no row.

A bad or missing chunk is moved to `quarantine/`, marked `corrupt`, and logged as `server.chunk_corrupt`. From then on `find_missing_chunks` reports it as missing, and `list_wanted_chunks` asks devices for it. Any device that still has the file uploads the chunk again, which clears the mark and logs `server.chunk_healed`. The same path runs when an ordinary read finds a bad chunk.

## 8. Backup and restore

A snapshot is written with `VACUUM INTO` a temporary file that then replaces `backup/trove.db`. It runs nightly, before schema migrations, and on `create_snapshot`.

**To back up**, copy the data directory. The server can stay running. `trove.db` in the copy may be unusable, but `backup/trove.db` is always sound, and every chunk it refers to is in the copy provided the copy finishes within 24 hours of starting. Calling `create_snapshot` first makes the copy current instead of up to a day old.

**To restore**, put the directory in place and run `trove-server restore`, which replaces `trove.db` with the snapshot. If the server was stopped cleanly before the copy, this step is unnecessary.

After a restore the server knows less than its devices. Their cursors no longer match, which triggers the reconcile in [protocol §8](protocol.md#8-reconcile). Files added since the snapshot are uploaded again by any device that has them. Files edited since then may leave a conflict copy of their older content, and files deleted since then may come back. Events since the snapshot are lost.

## 9. Full disk

When free space falls below `min_free_bytes` (default 1 GiB) the server logs `server.disk_low` and refuses chunk uploads with `disk_full`. Deletes, permission changes and reads keep working, because they are how the situation gets fixed.
