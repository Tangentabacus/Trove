# Trove

Self-hosted file sync, written in Rust. The server is a Docker image, or a static Linux binary. The client is a native Windows app with on-demand files. Any other device can use the web app that the server serves.

- **Plain files on every disk.** The server stores each synced folder as an ordinary directory tree that other programs can read and write. There is no chunk store.
- **One sync engine.** The code that syncs a laptop also keeps the server's own disk in step with its index.
- **Content-addressed transfer.** Files travel in 4 MiB blocks, are verified with BLAKE3 at both ends, and resume after an interruption.
- **On-demand files** in File Explorer through the Windows Cloud Files API.
- **Access control.** Roles per folder, one super admin, optional codes from an authenticator app, and Windows computers tied to their TPM.
- **Recovery.** Version history, point-in-time restore, a hold on mass changes, periodic verification, and a nightly backup to a second place with optional encryption.
- **One API.** The web app, the client, scripts and AI agents use the same operations over REST or MCP.

Trove is new. Keep another backup of anything you cannot lose. [Limits](#limits-and-what-is-missing) lists what it does not do.

**Contents:** [Install](#install) · [Architecture](#architecture) · [Sync engine](#sync-engine) · [Windows app](#windows-app) · [Shared and managed computers](#shared-and-managed-computers) · [Server storage](#server-storage) · [Backup](#backup-and-restore) · [Keys and sharing](#keys-permissions-and-sharing) · [Security](#security) · [Remote access](#remote-access) · [Web app](#web-app) · [API and AI agents](#api-and-ai-agents) · [Monitoring](#monitoring) · [Configuration](#configuration) · [Hardware and performance](#hardware-and-performance) · [Limits](#limits-and-what-is-missing) · [Development](#development) · [Licence](#licence)

## Install

### 1. Install the server

You need Docker and a folder with enough room for your files. Put that folder in place of `/path/for/trove`:

```
docker run -d --name trove --restart unless-stopped -p 8443:8443 -v /path/for/trove:/data ghcr.io/tangentabacus/trove:latest
docker logs trove
```

1. The log shows a **setup code**.
2. Open `https://` followed by the address of the machine that runs Docker and `:8443`, for example `https://192.168.1.20:8443`. The browser warns about the certificate the first time, because the server made it itself. Accept it.
3. Enter the setup code and follow the steps. At the end you get two keys, each shown only once. **Your key** is you: you sign in with it, and you are an admin. The **key of the super admin** is only for running the server. Save it apart from your own, or print it and lock it away.

Your files are in `files` inside the folder you chose.

**To update**, download the new image, remove the container and run the first command again. Your files and settings stay in the folder.

```
docker pull ghcr.io/tangentabacus/trove:latest
docker rm -f trove
```

A server from before 0.7.0 has no super admin yet. Open **Users** on its page and set one up. Until then, its admins can do everything.

### 2. Install the Windows app

You need Windows 10 (version 1809 or later) or Windows 11. You do not need to be an administrator.

1. Download `Trove-Setup` from the [latest release](https://github.com/Tangentabacus/Trove/releases/latest) and run it. It is not signed yet, so Windows may say that it protected your PC. Choose **More info**, then **Run anyway**.
2. Trove asks for the address of your server, for example `192.168.1.20:8443`, and opens it in your browser. Sign in there with your key and press **Connect this computer**.
3. Back in Trove, tick the folders you want on this computer. Trove then offers to back up your Desktop, Documents and Pictures, or any other folder. Say **Not now** if you do not want that. What OneDrive, Nextcloud or a similar service looks after already is left alone. You can share one of each between all your computers: press **Change…** beside it and choose the same folder on the server.

Folders that are added on the server later appear on your computers by themselves.

Trove then runs in the background and starts by itself when you sign in. The icon next to the clock shows how it is doing.

**To update**, click **Update** when Trove tells you that there is a new version. Tick **Always automatically update Trove**, and it does this by itself from then on. **Settings** in the window has the same switch, and a few others. They are the same on all your computers, unless you turn that off. **To remove it**, use Windows' list of installed apps. Your files stay either way. Files that are online only leave the computer when you remove Trove, and stay on the server.

The app and the server do not need to have the same version. Update them in any order, whenever it suits you.

#### Unattended installation

Trove can be installed without anybody at the computer, for example with Microsoft Intune. Everyone who uses the computer then has the folders you chose, and nobody signs in to Trove.

1. On the server's page, open **Connect a computer** and press **Set up many computers**. Choose the folders. You get one line of text.
2. In Intune, add `Trove-Managed` from the [latest release](https://github.com/Tangentabacus/Trove/releases/latest) as a **Line-of-business app**. Paste the line under **Command-line arguments** and set **Ignore app version** to **Yes**.
3. Assign it as **Required** to a group of devices.

The computers then appear on the server's page. Folders that you add or remove there follow on all of them. Nobody can change Trove's settings on such a computer. [How it works](docs/client.md#13-computers-that-it-sets-up)

### 3. Away from home

Your computers can keep syncing from any other network, without changes to your router. Trove uses [Tailscale](https://tailscale.com) for this, which is free for personal use, and brings everything it needs.

1. Sign in to the server's page as the super admin, open **Settings**, press **Turn on** under **Away from home**, and sign in to Tailscale.
2. In Trove on each computer, press **Set up** when it offers this, and sign in with the same account.

Trove switches between home and away by itself. Your files stay encrypted between your computer and your server, and nothing is opened to the internet. [How it works](docs/away.md)

## Architecture

| Program | Language | Role |
|---|---|---|
| `trove-server` | Rust | HTTP server, index, library engine, web app, backup. One process, with SQLite built in |
| `trove-engine` | Rust | Headless client that does all syncing. Runs per user, or as a Windows service |
| `Trove.exe` | Rust, WebView2 | Window, tray icon, notifications, updates. Holds no sync logic |
| `trove-menu.dll` | Rust | Entry in the first right-click menu of Windows 11 |
| `trove-away` | Go | Tailscale node (`tsnet`), run as a child process of the server or engine while remote access is on |

The server's index in SQLite orders every change. Devices keep a base state (last agreed with the server) and a remote state (latest from the server), and reconcile both against the disk. The server's library is handled as one more device, so there is a single implementation of the sync rules.

Full specification: [protocol](docs/protocol.md), [storage](docs/storage.md), [client](docs/client.md), [keys and trust](docs/keys.md), [API](docs/api.md), [design decisions](docs/decisions.md).

## Sync engine

**Transfer**

- HTTP/2 over TLS 1.3, with a server-sent event stream for change hints. Devices also pull every 5 minutes, or every minute while the stream is down.
- Fixed 4 MiB blocks. A file's identity is `BLAKE3(size ‖ block hashes)`.
- An upload sends only blocks that the server does not already have in that folder. A download copies unchanged blocks from the previous local version, and requests the rest as byte ranges.
- Interrupted transfers resume from verified blocks. The server keeps a partial upload for 7 days.
- 8 parallel transfers. At least half of the slots stay available to files under 64 MiB while any are waiting. Small files are fetched in groups of up to 200 files or 16 MiB.
- No compression.

**Change detection**

- File system events, examined after 2 quiet seconds, or after 30 seconds if a path never goes quiet. A full rescan runs at start, after an event overflow and every hour.
- Size, mtime, change time and file ID decide whether a file has to be hashed again. Restoring an old mtime does not hide an edit.
- Renames and moves are recognised by file ID, or by matching content within one scan.

**Consistency**

- Changes are submitted as numbered batches of up to 1,000 operations. Each batch is one transaction and can be replayed safely: a repeat returns the stored response.
- Cursors detect a server that was restored from an older backup. Devices then reconcile by content and send what the server lacks.
- Deleted entries stay as tombstones, so a device that returns after a year does not bring old files back.
- A file is replaced only if it still matches what was last synced. The new one is staged on the same disk, flushed and renamed into place.
- If the marker `.trove/root` is missing, the folder stops. An unmounted disk is never read as a mass deletion.

**Conflicts**

- If two devices change the same file, the version with the later mtime keeps the name and the other becomes `name (conflict copy).ext`. Both are kept. Trove does not merge contents or lock files.
- An edit wins over a deletion: the file is restored with the new content.
- Names are compared after Unicode NFC normalisation and case folding, so `Readme` and `README` cannot both exist on one level.

**Isolation of failures**

- A file that is locked, unreadable or badly named is set aside, reported and retried after 1 minute, doubling to 1 hour. All other files continue.
- If the server rejects a batch repeatedly, the client splits it until the operation at fault is alone.

## Windows app

**On-demand files**

- Every file is visible as soon as the listing arrives and downloads when a program opens it. Data is passed on as blocks arrive, so a long video plays while it downloads.
- States are online only, on this computer, and always kept. File Explorer shows them in its Status column, with **Always keep on this device** and **Free up space** in the right-click menu.
- Folders are registered as cloud sync roots that permit automatic dehydration, which is what Storage Sense needs in order to free files.
- Trove also frees space itself. When free space falls below 10% of the disk or 20 GiB, whichever is smaller, it frees the least recently used files until 1.5 times that limit is free.
- Only files that the server has confirmed can be freed. Automatic freeing skips files under 64 KiB and files used in the last 10 minutes.
- **Free up space…** frees files not used for a month or a week, or all of them, and shows the gain first.
- On-demand files need NTFS. On other file systems every file is downloaded.

**Folders**

- Desktop, Documents, Downloads, Pictures, Music, Videos or any other folder, synced in place. Known folders are not redirected.
- A local folder can stand for any directory on the server, so different paths on different computers can share one directory.
- Subfolders can be left out per computer, at any depth. They are remembered by ID, so renaming one does not bring it back.
- Folders added on the server appear by themselves, online only.
- Trove refuses folders that it recognises as managed by another sync program, such as OneDrive, iCloud, Dropbox, Google Drive, Nextcloud, Syncthing or Synology Drive.
- On a new computer, Trove suggests once to back up Desktop, Documents and Pictures. It leaves out network drives and folders that another service looks after. If a program such as Google Drive or Backblaze may back up any folder, nothing is ticked in advance.

**File Explorer**

- Sidebar entry for each folder, and status icons.
- **Older versions** in the right-click menu lists the server's versions of a file, opens one as a read-only copy, or restores it. On Windows 11 it is under **Show more options**, and moving it to the first menu takes an administrator once.

**Operation**

- The engine starts at sign-in through Task Scheduler and is restarted within 5 minutes if it stops. The device token does not expire, and the engine renews its [TPM proof](#security) every hour without a prompt.
- The tray icon and window show one state (in step, syncing, needs attention, paused), and each problem comes with buttons that settle it.
- A weekly check-up compares the whole folder with the server and hashes every local file. It finds files that changed on disk without a write, and asks which copy to keep. It waits for 3 idle minutes and mains power, for at most another week.
- While files transfer on mains power, the computer is kept awake. Pause lasts an hour, until tomorrow, or until resumed.
- App settings are shared by all computers of a key. One switch lets a computer keep its own.
- Updates come from GitHub releases, checked every 6 hours. The manifest is signed with Ed25519 and contains the installer's SHA-256. The app refuses a wrong signature, a different file or an older version. If an installation fails, the previous version is put back.

## Shared and managed computers

- **Shared folders.** One copy in `C:\Trove\<folder>` or another chosen place serves every user of the computer. A Windows service syncs it from boot, with nobody signed in.
- **Least privilege.** The service runs as the virtual account `NT SERVICE\TroveShared`, which is not an administrator. It opens files relative to a directory handle and never follows links or junctions.
- **Permissions.** Local rights follow the key's role, read-write or read-only. Files moved in from a private folder get the shared permissions.
- **Freeing by age.** For computers that take in large files, such as camera footage, an administrator can have files become online only after a number of unused days, or shortly after the server has them.
- **Unattended installation.** `msiexec /i Trove-Managed-<version>.msi /qn LINK="trove://…"` installs the service and connects the computer. The link can register computers for one key and do nothing else. `root` and `free_after` in it set the location and the age.
- **Managed centrally.** Folders follow the key's access on the server, and the service updates itself.
- **Locked on the computer.** The service refuses every change to the setup of a managed computer, also from a local administrator: pausing, stopping or moving folders, another server or key, and the age for freeing. Syncing now, settling conflicts, restoring versions and freeing space stay possible. An administrator of Windows can still stop the service or delete its files.

## Server storage

- **Adopt existing directories.** Any directory mounted into the container can become a synced folder. It is indexed in place, without copying or moving.
- **Direct edits.** Changes made on the server's disk, for example through a network share or a media server, are committed under the same rules as any device's. They are found by file events and an hourly comparison, or a comparison every 10 minutes where no events arrive.
- **Durability.** SQLite in WAL mode with `synchronous=FULL`. A file is flushed before the change that refers to it commits, and a success response is sent only after that.
- **Versions.** Each time a device, the browser or the API replaces or deletes a file, the old content is kept in `.trove/versions` on the same disk. Every version is kept for a day, then one per hour up to 7 days, then one per day up to 30 days. The limit can be set from 1 to 3,650 days. The last version before an admin changed somebody else's file is not thinned out.
- **Point-in-time restore.** A folder or a directory can go back to an earlier date after a preview. The result is an ordinary change that reaches all devices and can be undone.
- **Mass-change hold.** The server counts what each computer does in each folder over an hour, and holds changes back until somebody answers:

  | Kind | Held from |
  |---|---|
  | Files whose contents no longer match their type, as ransomware leaves them | 50 files |
  | Changed files | 1,000 files |
  | Deleted files | 1,000 files, or 100 if that is more than half of the folder |

  Everything else goes on syncing. Undo restores what got through earlier, including recent renames.
- **Verification.** Every file is read and hashed every 30 days. A damaged file is withheld from sync and replaced by a verified copy from a connected computer that has one.
- **Free space.** Below 10 GB free, or 5% of a disk under 200 GB, old versions are purged first. If that is not enough, uploads to that disk are refused. Downloads, moves and deletions go on.

## Backup and restore

- **Targets:** a directory (another disk or a mounted share) or S3-compatible storage. S3 uses Signature V4 and multipart uploads, and HTTPS for storage on the internet.
- **Format:** ordinary files under their own names in `Files/`, replaced and deleted ones in `Older/<date>/` for 90 days, and the database and certificate in `Server/`.
- **Incremental.** Only changed content is copied. Renames are applied inside the backup.
- **Checked.** After a backup, Trove verifies the copied database and reads files back to compare their hashes. On a directory the whole backup is covered every 30 days. From S3 it reads up to 500 MB a week.
- **Encryption (optional).** File contents and names are encrypted with ChaCha20-Poly1305 in 64 KiB pieces. A random key is wrapped with Argon2id (64 MiB, 3 passes), so changing the password copies nothing again. File sizes, times and approximate path lengths stay visible. Without both the password and the server, nobody can open the backup.
- **Restore.** A new server can be built from the backup on its first page. Keys and connected computers keep working. `trove-server read-backup` lists and extracts files without a running server. It compares each file with the backup's own list, and puts any that do not match into `Doubtful/`.
- **Your own tools.** A consistent database snapshot is written every night with `VACUUM INTO`, and `backup/paths.txt` lists every directory that a full copy needs.

## Keys, permissions and sharing

There are no accounts and no passwords. A key identifies a person and carries their permissions. Each computer has its own token and can be revoked alone.

| Folder role | Allows |
|---|---|
| `viewer` | List, download, see versions and deleted files |
| `editor` | Also create, change, move, delete, restore, and go back to a date |
| `owner` | Also rename the folder, manage access, purge, and remove the folder |

| Server scope | Allows |
|---|---|
| `super` | The super admin alone, see below |
| `admin` | Manage users, computers, folders and settings, and read and change files in every folder |
| `audit.read` | Read-only view of all metadata and events, without file contents |
| `config.write` | Change settings |
| `folders.create` | Create folders |

- **Sharing.** A folder, a directory or a single file can be shared with another key on the server, with a role and with or without downloading. Shares of single items live in the web app, and whole folders sync to computers. Sharing without downloading limits the browser to viewing and does not stop screenshots.
- **Rolling.** A key's secret can be replaced without disconnecting its computers. The old one can stay valid for up to 7 days.
- **Lost keys.** A person asks for a new key on the sign-in page, and an admin approves it with a six-digit code that the person reads out. If the super admin's key or phone is lost, run `docker exec trove /trove-server recover-super-admin`.

**Super admin.** A server has exactly one. It has no files and no computers, and cannot be deleted. Only it can

- give or take the `admin` scope, and change or cut off another admin,
- choose the backup target, turn the backup off, or restore the server from it,
- turn remote access on or off, and decide who gets alerts,
- change the server's address, certificate names, trusted proxies, TPM policy and how long events are kept.

It signs in with its key and a code from an authenticator app, and gives a new code for each of these actions. Its session ends after 15 minutes without use, and after 12 hours in any case. Every sign-in sends an alert, if alerts are set up.

**Admins** are ordinary users with the `admin` scope. They keep their own folders and computers, and manage everything else. They can open and change every file without a role. Downloads and changes are logged, and a change made this way is marked as an admin's. A computer connected with an admin's key syncs only the folders on which that key has a role.

**Codes from a phone** (TOTP, RFC 6238) are required for the super admin and optional for everybody else. Trove then asks in a new browser and before risky steps, such as connecting a computer, changing keys or purging files. One code covers 10 minutes, and a browser is remembered for 90 days after the last sign-in. Syncing computers are never asked. There are 8 recovery codes. After 5 wrong codes the key has to wait 15 minutes, and longer each time after that.

**Users** have a name, a color, a group and a page with their folders, computers, shares and activity. Only people who can share something see the names of the others.

## Security

- **TLS 1.3 only.** The server creates an ECDSA P-256 key and a self-signed certificate, and renews the certificate under the same key. Your own certificate can replace it.
- **Pinning.** Clients pin the SHA-256 of the server's public key at pairing, or use normal validation for a publicly trusted certificate. If the identity changes, the client sends nothing.
- **Secrets.** Keys and tokens carry 160 random bits. The server stores only their BLAKE3 hash.
- **Security chip.** On Windows, the app creates an ECDSA P-256 key in the TPM 2.0 that cannot be exported. It signs a challenge from the server to get a session for an hour. Once the server knows the chip, a copied token is of no use on another computer. The setting `chip_check` is `on` (computers without a chip go on working), `required` or `off`. After a repair, the person connects again with their key, or an admin resets the chip. There is no attestation, and a stolen, unlocked computer works until it is cut off.
- **Pairing.** Computers connect through a one-time code that lasts 10 minutes. For an address that was typed by hand, the app opens the browser to sign in and sends no secret itself.
- **Browser sessions** end after 12 idle hours, and after 15 idle minutes for the super admin. The token is in `sessionStorage`. There are no cookies, and a strict Content Security Policy applies.
- **Rate limit.** After 10 failed attempts in a minute, further wrong credentials from that address have to wait a minute. An IPv6 `/64` counts as one address.
- **Files opened in the browser** are limited to types that are safe to show, with scripts blocked.
- **No telemetry.** The app contacts GitHub to look for updates. Remote access, alerts and S3 backup contact the services you choose.

Sync is encrypted in transit, not end to end: the server stores plain files, and whoever controls it can read them. Encryption at rest is up to the disk.

## Remote access

Trove embeds Tailscale as a userspace node on both sides. It needs no driver, administrator rights, port forwarding or separate Tailscale installation.

- Trove's own pinned TLS runs inside the Tailscale connection. Being in the network gives no access to files.
- The engine prefers the local address, and checks every 15 seconds for its return while it is away.
- `TROVE_AWAY_CONTROL` selects another coordination server, such as Headscale.
- Nothing is exposed to the public internet. Funnel is not used.

Details: [docs/away.md](docs/away.md).

## Web app

- Static HTML and JavaScript inside the server binary, with BLAKE3 compiled to WebAssembly. It loads nothing from other hosts.
- Browse, sort, search names, create directories, rename, move, delete, restore, and act on several items at once.
- Drag-and-drop upload of files and directories. Choosing the same file again resumes an interrupted upload.
- Opens pictures, video, audio, PDF and text. A directory, or up to 10,000 selected items, downloads as one streamed zip.
- Version history, deleted files, restore to a date, and answers to held changes.
- Administration of users, groups, folders, access, computers, backup, alerts, remote access, settings and the event log.

**For admins**, the page **All files** adds:

- All folders by owner, and a search across them by name, owner, kind, size and time.
- Who changed a file last, and who can open it.
- A preview of `docx`, `xlsx`, `pptx` and `zip` files, besides the types above. Office files are read in the browser and shown as text and tables. The preview runs no scripts, makes no links and loads nothing that a file refers to.
- A text editor for files up to 2 MB, which keeps their encoding and line endings. The text from before an edit stays as an older version.

## API and AI agents

- 96 operations, all declared in one registry that generates the OpenAPI document and the MCP tools. The web app uses the same operations.
- `GET /api/v1/openapi.json` returns the OpenAPI description, and `GET /ai-guide` a guide written for language models.
- `POST /mcp` is a Model Context Protocol endpoint (Streamable HTTP, stateless). It offers 59 of the operations as tools, limited to what the caller's key may do.
- Each operation is marked `read`, `low` or `high` danger, which becomes MCP annotations. These are hints for the agent. The key's permissions are the enforcement.
- `Idempotency-Key` makes changes safe to retry for 7 days.

```
curl --cacert cert.pem -H "Authorization: Bearer trv_…" https://nas.local:8443/api/v1/folders
```

`cert.pem` is in `tls/` in the data directory, and the name in the address must be one the certificate covers. A key whose owner turned on codes from a phone can only sign in to the web app, so give a program a key of its own. Reference: [docs/api.md](docs/api.md), [docs/ai-guide.md](docs/ai-guide.md).

## Monitoring

- **Event log.** An append-only record of who did what, from which device and address, and with what result. A change and its event commit in the same transaction. Events are kept forever by default and can be exported. [Event types](docs/events.md)
- **Problems.** The server looks every minute for missing disks, low space, damaged files, held changes, stopped or silent computers, and old, failed or damaged backups.
- **Live view.** Sampled every 5 seconds: who is connected and what they move, requests, answer times, processor, memory, disks, database and network. It keeps an hour in full and a day by the minute, and shows the traffic of each user for up to 31 days. If the server is at its limit, Trove names the likeliest cause, such as a slow disk, another program or too little memory. After 2 hours at the limit it becomes a problem. Figures that a container cannot see are left out. [Details](docs/live.md)
- **Alerts** go out by email (SMTP over TLS) or to a phone through [ntfy](https://ntfy.sh). Serious problems are repeated every 3 days, and a message follows when one is solved. Sign-ins of the super admin are reported too. Messages never name files. [Details](docs/alerts.md)
- **Client status.** Every computer reports its lag and issues per folder. One that has been silent for 3 days is listed as a problem.

## Configuration

Settings are in the web app. Only what has to be known before it runs is an environment variable:

| Variable | Purpose |
|---|---|
| `TROVE_DATA` | Data directory. `/data` in the image |
| `TROVE_LISTEN` | Listen address. Port 8443 by default |
| `TROVE_SETUP_CODE` | Sets the setup code in advance |
| `TROVE_PLAIN_HTTP` | `true` serves plain HTTP to a reverse proxy that provides TLS. Never use it without one |
| `TROVE_BACKUP` | A directory to offer as a backup target although it is not a disk of its own |
| `TROVE_BACKUP_PASSWORD` | Password for `read-backup` |
| `TROVE_AWAY_CONTROL`, `TROVE_AWAY_PROGRAM`, `TROVE_AWAY_LOG` | [Remote access](docs/away.md#6-settings-and-limits) |

| Server command | Does |
|---|---|
| `run` | Runs the server. This is the default |
| `recover-super-admin` | Gives the super admin a new key and asks for a new phone, also while the server runs |
| `add-library PATH` | Allows another directory to hold folders |
| `restore [--library PATH]` | Replaces the database with the latest snapshot |
| `read-backup [--from DIR] [--to DIR] [TEXT]` | Lists or extracts files from a backup |
| `healthcheck`, `version` | For containers and scripts |

`trove-engine` without arguments lists the client's commands, such as `status`, `health`, `sync`, `check`, `pause` and `free DAYS`.

The data directory must be on a local disk with proper file locking, not on a network share. The synced files can be on any mounted storage. [deploy/compose.yaml](deploy/compose.yaml) is a Compose file, and [deploy/trove.service](deploy/trove.service) a systemd unit for the static binary.

## Hardware and performance

| | |
|---|---|
| Server image | `linux/amd64` and `linux/arm64`, built `FROM scratch` |
| Server binaries | Static, for x86-64, ARM64 and 32-bit x86 with SSE2 |
| Smallest server tested | 1 core and 512 MB of memory |
| Client | Windows 10 version 1809 or later and Windows 11, x64 |

There are no performance settings. At start the server detects its cores, its memory or container limit, AES support and whether a disk spins, and sizes its caches, workers and parallel reads to match. Without AES hardware it prefers ChaCha20.

Measured on 2026-12-29 on a virtual machine with a fast disk and the client on the same machine, so without a network in between:

| Case | 4 cores | 1 core, 512 MB |
|---|---|---|
| One large file, upload / download | 714 / 1,035 MB/s | 542 / 781 MB/s |
| 100,000 files of 20 KiB | not measured | 39 s |
| Comparing 400,000 files with the index | 10 s | 19 s |
| Peak server memory with 400,000 files | 243 MB | 141 MB |

Hard disks, 10 Gbit/s networks and libraries of a million files have not been measured.

**Compatibility.** Server and app work together whichever is newer, from 0.3.0 on. Every change is tested against the oldest and the latest release, updating either side first. Going back to an app older than 0.7.0 is the exception: once a computer is tied to its TPM, the server refuses the older app until an admin resets the chip or turns `chip_check` off.

## Limits and what is missing

| Limit | Value |
|---|---|
| File size | 2 TiB |
| Name | 255 bytes of UTF-8 |
| Directory depth | 128 levels |

- **No desktop app for macOS or Linux** yet, and no mobile app. Use the web app there.
- **No bandwidth caps.**
- **No end-to-end encryption**, public links, WebDAV or server replication.
- **Editing in the browser** is for text files and admins only. Office files are shown and not changed, and the older `doc`, `xls` and `ppt` formats are not shown.
- **No passkeys** and no single sign-on. Browsers refuse passkeys on a server with a self-signed certificate.
- **Block reuse is per folder on the server**, and only from a file's previous version on the client. Inserting bytes near the start of a file shifts every later block, so most of the file is sent again.
- **Symbolic links are not synced**, and permissions and extended attributes stay on the computer where they were set.
- **Direct edits on the server's disk** leave no old version there, because the previous content is gone before Trove sees the change.
- **Shared folders for everyone on a computer** sync only on the server's own network, and as whole folders.
- **Subfolders** can be left out only after a folder has been added.
- **If the server gets a new address**, the client has to be told.
- **The Windows installer is not code-signed**, so SmartScreen warns about it.

The full list is in [docs/client.md](docs/client.md#10-what-is-there-so-far).

## Development

| Path | Contents |
|---|---|
| `crates/core` | Hashes, names, framing, protocol types |
| `crates/engine` | The sync engine, shared by client and server |
| `crates/server` | Server and web app |
| `crates/client`, `crates/app`, `crates/menu` | `trove-engine`, `Trove.exe`, `trove-menu.dll` |
| `crates/wasm` | Hashing for the browser |
| `away/` | `trove-away`, and a stand-in for Tailscale's service for tests |
| `deploy/` | Compose file, systemd unit, Windows installer, release scripts |

```
docker build -t trove .                   # the server image
cargo test                                # everything but the browser and access from afar, see docs/away.md
node crates/server/tests/browser.cjs      # the browser app; needs Playwright
deploy\windows\build.ps1                  # on Windows: the app and its installer; needs Go, the Windows SDK and Inno Setup 6
```

`crates/server/tests/convergence.rs` simulates several devices and the server's disk making random changes, with lost messages, stuck files and crashes. Each run must end with all disks equal and no content lost. `TROVE_SEEDS=5000` runs more seeds, and `TROVE_SEED=17` replays one.

CI also runs the server tests on 1 core with 512 MB, runs the server on emulated old processors, installs the app on Windows, drives the web app and its file previews in a browser, and checks dependencies and their licences.

The specification is in [docs/](docs/README.md). Where it and the code disagree, one of them is a bug.

## Licence

Trove is free for everyone, companies included. You may use it, change it and share it. You may not sell it, or a paid service that is mostly Trove.

The licence is [Apache 2.0 with the Commons Clause](LICENSE). That makes Trove source available, not open source in the usual sense. The [LICENSE](LICENSE) file is what counts.
