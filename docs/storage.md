# Storage

**Your files are ordinary files.** Each synced folder is a normal directory on the server. Plex, a Samba share, a backup tool or a terminal can read it, change it and add to it, and Trove picks up the changes. If Trove disappeared tomorrow, the files would still be there under their own names.

Tables are defined in [schema.sql](schema.sql). This document covers everything around them.

## 1. Layout

```
/data                         Trove's own state; best on an SSD
├── trove.db                  live database (also trove.db-wal, trove.db-shm)
├── backup/trove.db           latest consistent snapshot
├── backup/paths.txt          every directory a full backup needs
├── tls/                      cert.pem and key.pem
└── files/                    the library
    ├── Family/               a synced folder: plain files
    │   ├── Taxes/2026.pdf
    │   └── .trove/           hidden, on the same disk as the files it serves
    │       ├── root          names the folder
    │       ├── staging/      uploads in progress
    │       └── versions/     replaced and deleted files, whole, by version ID
    └── Media/                can be a mount of an existing share
```

One volume is enough. To keep large files elsewhere, mount any directory at `files/<name>`:

```
docker run -d --name trove -p 8443:8443 \
  -v /mnt/cache/appdata/trove:/data \
  -v /mnt/user/media:/data/files/Media \
  ghcr.io/tangentabacus/trove
```

A native server on Windows or macOS has no mounts, so setup can place the library in any directory. That choice, and any added later with `trove-server add-library <path>`, can only be made on the server itself. An admin key cannot point Trove at the rest of the machine.

`/data` must be on a local disk that supports file locking properly. On Unraid that means a pool path such as `/mnt/cache`, not `/mnt/user`. The files can be on anything.

## 2. The library is a device

The server holds two things: the **index** in SQLite, which orders all changes, and the **library** on disk. The library is kept in step with the index by the same engine that runs on a laptop ([protocol.md §7](protocol.md#7-the-client)), running inside the server as a built-in device called "Server disk".

- A change committed by a device is applied to the library, with the same checks that prevent overwriting an edit made there at the same moment.
- A change made directly on disk is scanned, committed under the same conflict rules, and sent to every device.

There is one set of sync rules and one implementation. Nothing about the server's disk is special except that it needs no network.

**Noticing direct changes.** The server uses the operating system's file events, and also compares sizes and times across each folder every hour. Some setups deliver no events: network mounts, Docker Desktop on Windows and Mac, and writes to an Unraid disk path that bypass the share. The server tests for events at start, and where there are none it compares every 10 minutes.

**Adopting an existing directory.** An administrator can turn any directory under `files/` into a synced folder. Nothing is copied or moved. Files are indexed in place and become available as they are hashed.

**A missing disk is not a deletion.** If `.trove/root` is absent, because the array is stopped or a mount failed, that folder stops and logs `folder.missing`. It resumes by itself.

**Permissions.** New files and directories take the group and mode of the directory they are created in. The container runs as whatever user Docker is told to use; the Unraid template uses Unraid's standard user. Anyone who can reach the files through the server's own shares bypasses Trove's roles.

## 3. Receiving a file

1. Blocks arrive in any order and are checked against their hashes, then written at their place in `staging/<content_hash>.part`. The `upload` table records which are done.
2. Blocks the folder already has are copied from there and not requested. The copy is instant on file systems that support it, such as Btrfs, XFS and recent ZFS.
3. When all blocks are present, the file is flushed to disk, and then the `staging/` directory, and any directory above it that was just created. Only then may a batch refer to it, so an acknowledged change is always durable.
4. The batch commits in SQLite.
5. The engine moves the staged file into place by renaming it. Until that happens, the content is served from staging.

A crash at any step is resolved by the ordinary apply step. A server disk with many small files behaves like any other disk with many small files.

Changing one block of a file rewrites the whole file on the server, because the old version is kept intact. That needs room for both. Unfinished uploads are removed 7 days after their last block.

## 4. Finding content

Contents are requested by hash. The server looks, within that folder, for a file in the library, in staging or in `versions/` that has it, checks that the file's size and time are as recorded, and verifies each block's hash before sending. If the file has just been changed by another program, the content is unavailable, a scan is triggered, and the device soon receives the newer state.

## 5. Old versions and trash

When a device replaces or deletes a file, the server moves the old one into `versions/`. It stays for `retention_days` (default 30), and can be restored through the browser or the API. Restoring makes a new version, so it can be undone the same way.

**When versions are made.** Every time new content arrives from a device, the browser or the API. There is no schedule to miss: whatever was current is kept.

**Thinning.** A file that is saved all day would fill the disk with full copies. Once an hour the server removes versions that have a newer one from the same period:

| Replaced | Kept |
|---|---|
| Within the last day | Every version |
| Within the last 7 days | The last of every hour |
| Longer ago, up to `retention_days` | The last of every day (UTC) |

Periods go by when a version was saved. The newest old version of a file always stays for the full `retention_days`, and with it the content of a deleted file. This logs `file.purged` with cause `thinned`.

**Numbers.** Versions are numbered from 1 by counting the contents in the `change` table, so nothing is stored for it, and files that were there before have numbers too. Renaming, moving and deleting do not count. A number is missing if its version was thinned out, was replaced directly on the disk, or became a conflict copy.

**Going back to a date.** `rewind_folder` puts a whole folder or one directory back to a time. The `change` table is never thinned, so names, places and contents at any time since the folder was added are known, and the bytes come from `versions/`. If the version of that very moment was thinned out, the newest older one that is kept is used and counted as `older`. What has none left is listed as not recoverable, and stays as it is. It is one transaction, it goes to all computers like any other change, and it can itself be undone. If a name is taken by a newer file, a conflict name is used.

When something else on the server overwrites or deletes a file directly, the old content is gone from the server before Trove sees it. The index records the change as `lost_at`, and any device holding a copy from before it moves that copy to its own `.trove/kept/` for the same period, instead of discarding it ([protocol.md §7.4](protocol.md#74-apply)). A snapshot feature of the server's file system is the full answer for people who edit heavily there.

**Space comes first.** If free space falls below `min_free_bytes` (default 10 GB, or 5% of a disk under 200 GB), versions replaced more than an hour ago are first thinned to one an hour, so that one file that is saved often does not push out the old versions of all the others. Then the oldest are purged early, which logs `file.purged` with cause `space`. If that is not enough, the server logs `server.disk_low` and refuses new uploads to that disk with `disk_full`. Everything else keeps working.

The `entry` row of a deleted file stays forever as a tombstone, so a device returning after a year deletes its copy instead of bringing the file back.

## 6. Verification

Every `scrub_interval_days` (default 30) the server reads each library file and checks it. If the hash is wrong and everything else, including the file system's change time, is as recorded, the disk has damaged the file. The ordinary scan applies the same test ([protocol.md §7.3](protocol.md#73-push)), so damage is never mistaken for an edit and sent to devices, whichever finds it first. The server logs `server.file_damaged`, stops serving that content, and asks devices for a good copy through `list_wanted_contents`. When one arrives it replaces the damaged file and logs `server.file_healed`.

## 7. Database

`journal_mode=WAL`, `synchronous=FULL`, `foreign_keys=ON`. All writes go through one writer task; reads use a pool. The server refuses to start if `meta.schema_version` is newer than it knows. If it is older, it takes a snapshot and migrates in one transaction.

## 8. Backup and restore

A snapshot of the database is written nightly, before migrations, and on `create_snapshot`. It uses `VACUUM INTO` a temporary file, which then replaces `backup/trove.db`.

**To back up**, copy `/data` and every directory that holds synced files outside it, with any tool, while the server runs. Those are directories mounted into it and, on a native server, libraries chosen in setup or with `add-library`. Include the hidden `.trove` directories, which hold old versions. Each snapshot also writes the full list of paths to `backup/paths.txt`, and the settings page shows it. The live `trove.db` may be unusable in the copy, and `backup/trove.db` is always sound.

**To restore**, put everything in place and run `trove-server restore`, which replaces `trove.db` with the snapshot. If a library is now at a different path, name it with `--library <path>`: folders are recognised by `.trove/root`, not by where they are. A folder that cannot be found is marked unavailable, and nothing in it is treated as deleted. The engine then compares the library with the older index and commits what differs. Devices notice that their cursors no longer match and reconcile ([protocol.md §8](protocol.md#8-reconcile)). Events since the snapshot are lost.

**If the database is lost entirely**, the files are not. Start fresh, adopt the directories, and pair devices again. Their files merge with what is there.

The directory contains the TLS private key, so protect the backup like the server.

## 9. Performance targets

Measured in Phase 1 on an ordinary home server from the last ten years. How Trove fits smaller and larger machines is in [platforms.md §1](platforms.md#any-hardware).

| Case | Target |
|---|---|
| One large file over a gigabit network | At least 100 MB/s |
| One large file over 10 gigabit, on a fast machine with NVMe | At least 1 GB/s |
| 100,000 files of 20 KiB to a hard disk | Under 10 minutes |
| Opening a directory of 10,000 files in the browser | Under 1 second |
| Hourly comparison of a library of one million files | Under 5 minutes, without slowing transfers |

Measured on 2026-12-29 on a rented 4-core virtual machine, with the client on the same machine, so without a network and with a fast disk:

| Case | 4 cores | 1 core, 512 MB |
|---|---|---|
| One large file, up and down | 714 and 1,035 MB/s | 542 and 781 MB/s |
| 100,000 files of 20 KiB | | 39 seconds |
| Directory of 10,000 files in Chromium | First rows after 0.13 s, all after 1 s | |
| Comparing 400,000 files | 10 seconds | 19 seconds |
| Most memory used, with 400,000 files | 243 MB | 141 MB |

Not measured yet: hard disks, 10 gigabit networks, machines with many cores, and a million files.
