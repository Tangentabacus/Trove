# Platforms

Trove should feel the same on a new Mac, a Windows laptop, a phone's browser and whatever server is in the cupboard. A platform counts as supported when it meets every row below without special instructions.

## 1. Servers

| Runs on | How |
|---|---|
| Unraid | Template in Community Applications |
| Synology, QNAP | Container Manager or Container Station |
| Any Linux, x86-64 or ARM | One `docker run`, [a compose file](../deploy/compose.yaml), or a static binary with a systemd unit |
| Old 32-bit PCs | The static binary |
| Windows, macOS | Docker Desktop, or the same server as a native program |

The server is one program with no other services to install. The library engine it contains already has to run on Windows and macOS as part of the client, so native servers there cost little more than a build. On those systems the native program is the better choice, because Docker Desktop does not pass on file events.

### Any hardware

The same server runs on a reused office PC from 2004 and on a 64-core workstation or a top-end Mac. It looks at the machine when it starts and fits itself to it. **There are no performance settings**, because a setting would mean Trove had failed to work it out.

| | Smallest supported | Largest tested |
|---|---|---|
| Processor | One core, 64-bit x86 with no extensions, 32-bit x86 with SSE2, or ARMv8 | 64 cores or more, Apple M-series |
| Memory | 512 MB in the machine; the server stays under 200 MB | Uses more only while it speeds up work |
| Disk | One slow hard disk | Several NVMe disks |
| Network | 100 Mbit/s | 10 Gbit/s and above |

| Fits itself by | How |
|---|---|
| Processor | One hashing worker per core, leaving one free where there are several. Fast instructions such as AVX-512, NEON and AES are detected and used at run time. Without AES hardware, ChaCha20 encryption is preferred |
| Memory | Buffers and caches take a fixed share of what is available, including a container's limit, and shrink under pressure |
| Disk | The system says whether a disk spins. A hard disk gets one reader, because more make it slower. An SSD gets one per hashing worker. Where the system cannot tell, two |
| Load | Transfers and browsing come before background work. Scanning and verification slow down when anything else is waiting |

Builds are for `linux/amd64` and `linux/arm64` images, and native programs for Linux (x86-64, ARM64, 32-bit x86), Windows and macOS. All use the lowest common instruction set of their kind and nothing newer without checking. The 32-bit build has no Docker image, and needs an operating system that still supports the machine.

**What to expect.** Every feature works on the smallest machine, more slowly. There, encryption and hashing set the speed, not the network. On a large machine, the network or the disk must be the limit, and never Trove.

**Tests, before each release:** the full suite with one core and 512 MB of memory, on an emulated Pentium 4 without newer instructions, and a throughput test on a many-core machine that fails if speed stops growing with cores before it reaches the disk or network.

### Setup

The first visit to the server opens a wizard that asks only what it cannot decide itself. Everything is filled in with a sensible answer. A person who changes nothing presses Continue a few times and is done.

| Step | Asks | Already filled in |
|---|---|---|
| 1. Hello | The setup code | |
| 2. This server | Its name, and the address other computers will use | The machine's name, and the address in the browser |
| 3. Where files live | Which disk or directory | The best place found, with free space shown for each. Warns in plain words about a poor choice, such as a database on a network share |
| 4. First folder | A new folder, or an existing directory to use as it is | A new folder called "Files" |
| 5. Keeping old files | Days to keep deleted files and old versions, and space to leave free | 30 days; 10 GB, or 5% of a small disk |
| 6. Your key | Confirm it has been saved | The key and a download button |
| 7. The key of the super admin | Confirm it has been saved | The key and a download button. Connecting the first computer comes next |

- **A check runs first.** The wizard reports what it found: writable storage, free space, clock, memory, and whether file events work. Each problem comes with what to do about it. Only a problem that would lose data stops setup.
- **In a container**, Trove cannot reach a directory that was not mounted. The wizard lists what is mounted, and shows the exact setting to add for anything else, worded for Unraid, Synology or plain Docker as detected.
- **Everything can be changed later** in the same words on the settings page, except where the database lives.
- **Settings stay few.** A new one is added only if no default can be right for most people. The rest is decided by Trove.
- Scripts and agents can do the same through `check_setup` and `run_setup`.

**Behind a reverse proxy** or a tunnel that provides TLS, set `TROVE_PLAIN_HTTP=true` so the proxy can reach the server simply. Clients still refuse any address that is not `https`.

## 2. Computers

| | Windows 10 and 11 | macOS 13 and later | Linux |
|---|---|---|---|
| Processors | x64, ARM64 | Apple silicon, Intel | x86-64, ARM64 |
| Installer | `.exe`, for one user or everyone | `.dmg` | `.deb`, `.rpm`, AppImage |
| Personal engine | Task Scheduler | launchd agent | systemd user unit |
| Shared engine | Windows service | launchd daemon | systemd unit |
| Interface | Tray | Menu bar | Tray where the desktop has one, and a command line everywhere |

All three get the same features in the same release. Setup is: install, enter the server's address, press a button in the browser, tick folders, done, in under five minutes with no terminal.

**macOS details.** The system asks the user before a program may read Desktop, Documents or Downloads. The app explains this first and shows which are still blocked. The grant is tied to the app's signature, so releases must be signed consistently or every update would ask again. A Mac with "Desktop & Documents Folders" in iCloud is treated like any other competing sync program ([client.md §5](client.md#5-desktop-documents-and-other-personal-folders)).

**Signing.** Unsigned programs run, with obstacles: Windows shows a SmartScreen warning, and macOS makes the user [approve the app in System Settings](https://support.apple.com/en-au/102445). That is fine for testing. A release anyone can install easily needs an Apple Developer account and a Windows signing certificate, which cost money and must be in the owner's name.

## 3. Browser

The page the server serves is both the admin dashboard and a complete file manager, so any device with a browser can use Trove with nothing installed. It must work in current Safari, Chrome, Edge and Firefox, and on a phone-sized screen.

What takes longer than 0.4 seconds to appear shows a turning ring and “Loading…” in its place. What is quicker shows nothing, so that the page does not flicker.

| Can do | Through |
|---|---|
| Browse, search names, sort | `list_entries` |
| Admins only: everybody's files by owner, search across all folders, preview of Office, zip and other files, text editor | `find_files`, `upload_file` |
| Open pictures, video, audio, PDFs and text in the browser's own viewer | `create_content_link` |
| Download a file, or a directory or several things as one zip | `create_content_link` |
| Upload files or whole directories by dragging them in | `begin_uploads`, `upload_blocks`, `submit_ops` |
| Continue an interrupted upload after choosing the file again | `begin_uploads` |
| Create directories, rename, move, delete | `create_directory`, `move_entry`, `delete_entry` |
| Select several or all, then download, move, delete or restore them. What fails is named, and the others go on | the same, once for each |
| Restore deleted files and old versions | `restore_entry` |
| Restore a folder to a date | `preview_rewind`, `rewind_folder` |
| Answer what to do about a mass change | `list_holds`, `answer_hold` |
| See what happened to a file | `list_events` |

It is static HTML and JavaScript inside the server program, plus Trove's own hashing code compiled to WebAssembly. Nothing loads from the internet.

**Opening is safe.** A file from a folder could contain a hostile web page. Only pictures, video, audio, PDFs and plain text open in the browser, with scripts blocked and the type fixed. Everything else downloads.

**The certificate warning.** A server on a home network cannot get a publicly trusted certificate by itself, so the browser warns once. Using a proxy, a tunnel or your own certificate removes it. The desktop client never shows it, because it pins the server's key.

**Phones.** There is no mobile app. The browser covers viewing, downloading and uploading.

## 4. Everything else

| To use Trove from | Use |
|---|---|
| Media servers, editors, scanners, scripts on the server | The files, directly |
| Network shares (SMB, NFS) | The server's own sharing, on the same directory |
| A script or program elsewhere | The [API](api.md) |
| An AI agent | MCP, OpenAPI or `/ai-guide` ([ai-guide.md](ai-guide.md)) |

## 5. Build order

| Phase | Delivers | You can |
|---|---|---|
| 1 | The engine and the server: plain-file library, API, browser app, MCP, Docker image, Unraid template | Put it on a server, adopt an existing share, and use it from any browser |
| 2 (Windows: [begun](client.md#10-what-is-there-so-far)) | Windows and macOS apps and the Linux client, together: personal and shared engines, subfolder choice, Desktop and Documents | Sync every computer |
| 3 (Windows: done, except as [client.md §10](client.md#10-what-is-there-so-far) says) | On-demand files on Windows and macOS | See everything and download on use |
| Candidate | Fault tests, then a week of unattended use on real machines | Replace Nextcloud |
| 4 | On-demand files on Linux and refinements. Automatic updates came early on Windows, at the owner's request ([client.md §11](client.md#11-updates)) | |
| Later | Each person's own folders on any computer of a team, through their Microsoft work account ([client.md §13](client.md#later-each-persons-own-folders)) | Sign in to any computer and find your files |

On-demand files come before the candidate by the owner's decision on 2026-12-29. Phase 2 is usable for syncing on its own while they are built.

The engine comes first because the server's library, the desktop clients and the convergence tests all depend on it.
