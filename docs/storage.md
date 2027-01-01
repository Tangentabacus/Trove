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

One volume is enough. To keep large files elsewhere, or to sync a share you already have, mount it at `files/<name>`, or anywhere else in the container:

```
docker run -d --name trove -p 8443:8443 \
  -v /mnt/cache/appdata/trove:/data \
  -v /mnt/user/media:/data/files/Media \
  ghcr.io/tangentabacus/trove
```

A native server on Windows or macOS has no mounts, so setup can place the library in any directory. That choice, and any added later with `trove-server add-library <path>`, can only be made on the server itself. An admin key cannot point Trove at the rest of the machine.

`/data` must be on a local disk that supports file locking properly. On Unraid that means a pool path such as `/mnt/cache`, not `/mnt/user`. The files can be on anything.

All Unraid shares are one file system, but each reports its own size: that of the disks and pools it is on so far. So `get_status` lists each share by itself. The free space of the whole server cannot be seen from the container without mounting all of it, which Trove does not ask for. The size of the array can, from `/proc/mdstat`.

## 2. The library is a device

The server holds two things: the **index** in SQLite, which orders all changes, and the **library** on disk. The library is kept in step with the index by the same engine that runs on a laptop ([protocol.md §7](protocol.md#7-the-client)), running inside the server as a built-in device called "Server disk".

- A change committed by a device is applied to the library, with the same checks that prevent overwriting an edit made there at the same moment.
- A change made directly on disk is scanned, committed under the same conflict rules, and sent to every device.

There is one set of sync rules and one implementation. Nothing about the server's disk is special except that it needs no network.

**Noticing direct changes.** The server uses the operating system's file events, and also compares sizes and times across each folder every hour. Some setups deliver no events: network mounts, Docker Desktop on Windows and Mac, and writes to an Unraid disk path that bypass the share. The server tests for events at start, and where there are none it compares every 10 minutes.

**Adopting an existing directory.** An administrator can turn any directory under `files/`, or anything else that is mounted into the container, into a synced folder. The same files cannot be in two folders, even if they are mounted twice. Nothing is copied or moved. Files are indexed in place and become available as they are hashed.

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

Periods go by when a version was saved. The last version before an admin changed the file stays as well, if somebody else had made it, so that people can go back to what they had themselves. The newest old version of a file always stays for the full `retention_days`, and with it the content of a deleted file. This logs `file.purged` with cause `thinned`.

**Numbers.** Versions are numbered from 1 by counting the contents in the `change` table, so nothing is stored for it, and files that were there before have numbers too. Renaming, moving and deleting do not count. A number is missing if its version was thinned out, was replaced directly on the disk, or became a conflict copy.

**Going back to a date.** `rewind_folder` puts a whole folder or one directory back to a time. The `change` table is never thinned, so names, places and contents at any time since the folder was added are known, and the bytes come from `versions/`. If the version of that very moment was thinned out, the newest older one that is kept is used and counted as `older`. What has none left is listed as not recoverable, and stays as it is. It is one transaction, it goes to all computers like any other change, and it can itself be undone. If a name is taken by a newer file, a conflict name is used.

When something else on the server overwrites or deletes a file directly, the old content is gone from the server before Trove sees it. The index records the change as `lost_at`, and any device holding a copy from before it moves that copy to its own `.trove/kept/` for the same period, instead of discarding it ([protocol.md §7.4](protocol.md#74-apply)). A snapshot feature of the server's file system is the full answer for people who edit heavily there.

**Space comes first.** If free space falls below `min_free_bytes` (default 10 GB, or 5% of a disk under 200 GB), versions replaced more than an hour ago are first thinned to one an hour, so that one file that is saved often does not push out the old versions of all the others. Then the oldest are purged early, which logs `file.purged` with cause `space`. If that is not enough, the server logs `server.disk_low` and refuses new uploads to that disk with `disk_full`. Everything else keeps working.

The `entry` row of a deleted file stays forever as a tombstone, so a device returning after a year deletes its copy instead of bringing the file back.

## 6. Verification

Every `scrub_interval_days` (default 30) the server reads each library file and checks it. If the hash is wrong and everything else, including the file system's change time, is as recorded, the disk has damaged the file. The ordinary scan applies the same test ([protocol.md §7.3](protocol.md#73-push)), so damage is never mistaken for an edit and sent to devices, whichever finds it first. The server logs `server.file_damaged`, stops serving that content, and asks devices for a good copy through `list_wanted_contents`. When one arrives it replaces the damaged file and logs `server.file_healed`.

The app asks for that list whenever it connects, when the server sends `wanted`, and once an hour. It sends a file only if it is unchanged since it was in step, the user may change the folder, and all of it is on the computer. Each block is checked while it is sent, so a copy that is damaged too never counts as a good one. A file that is online only on every computer can come only from an old version, another file with the same content, or a backup.

## 7. Database

`journal_mode=WAL`, `synchronous=FULL`, `foreign_keys=ON`. All writes go through one writer task; reads use a pool. The server refuses to start if `meta.schema_version` is newer than it knows. If it is older, it takes a snapshot and migrates in one transaction.

## 8. Backup and restore

Retention and versions help against mistakes, but they live on the same disk as the files. So Trove can copy everything to a second place every night: another disk, a share on another server, or cloud storage that speaks S3. It is set up on the Backup page.

### What is in it

```
trove-backup/
  README.txt             what this is, in plain words
  backup.json            whose backup it is, and when it last finished; written last
  Files/<Folder>/…       every synced file under its own name, as of the last backup
  Older/<date>/…         files that were replaced or deleted, by the backup that moved them here
  Server/                trove.db, places.db (what is where), and the certificate in tls/
```

**Everything is an ordinary file**, unless the backup is [encrypted](#encryption). One lost file is copied back by hand, with no Trove around. The price: whoever can read the place can read every file, so it has to be as safe as the server. The Backup page says so. It also holds the server's certificate with its key, and the password of the mail account for alerts. Storage on the internet is only used over HTTPS.

Older versions that are only in `.trove` are not copied. The backup builds its own history in `Older`, kept for `keep_days` (90).

### Encryption

Off unless somebody turns it on, with a password of their own. It is meant for cloud storage, and for disks that can be stolen. An encrypted backup lies in `trove-backup-encrypted`, with the same directories.

Whoever can read the place then sees that it is a Trove backup, the name of the server, how many files there are, how large and how old they are, and about how long each path is. They do not see what is in the files, what files and directories are called, or anything about users, keys and settings.

- **The password opens a key, and the key opens the files.** The key is random. It lies in `backup.json`, encrypted with the password (Argon2id, 64 MiB, 3 passes), and in `backup-copy.json` in case the first is damaged. So a new password takes effect at once and copies nothing again. Somebody who knows the old password and kept an old `backup.json` can still open the backup, so after a leak start a new one in another place.
- **The server keeps the key** in `/data/backup-key`, because it needs it every night, and never the password. While the server lives, a forgotten password can be replaced. **Once the server is gone, a lost password means a lost backup.** Nobody can reset it.
- **Files** are encrypted with ChaCha20-Poly1305 in pieces of 64 KiB, each file with a key of its own. A file that was changed, cut off or put together from others does not open. One swapped for another is noticed because its hash is wrong, and none can take the place of the database. Whoever can write to the place can still delete the backup, put back an older state of it, or put an ordinary backup of their own beside it. So a restore never picks one by itself if there are two, and says when one is not encrypted.
- **Names** are encrypted as well, and the same path always gives the same name. So Trove finds, moves and compares files without reading them back, and nothing but the key is needed to list the backup.
- **Turning it on or off starts a new backup** beside the old one, which needs room for both. The old one stays until somebody deletes it, so there is always one that is finished. The Backup page reminds people of an open copy beside an encrypted one.

`trove-server read-backup [--from DIR] [--to DIR] [TEXT]` lists the files that have `TEXT` in their path, or copies them out, earlier ones in `Older` too. On the server it needs no password and also reads from the cloud. With `--from`, it opens a backup on a disk on any machine and asks for the password, or takes it from `TROVE_BACKUP_PASSWORD`. It also reads ordinary backups.

Each file that it copies is compared with the backup's own list, `places.db`. One that is not what the list says is damaged, or somebody put another in its place. It is not thrown away, because it may be all that is left: it goes to the directory `Doubtful`, and the command says so and fails. Files that the list does not know are copied and counted. Those are earlier ones that a version before 0.7 moved to `Older`, and what a backup that broke off had just sent.

### How it is made

- **When:** at night, and once started when the last one is more than 30 hours old, or on "Back up now". After a failure it tries again every hour. A change of place takes effect at once.
- **Only what changed** is copied, found by comparing the index with `backup/places.db`, a small database that says what the backup holds. A renamed or moved file is moved in the backup and not sent again.
- **At any moment the backup can be restored.** A file that has to go is moved to `Older` and never overwritten. Moves are written down in the backup before they are done, and the list of what is where arrives before the database that needs it. So a run that broke off can still be read.
- **A disk that is not there is never mistaken for an empty one.** Without `backup.json` with the right ID, nothing is written. Otherwise a copy would fill the directory that the disk is usually mounted on. A backup of another server is never touched.
- **A missing library is not a deletion.** The backup keeps what it has of a folder that is unavailable. A file that is damaged on the server, cannot be read or keeps changing also keeps its last good copy, and the page lists it.
- **When the place is full**, the oldest `Older` go first. If that is not enough, the backup fails with a problem that people are told about.

### How it is checked

A backup that was never read may not be one. After each run Trove fetches the copy of the database from the backup, opens it and checks it. Then it reads files back and compares their hashes, those not read for the longest first. On a disk or share that is enough each night to get through everything in `scrub_interval_days`. From the cloud, where reading costs money, it is up to 500 MB a week. A damaged file is copied again by the next backup, and people are told ([alerts.md](alerts.md)).

This checks the pieces and not a whole restore. The restore itself is run in the tests of each release, with files, versions, users and connected computers.

### Bringing it back

| What was lost | What to do |
|---|---|
| A file | Copy it out of `Files` or `Older`. From an encrypted backup, `read-backup` does it |
| The server | Install Trove on any machine, give it the backup and the password if it has one, and choose "Bring a server back" on its first page |
| A disk with folders on it | Put in a new one and choose "Bring everything back" on the Backup page |

The last two do the same. The database and the certificate come first, and the server starts again with them. Keys and connected computers work from then on. Then each folder whose `.trove/root` is missing is filled from the backup. Its files appear as they arrive, and the mark is written last, so a restore that breaks off goes on after the next start. Folders that are still there keep their files.

**Nothing is deleted from computers because the backup is older than they are.** The index forgets files that the backup did not have, and every device's cursor stops being valid. Devices then reconcile ([protocol.md §8](protocol.md#8-reconcile)) and send what the server lacks. The other side of it: a file deleted since the last backup comes back. Events since then are lost, and so are changes to keys and shares, so look through both after a restore.

**What was cut off stays cut off**, if the server's own database is still there: keys and computers that were revoked after the backup stay revoked, a key that got a new secret keeps the new one, and a link for many computers that was ended or replaced does not work again. The super admin keeps its key and its phone, and whoever lost the admin role since does not get it back. The one exception is an admin key, when no other would be left to sign in with. A new machine has only the backup to go by, so there a stolen computer that was cut off after the last backup has to be cut off again. The backup also cannot send files to a directory that the server was not using before.

**Access from other networks** ([away.md](away.md)) needs a new sign-in on a new machine, because that machine's pass to the private network is not in the backup.

**The old server must not run again** beside the new one. They have the same identity, and computers could not tell them apart.

### With a program of your own

A snapshot of the database is written nightly, before migrations, and on `create_snapshot`. It uses `VACUUM INTO` a temporary file, which then replaces `backup/trove.db`.

Copy `/data` and every directory that holds synced files outside it, with any tool, while the server runs. Those are directories mounted into it and, on a native server, libraries chosen in setup or with `add-library`. Include the hidden `.trove` directories, which hold old versions. Each snapshot also writes the full list of paths to `backup/paths.txt`, and the Backup page shows it. The live `trove.db` may be unusable in the copy, and `backup/trove.db` is always sound.

To restore, put everything in place and run `trove-server restore`, which replaces `trove.db` with the snapshot. If a library is now at a different path, name it with `--library <path>`: folders are recognised by `.trove/root`, not by where they are. A folder that cannot be found is marked unavailable, and nothing in it is treated as deleted. The engine then compares the library with the older index and commits what differs. Devices notice that their cursors no longer match and reconcile. Events since the snapshot are lost. Keys and computers that were cut off since then stay cut off, as above.

If the database is lost entirely, the files are not. Start fresh, adopt the directories, and pair devices again. Their files merge with what is there.

The directory contains the TLS private key, so protect the copy like the server.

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
