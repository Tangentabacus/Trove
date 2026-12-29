# Platforms

Trove should feel the same on a new Mac, a Windows laptop, a phone's browser and whatever server is in the cupboard. A platform counts as supported when it meets every row below without special instructions.

## 1. Servers

| Runs on | How |
|---|---|
| Unraid | Template in Community Applications |
| Synology, QNAP | Container Manager or Container Station |
| Any Linux, x86-64 or ARM | One `docker run`, or a static binary with a systemd unit |
| Windows, macOS | Docker Desktop, or the same server as a native program |

The server is one program with no other services to install. The library engine it contains already has to run on Windows and macOS as part of the client, so native servers there cost little more than a build. On those systems the native program is the better choice, because Docker Desktop does not pass on file events.

**First run**: start it, open `https://<server>:8443`, enter the setup code, name a folder. That is all.

**Behind a reverse proxy** or a tunnel that provides TLS, set `TROVE_PLAIN_HTTP=true` so the proxy can reach the server simply. Clients still refuse any address that is not `https`.

## 2. Computers

| | Windows 10 and 11 | macOS 13 and later | Linux |
|---|---|---|---|
| Processors | x64, ARM64 | Apple silicon, Intel | x86-64, ARM64 |
| Installer | `.exe`, for one user or everyone | `.dmg` | `.deb`, `.rpm`, AppImage |
| Personal engine | Task Scheduler | launchd agent | systemd user unit |
| Shared engine | Windows service | launchd daemon | systemd unit |
| Interface | Tray | Menu bar | Tray where the desktop has one, and a command line everywhere |

All three get the same features in the same release. Setup is: install, paste a pairing link or scan it, tick folders, done, in under five minutes with no terminal.

**macOS details.** The system asks the user before a program may read Desktop, Documents or Downloads. The app explains this first and shows which are still blocked. The grant is tied to the app's signature, so releases must be signed consistently or every update would ask again. A Mac with "Desktop & Documents Folders" in iCloud is treated like any other competing sync program ([client.md §5](client.md#5-desktop-documents-and-other-personal-folders)).

**Signing.** Unsigned programs run, with obstacles: Windows shows a SmartScreen warning, and macOS makes the user [approve the app in System Settings](https://support.apple.com/en-au/102445). That is fine for testing. A release anyone can install easily needs an Apple Developer account and a Windows signing certificate, which cost money and must be in the owner's name.

## 3. Browser

The page the server serves is both the admin dashboard and a complete file manager, so any device with a browser can use Trove with nothing installed. It must work in current Safari, Chrome, Edge and Firefox, and on a phone-sized screen.

| Can do | Through |
|---|---|
| Browse, search names, sort | `list_entries` |
| Open pictures, video, audio, PDFs and text in the browser's own viewer | `create_content_link` |
| Download a file, or a directory as a zip | `create_content_link` |
| Upload files or whole directories by dragging them in | `begin_uploads`, `upload_blocks`, `submit_ops` |
| Continue an interrupted upload after choosing the file again | `begin_uploads` |
| Create directories, rename, move, delete | `create_directory`, `move_entry`, `delete_entry` |
| Restore deleted files and old versions | `restore_entry` |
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
| 2 | Windows and macOS apps and the Linux client, together: personal and shared engines, subfolder choice, Desktop and Documents | Sync every computer |
| 3 | On-demand files on Windows and macOS | See everything and download on use |
| Candidate | Fault tests, then a week of unattended use on real machines | Replace Nextcloud |
| 4 | On-demand files on Linux, automatic updates and refinements | |

On-demand files come before the candidate by the owner's decision on 2026-12-29. Phase 2 is usable for syncing on its own while they are built.

The engine comes first because the server's library, the desktop clients and the convergence tests all depend on it.
