# Design decisions

Each entry gives the choice, the reason, and the priority it serves. **Departs** marks a difference from the original brief.

## Open questions

Each has a working default, already written into the spec. Silence means the default stands.

| # | Question | Default |
|---|---|---|
| Q1 | Should rolling a key also cut off its devices? See [D11](#d11-rolling-keeps-devices). | No, but one flag does it |
| Q2 | How long are deleted files and old versions kept? | 30 days, less if space runs low. Versions saved close together thin out earlier ([D36](#d36-versions-thin-out-with-age)) |
| Q4 | When to buy an Apple Developer account and a Windows certificate? See [platforms.md §2](platforms.md#2-computers). | Apple: probably for Phase 3, which needs it for on-demand files. Windows: before anyone but the owner installs it |

## Goals that were dropped

On 2026-12-29 the owner set the test: universal, scrappy, just works, and whatever conflicts with that goes.

| Goal in the brief | Why it went | Instead |
|---|---|---|
| Server stores files as deduplicated chunks | Nothing but Trove could open them. No Plex, no network share, no way out without an export | Ordinary files ([D1](#d1-ordinary-files-on-the-server)) |
| Identical files across folders stored once | Needs the chunk store | Two copies use two copies' space, as on any disk. File systems that deduplicate still can |
| Scheduled garbage collection | Nothing left to collect | Old versions expire |
| Optional per-folder end-to-end encryption (Phase 4) | An encrypted folder could not be opened in the browser, by other programs or by an agent | Disk encryption on the server |
| WebDAV (Phase 4) | The server's own file sharing already offers the same files, better | SMB or NFS on the same directory |
| macOS only from Phase 3 | A Mac is as important as a Windows laptop | Both in Phase 2 |
| Whole folders only, no subfolder choice (an earlier draft of this spec) | Laptops need part of a large library | [D19](#d19-subfolders-can-be-skipped) |

Still out of v1, and compatible with the test: mobile apps, public links, document editing, photo AI, generated previews, and replication between servers.

## Lessons from other products

Trove replaces a Nextcloud installation that needs constant attention.

| Product | What works | In Trove |
|---|---|---|
| OneDrive | [Files On-Demand](https://support.microsoft.com/en-us/onedrive/save-disk-space-with-onedrive-files-on-demand-for-windows): everything is visible at once and downloads on use | The same on Windows and macOS, before the release candidate, with Storage Sense support as a requirement ([client.md §7](client.md#7-choosing-what-is-on-this-computer)) |
| OneDrive | Desktop, Documents and Pictures [follow the person](https://learn.microsoft.com/sharepoint/redirect-known-folders) | The same on all of a person's computers by default, without moving the folders |
| OneDrive | [Silent sign-in](https://learn.microsoft.com/sharepoint/ideal-state-configuration) from the Windows account. It fails when that account does | Pair once, no account behind it, and add a computer from another |
| Synology Drive | Team folders are ordinary directories on the server | The same, and [unlike Synology](https://www.synology.com/dsm/7.4/software_spec/synology_drive) a mounted directory works too |
| Synology Drive | File locking for teams | Not planned. Both versions are kept |
| Synology Drive | One-way backup tasks, and filters by size or type | Not planned |
| Dropbox | [Rebuilt its engine](https://dropbox.tech/infrastructure/rewriting-the-heart-of-our-sync-engine) around stable IDs, atomic moves, strict invariants and seeded random tests | The same foundations, from the start |
| Nextcloud | What to avoid: the client [works out what changed](https://docs.nextcloud.com/desktop/3.9/architecture.html) by comparing a tag on each directory, and skips directories whose tag it has seen. In [one user's report](https://help.nextcloud.com/t/files-silently-remain-missing-after-http-423-download-failures-desktop-reports-all-synced-until-parent-etag-changes/252913), files that failed to download were then skipped for good while the client said "All synced" | A numbered list of changes, each entry tracked until it is really on disk, and "Up to date" shown only when nothing is outstanding |

## Sync and storage

### D1. Ordinary files on the server
**Departs** from the brief's chunk store. Each synced folder is a real directory, and any program may read or change it. Existing shares can be adopted without copying. If Trove or its database is lost, the files remain. The costs are accepted: no deduplication across files, a full copy for each old version, and no old version when another program overwrites a file in place. *Simple, durable.*

### D2. Entries have IDs and parents, not paths
**Departs** from "path → chunk list". An entry stores its parent and its name, and paths are computed. Renaming a directory of 100,000 files is then one change instead of 100,000. *Fast, simple.*

### D3. The change feed returns state, not history
A device asks for "entries whose `rev` is above my cursor" and gets each entry's current state once. First sync, catch-up and recovery are all the same request, and applying a page twice does nothing. The full history still exists in the `change` table and the event log. *Simple, durable.*

### D4. The server resolves every conflict
Commits are serialised by SQLite's single writer, so the server sees one order. It resolves a conflict inside the commit and the result reaches everyone as ordinary changes. Clients contain no conflict policy. *Simple, durable.*

### D5. "Last writer" means the later modification time
When two contents compete, the later `mtime` wins, capped at the server's clock. The alternative, "last to reach the server", would let a laptop that was offline for a month replace newer work with older. A wrong clock can pick the wrong winner, but the loser is still kept as a conflict copy, so nothing is lost. *Durable.*

### D6. An edit beats a delete
A delete is honoured only if the deleting device had seen the current content. Otherwise the file stays. Directories can be deleted only when empty, so a file someone else just added is never swept away. *Durable.*

### D7. The server's disk is a device
The same engine that keeps a laptop in step keeps the server's directory in step. Changes made there by other programs go through the same conflict rules as any other. This avoids a second set of rules, and means the engine is tested once and used everywhere. *Simple, durable.*

### D8. Blocks are for transfer only
Fixed 4 MiB blocks give parallel, checked, resumable transfer of any file, and turn a byte offset into a block number by division. "Which blocks do you still need?" is the resume mechanism, so **resume tokens are not needed**. Uploads reuse blocks from the same folder only, so a hash never reveals or grants access to a file in another folder. *Fast, simple, secure.*

### D9. One database, plus a nightly snapshot
**Refines** "backup = copy one data directory". Copying a live SQLite database can produce a corrupt copy ([SQLite: How To Corrupt](https://sqlite.org/howtocorrupt.html)). The server therefore writes a consistent snapshot inside the data directory every night, so copying the directory always captures a good one. The event log lives in the same database, because invariant 4 needs one transaction. *Simple, durable.*

## Identity and security

### D10. An admin sees everything
From the owner, 2026-12-29: the admin should be able to see all users, devices and files. This replaces an earlier rule that kept file contents from admins. That rule protected little, because an admin could always grant itself a role.

The `admin` scope lists, opens and downloads files in every folder, and downloads are logged. Since 2026-12-31 it changes them too ([D52](#d52-an-admin-works-with-all-files)). A computer connected with an admin key does not get this, so it neither syncs everybody's files nor gives them away when it is stolen.

Since 0.7.0, the few things that could lock out others or weaken the server are left to the super admin (D50).

An AI agent with an admin key can read and change every file as well. One that should not gets `audit.read`, which shows no file contents. *Simple.*

### D11. Rolling keeps devices
Rolling replaces a key's secret. Its devices hold their own tokens and keep syncing, so routine rolling costs nothing. If the key leaked, `revoke_devices: true` cuts all of them off as well, because an attacker may have registered one. The roll response lists the devices so an unfamiliar one stands out. *Simple, secure.*

### D12. Device tokens carry no scopes by default
A laptop paired with an admin key can sync files and cannot administer the server. Only a dashboard login gets the key's scopes, and it expires. The one exception is `folders.create`, so that a person can add their Documents from the computer without having the key at hand. All a stolen laptop gains is new, empty folders. *Secure.*

### D13. First-run setup needs a code
**Adds** to the brief. Until the first key exists, anyone on the network could claim a new server. The wizard asks for a code printed in the container log, or set in advance in the `docker run` line. *Secure.*

### D14. A few endpoints are public
**Departs** from "every endpoint authenticated". Health, setup, the OpenAPI document, `/ai-guide` and the dashboard's static files need no credential. They contain nothing specific to the server beyond its version and whether setup is done. *Simple.*

## AI integration

### D15. MCP endpoint
**Adds** to the brief; approved by the owner on 2026-12-29. The brief wants Hermes and Open WebUI to get tools "for free" from a manifest. In practice:

- Open WebUI imports an OpenAPI document directly, and [its docs](https://docs.openwebui.com/features/extensibility/mcp.md) prefer that route. Trove already serves one.
- Hermes connects to outside tools over MCP ([config reference](https://github.com/NousResearch/hermes-agent/blob/main/website/docs/reference/mcp-config-reference.md)). Its documentation describes no way to read a plain JSON manifest.

So the manifest uses the shape of an MCP tool list, and `POST /mcp` serves it and dispatches calls to the REST handlers. It adds a route and no capability. *Simple* for the user.

### D16. Danger levels are advice, and scopes are the lock
The server labels operations and does not ask for confirmation. Approval happens in the agent, so it is only as good as the agent's settings. For Hermes that means:

- An MCP server defaults to `trust: full`, which asks for nothing. `trust: untrusted` prompts for every tool not marked read-only.
- Its general approval modes cover shell commands, not MCP tools ([security docs](https://github.com/NousResearch/hermes-agent/blob/main/website/docs/user-guide/security.md)).
- An [open report](https://github.com/NousResearch/hermes-agent/issues/161356) says its tool include/exclude lists are not enforced for remote servers.

Give an agent an `audit.read` key first, and an `admin` key only once its approval prompts have been seen working. *Secure.*

## Clients

### D17. A headless engine and a tray app
**Refines** "one tiny tray client". Tauri uses the operating system's webview. Current Windows and macOS include one, while Linux needs WebKitGTK installed, which conflicts with "no dependencies beyond libc". More importantly, syncing must not depend on a window or a signed-in user. The engine is therefore a separate binary that needs only libc, and the tray app is a shell around it. It is still one installer. The 100 MB memory limit is measured with the tray's window closed. *Simple, durable.*

### D18. On-demand files on Windows need no driver
**Corrects** the brief's "Cloud Files MiniFilter (C)". The filter driver, `cldflt.sys`, ships with Windows 10 1709 and later. A sync engine is a [desktop app that calls the Cloud Files API](https://learn.microsoft.com/windows/win32/cfapi/build-a-cloud-file-sync-engine), which Rust can do directly. Phase 3 should need no C on Windows.

### D19. Subfolders can be skipped
A device can leave out any subfolder. This complicates the client a little. It is contained in one place: skipped entries look absent when applying, and leave the device's records, so they can never be mistaken for deletions. The simulated devices of the convergence test leave out and restore directories in half of all runs. *Fast* for people with small disks.

### D20. mDNS is best effort
Docker's default bridge network does not pass multicast, so discovery works only with host networking or the plain binary. Typing the address is the main path (D30), and a pairing link is the fallback. *Simple.*

### D21. Nothing waits for a stuck file
A single queue would be simpler, and is how one odd file blocks hundreds of gigabytes. Here each item succeeds or fails alone, transfers run beside the metadata loop, and the only waiting is for things that cannot exist without each other. When a stuck item occupies a name that another file needs, the other file is stored under a temporary conflict name, so even then its data gets through. *Fast, durable.*

### D22. Two ways to run one engine
**Departs** from the brief, which left shared computers to v2 profiles. A per-user client cannot serve a shared computer: each user's copy would download the library again, or several would fight over one copy. One system service for everything would need access to every user's private files. So team folders on shared computers use a service with one shared copy, and personal folders use a process running as that user. Both are the same binary. Only attribution to a named person still waits for profiles. *Simple, secure.*

### D23. Staying connected outranks tidiness
Device tokens never expire, are kept in a plain protected file, and survive every error. The brief's TOFU rule is relaxed in one case: a server that moves from its own certificate to a publicly trusted one for the same name is accepted. Expiring tokens would limit how long a stolen one is useful, but would also bring back the silent sign-outs this project exists to avoid. Revocation and `device.silent` cover the risk. *Simple, durable.*

### D24. A scope for creating folders
**Adds** `folders.create`. People need to sync their own Desktop and Documents without an administrator making folders for each one, and without holding an admin key. *Simple, secure.*

### D25. The browser is a full client
**Extends** the brief's admin dashboard. The same page manages files, because it is the one client that already runs on everything. "Previews" stay out in the sense of thumbnails and converters; opening a picture, video or PDF uses the browser's own viewer. It needs addresses that work without a header, so short-lived content links exist. They last an hour and are not public links. *Simple.*

### D26. Plain HTTP behind a proxy
**Departs** from "TLS 1.3 always". Many home servers already have a proxy or tunnel with a proper certificate, and making it trust a self-signed server behind it is a common way for setup to fail. One environment variable allows it, and clients still insist on `https`. *Simple.*

### D27. Native servers for Windows and macOS
Docker on those systems hides file events, which ordinary files on the server depend on. The engine already runs there as part of the client, so a native build is cheap. *Simple.*

### D28. Fit the machine, do not ask
From the owner, 2026-12-29: the same server for a 2004 PC and a 64-core workstation. Trove measures the machine and adapts, so there are no performance settings, and setup asks only about things that are a matter of preference: names, places, how long to keep old files. A 32-bit x86 build is included because the oldest machines need it. It costs a build target and a test run. *Simple, fast.*

### D29. Source available, free to use, not for sale
From the owner, 2026-12-29 and 2026-12-30: anyone may use Trove for free, for any purpose, and nobody may sell it. The repository is public since 2026-12-29.

**The licence** is Apache 2.0 with the [Commons Clause](https://commonsclause.com/) ([LICENSE](../LICENSE)). People and companies may use, change and share Trove. Nobody may sell it, or a paid service whose value comes mostly from it. Apache 2.0 alone would allow that. A licence for non-commercial use only would shut out a company that syncs its own files.

**The name for this is "source available"**, not "open source", because the [usual definition](https://opensource.org/osd) of open source does not allow a ban on selling. Descriptions of Trove keep to that.

| What | Where |
|---|---|
| Code, specification and issues | The GitHub repository |
| Server image | `ghcr.io/tangentabacus/trove`, public from the first release, so installing needs no sign-in |
| Programs for each platform, with checksums | GitHub Releases |
| Unraid template | Community Applications later. Until then, added by hand |

Nothing personal or secret goes into the code, the history, the image or the logs of a build. Dependencies must have licences that allow them to be part of a program under this licence: permissive ones, and no GPL or AGPL. Their texts come with every program in `THIRD-PARTY-LICENSES.txt`, which `deploy/licences.py` writes. *Simple, secure.*

### D30. Connecting starts in the app
From the owner, 2026-12-29: finding the link on the server's page was not obvious. The app now asks for the address, which people know, and the browser hands the link over by itself. The long keys stay, and nobody has to copy one from place to place. QR codes are gone, because nothing that runs Trove could scan them. *Simple, secure.*

### D31. Keys and computers on one page
Two lists hid how they belong together. Computers are now shown under the key they use, with a short explanation of why both exist. *Simple.*

### D32. Two ways back in
**Adds**, from the owner, 2026-12-29: an admin who can always get in, and a way for people to ask for a new key. The first is an emergency key, and below it the command line, which works as long as somebody controls the machine. Neither is a hidden account with a fixed password, which would be the first thing an intruder tries. The second needs one operation that anybody can call, so it can do nothing until an admin has heard the code from the person. *Simple, secure.*

### D33. The app updates itself, the server does not
From the owner, 2026-12-29: updating takes one click or none, and never a website. The Windows app looks for releases itself ([client.md §11](client.md#11-updates)).

**The installer does the work.** An update runs the same installer as a first installation, silently. There is no second way to replace programs that could fail differently.

**Signed with our own key.** The brief asks for signed updates, and a Windows certificate costs money. A key of our own is free and stricter: the app accepts this one key, and not whatever else Windows trusts. The key is a secret of the GitHub repository that only the release workflow uses. This stops a file that was changed anywhere between that workflow and the computer. It does not help if somebody takes over the GitHub account itself. If the key is lost, everyone has to install one version by hand.

**The server is left alone.** It runs as a Docker image, and a container cannot replace itself without control over Docker, which would give it the whole machine. What people use to run containers can update them. *Simple, secure.*

### D34. The app and the server need not match
From the owner, 2026-12-29: versions that differ a little must still work together. The app updates itself and the server does not (D33), so they differ most of the time. The rules are in [protocol.md §12](protocol.md#12-versions), and a test holds every change against the released versions.

**A server still refuses parameters it does not know.** Ignoring them looks friendlier, but a deletion that ignores "keep this" is worse than an error. The app asks for the server's version instead. *Simple, durable.*

### D35. Sharing single files and directories
**Adds**, from the owner, 2026-12-30: share a file or directory with another user, as full control, edit or read only, with or without downloading ([keys.md §2](keys.md#sharing-one-file-or-directory)).

**A share looks like a folder.** Every file operation and the page work with it as they are, and the limits are enforced in one place, where entries are looked up. Checking each path against a list of permissions in every operation would be easier to get wrong.

**Not on computers yet.** Syncing a part of a folder needs a change feed that turns moves across its edge into creations and deletions. The IDs leave room for it.

**People see each other's names.** To choose whom to share with, everybody with a key can list the names of the others. A server is for people who know each other. *Simple.*

### D36. Versions thin out with age
From the owner, 2026-12-30: see the versions of a file with date, time and number, restore any of them, and choose the frequency well.

**Every save counts, and age decides what stays.** A version every so many minutes would miss the save that mattered. Keeping each one for 30 days costs a full copy per save (D1), which a large file that is saved often turns into a full disk. So everything stays for a day, when mistakes are usually noticed, and less and less after that ([storage.md §5](storage.md#5-old-versions-and-trash)).

**No settings for it.** Only the number of days can be changed, as before. The cost: of several saves within an hour, only the last can be had after the first day. *Simple, durable.*

### D37. Alerts by email and ntfy
**Adds**, from the owner, 2026-12-30: the server tells people about serious problems while they are not looking ([alerts.md](alerts.md)).

**Problems are states, not events.** A list of what is wrong now, compared with what people were told, gives new problems, reminders and "solved" with the same few lines. The overview page shows the same list, so the two cannot disagree. Sending a message for each failed event would repeat itself and never say that something is over.

**ntfy for phones.** Trove has no phone app, and a push message needs one. ntfy is open source, free, needs no account, and can be self-hosted. Its weakness is that messages can be read by the service and by whoever knows the topic. So topics are random, and messages contain no file names.

**Email needs somebody's mail server.** One run by Trove would cost money and see everybody's problems, and mail sent straight from a home connection is refused almost everywhere. `lettre` is used instead of code of our own, because mail servers differ in many small ways.

### D38. How the shared service is kept in its place
Builds D22 for Windows ([client.md §3](client.md#3-shared-computers)).

**Its own account, not `SYSTEM`.** The service works in a folder that ordinary users control. If somebody finds a way to mislead it there, it can do little more than they could. The cost is one privilege, to restore permissions, which is on only while an item's permissions are changed.

**One set of permissions for the whole location.** Windows keeps private permissions on a file that is moved in, and then nobody else can open it. So Trove replaces them there. Whoever wants different rights for different people uses different folders. *Simple.*

**An administrator sets it up, everybody can look after it.** Adding or stopping a folder changes the computer for all. Settling a conflict only changes files that everybody can change anyway, and should not wait for an administrator.

**It updates itself, on request.** An app that is newer asks it to, and the service takes only a program with the release's signature. Otherwise every update would need an administrator, and shared computers would fall behind. *Secure, simple.*

### D39. A Tailscale of its own
**Adds**, from the owner, 2026-12-30: reach the server from anywhere, with a Tailscale that Trove sets up by itself ([away.md](away.md)).

**Built in on both sides.** Telling people to install Tailscale next to Trove is less work for us and more for them: another program, a container with extra rights on many servers, and an address to copy. Now it is one button and one sign-in for each machine.

**A second program, in Go.** Tailscale's library exists in Go. Its Rust version calls itself experimental and only talks through relays. A separate program costs 23 MB, keeps Go out of ours, and can fail without taking anything with it. An own way through routers, or a library such as iroh, would need no account, but would leave us to run or trust relays and to secure who may connect.

**The home address stays first**, because it is faster and does not depend on anybody's service.

**Not public.** Tailscale's Funnel would let people in without an account of their own, and everybody else to the sign-in page. *Simple, secure.*

### D40. A backup to a second place
**Adds**, asked for by the owner, 2026-12-30: a scheduled backup of the files to another disk, server or cloud storage, with a check that it restores ([storage.md §8](storage.md#8-backup-and-restore)). Before, Trove only wrote a snapshot of its database and left the rest to other tools, and many people would never have set one up.

**Ordinary files, not an archive.** Tools like restic and Borg save space and encrypt, but only they can read what they write. Here a disk pulled out of a dead server shows the files on any computer, in keeping with D1. The cost: a full copy for each kept version, and a backup that must be guarded like the server, unless it is encrypted (D42). *Simple, durable.*

**S3 for all clouds.** Amazon, Backblaze, Cloudflare, Wasabi and self-hosted servers speak it, so one small client reaches them all. It is our own code on top of `ureq`, because the official library would bring in a hundred more packages. Azure does not speak S3 and has to wait for the work on cloud servers. A server elsewhere is reached as a mounted share.

**Only places that were mounted for it.** The admin can choose among the disks that the server sees, and cannot type a path. So a stolen admin key cannot make Trove write anywhere on the machine.

**One way to restore.** A dead server and a dead disk are the same procedure, so the one that is needed in the worst hour is the one that is tested. For one file, copying it by hand is easier than any page we could make. *Simple.*

### D41. A mass change waits for an answer
**Adds**, from the owner, 2026-12-30: notice when unusually many files change or disappear at once, and put a folder back to a date and time.

**The server decides, per computer and folder.** It sees every change before the other computers do, keeps the old contents, and cannot be switched off by what runs on the computer. It works with older apps, because they already try again what is rejected. Only the suspicious kind of change of that one computer waits, so that one odd thing never holds up the rest.

**High limits, and one low one.** A question that comes up in ordinary work is soon answered without reading. So deleting or changing takes a thousand files, and files younger than an hour do not count. Files that stop being readable have no ordinary cause, so 50 are enough there. There is no setting. *Simple.*

**Undo by applying and reverting.** The computer hears "applied" and then gets the old contents as a normal change. Telling it to put files back by itself would need new code in every app, and what it had would be lost.

**Going back uses the change log.** Snapshots of the whole folder would need a schedule and a file system that has them. The log has every moment for free. The cost: how exact it is depends on which versions are kept (D36). *Durable.*

### D42. A backup can be encrypted
**Adds**, chosen by the owner, 2026-12-30: an option to encrypt the backup, mainly for cloud storage ([storage.md §8](storage.md#encryption)). The brief excludes end-to-end encryption, and that stays so for syncing. This is about a copy that lies with somebody else.

**Off at first.** Files that any program can open are the point of D40, and a lost password loses the whole backup. Whoever turns encryption on has to say that the password is saved.

**A format of our own, from standard parts.** The common tool for single encrypted files, age, does not hide names, and its library brings many packages. Ours is one short file of code on top of `ring`, which was there already, and `argon2`, which makes guessing passwords slow. The cost: only Trove opens it, so `read-backup` gets single files out without a running server. *Simple, secure.*

**Names that can be read back.** Hashes would be shorter, but then the list in `places.db` would be the only way to know what a file is. With encrypted names, every file still says what it is if that list is lost. *Durable.*

**A new place, not a conversion.** Encrypting what is there would leave a mix whenever it breaks off, and for a while no backup that is whole.

### D43. Whatever is mounted is offered
**Changes** "mount it at `/data/files/<name>`" as the only way to bring a share. It is easy to miss, and a share mounted at any other path was silently not there. In a container, everything that is mounted for files is now offered under **Add folders**, except Trove's own data and backups. An admin key still cannot reach the rest of the machine, because only somebody on the server can mount things. *Simple.*

**One field for each share, not `/mnt/user` in one.** The Unraid template has five empty fields. Mounting all shares at once would save a step, but then Trove could reach every share, its own data and that of other programs included. The fields are called Share 1 to 5, and Trove shows each share under its own name, which it reads from the list of mounts. *Secure, simple.*

**Never the same files twice.** Two folders over the same files, or one around the other, are refused even if they were mounted separately. So is a share that holds Trove's own data. *Durable.*

### D44. New folders and settings follow the person
**Adds**, asked for by the owner, 2026-12-31: a folder that is added on the server comes to the person's computers by itself, and the app's settings are the same on all of them ([client.md §7](client.md#7-choosing-what-is-on-this-computer), [§12](client.md#12-settings)).

**Only new folders, once.** The computer remembers which folders it has heard of. Without that, one that somebody stopped would come back, and an update would bring everything that was left out on purpose. *Simple.*

**Never into something that is there.** The first window may join a directory with a server folder because the user sees it. What happens by itself takes an empty place. *Durable.*

**Settings by name, without their meaning.** The server keeps a name with on or off for each key. A new switch in the app then needs no new server. Each change has a version, so that an answer that was overtaken cannot undo it. *Simple.*

**One switch to opt out.** A small laptop and a large desktop may want different settings for freeing space. One switch for the whole computer is easier to understand than one beside each setting. *Simple.*

### D45. A folder here can be a subfolder there
**Adds**, asked for by the owner, 2026-12-31: Desktop, Documents and any other folder of a computer can stand for any directory on the server, chosen on each computer ([client.md §5](client.md#5-desktop-documents-and-other-personal-folders)).

**Not a folder of its own on the server.** Making `Home/Desktop` a folder beside `Home` would need two owners for the same files. The device looks at a part of the folder instead, with the rules for skipped subfolders, so older servers work too. *Simple.*

**A loop for each place, not one with several disks.** Each place can be on another disk, and trouble in one is no trouble for the others. The cost is that each keeps the list of the whole folder. *Durable.*

**Nothing empties by itself.** Deleting files in the directory deletes them everywhere, as always. Deleting the directory itself is a question, because the user of another computer may not know that it is somebody's Desktop. *Durable.*

### D46. IT installs Trove with one line
**Adds**, asked for by the owner, 2026-12-31: a team that looks after many computers can install Trove with Intune, and it works without anybody who uses the computer ([client.md §13](client.md#13-computers-that-it-sets-up)).

**An MSI, and nothing in it but the program.** Intune takes an MSI as it is and has one field for arguments. The ordinary installer would have to be wrapped with a Microsoft tool, and needs rules to detect it. The package only starts the program once. Windows Installer owns no files, because it would put back old ones after an update. *Simple.*

**One link with the choices in it.** A file with settings or several arguments would be more to get wrong. The cost: other choices need a new line, except for folders, which follow the key. *Simple.*

**A code that can only connect computers.** The obvious thing, the key itself, would let anybody who reads the command sign in as that key. This one is easy to end, and ending it disturbs no computer. *Secure.*

**The computers have a key of their own.** They are then a group on the server's page, and changing its folders changes all of them. *Simple.*

**An unreachable server is no failure.** Computers are often set up elsewhere. An installation that fails there would be tried again for days. *Durable.*

### D47. Shared computers clear themselves
**Adds**, asked for by the owner, 2026-12-31: people empty their body cameras onto a shared computer, whoever is signed in, and Trove uploads the footage and frees the space over time ([client.md §3](client.md#3-shared-computers)).

**The service frees files, not Storage Sense.** Storage Sense belongs to one Windows user, needs that user to be signed in and is off at first, so what happens would depend on who uses the computer. The service is the same for all. Both may free files, under the same mark. *Simple.*

**A choice for each folder, off at first.** A media library that people work in all day and a drop place for footage want opposite things. *Simple.*

### D48. What IT deployed is locked
**Adds**, asked for by the owner, 2026-12-31: on a computer that IT set up, nobody at it changes how Trove works ([client.md §13](client.md#13-computers-that-it-sets-up)).

**Always, without a switch.** Whoever deploys to many computers wants them all alike, and a switch would be one more thing to get wrong. *Simple.*

**In the service, as a list of what is allowed.** Hidden buttons alone would stop nobody who runs a command. Whatever is added to Trove later is refused until somebody puts it on the list. *Secure.*

**For administrators of the computer too.** In many companies people administer their own laptop. They can still break Trove as they can break Windows, but not by a click in Trove. *Simple.*

**The user's own folders are the user's own.** Somebody who installs the ordinary app and connects with a key of their own decides about those. Whether people may install programs is for Windows' own policies. *Simple.*
### D49. Computers are tied to their security chip
**Adds**, asked for by the owner, 2026-12-31: once a key was given, the computer proves by itself that it is the right one, and if it cannot, Trove asks for the key again ([keys.md §10](keys.md#10-security-chips)).

**The key stays the only thing that people handle.** The chip works behind it, without a password, a prompt or an account. *Simple.*

**A session for an hour, not a signature on every request.** A chip needs up to a second for a signature. Client certificates in TLS would do the same, but not through a reverse proxy. *Fast.*

**Computers without a chip go on working.** The server has to be reachable from old hardware too, so refusing them is a setting. *Simple.*

**A chip can break, so there are two ways back**: the key, and an admin's reset. Neither moves a file. *Durable.*

**No attestation.** Proof that a key really is in a chip needs the certificates of every chip maker. It would only guard against people who have a valid key anyway. *Simple.*

### D50. One super admin, and admins who are people
**Adds**, asked for by the owner, 2026-12-31: a dedicated user that only runs the server and has no files, which can make any user an admin.

**What only the super admin can do is short**: who is an admin, and the few settings with which somebody could weaken the server or hide what they did ([keys.md §2](keys.md#the-super-admin)). Admins do everything else, so the super admin's key can stay locked away. Without that line, one stolen key of one admin could lock out everybody. *Secure.*

**It has no files and no computers**, so its key lies on no laptop, and nothing is lost if it changes hands. *Secure, simple.*

**It cannot be deleted, and there is exactly one.** Nobody has to think about who is left to help. It replaces the emergency key of D32. *Simple.*

**One command on the server brings it back, without questions.** Whoever can run it can also open the database. More steps would only stand in the way of the owner. It leaves a line in the log and sends an alert. *Simple.*

**An update changes nothing by itself.** A server from before goes on with its admins until one of them has saved the key of the super admin. *Durable.*

### D51. A second step that stays out of the way
**Adds**, asked for by the owner, 2026-12-31: a code from a phone, needed by the super admin and optional for everybody else, and not asked for in everyday use ([keys.md §11](keys.md#11-codes-from-a-phone)).

**Asked when something is new or does harm**: another browser, another computer, keys and settings. Opening files is neither. Computers that sync have their own proof (D49). *Simple, secure.*

**The super admin gives one code for each thing it does.** It does few, and each of them matters. A page left open is then worth little. *Secure.*

**Authenticator apps, not passkeys, texts or emails.** Browsers refuse passkeys for a server with a certificate of its own making, which most have here. Texts and emails need a service in between. *Simple.*

### D52. An admin works with all files
**Adds**, asked for by the owner, 2026-12-31: a fuller file explorer for admins that shows clearly whose files are whose, with a better preview and an editor that other users do not have.

**No role needed.** Before, an admin had to grant itself a role first. That was no protection, only an extra step, and it left admins as members of folders that are not theirs. Now the log and the versions say who it was: what an admin changes in a folder without a role to do so reads "Sam, as an admin, changed …" and has `as_admin` in its data, for everybody who uses the folder.

**People can go back to what they had.** The last version before an admin's change is not thinned out ([storage.md §5](storage.md#5-old-versions-and-trash)). Otherwise an admin who saves twice within an hour would push out the owner's own version after a day. *Durable.*

**Files are never trusted.** An admin's page can do everything, so a file made to attack it would be worth the effort. The preview shows what is in a file as text and never as markup, makes no links, loads nothing that a file names, and reads Office files itself, with limits on what they unpack to. Pictures, films, sound and PDFs go to the browser's own viewers, from addresses with a policy that forbids scripts. An SVG is shown as a picture, where scripts do not run. *Secure.*

**Text only.** The editor changes text files up to 2 MB and keeps their encoding and line ends. Word and Excel files are shown and not changed: writing them without losing what the page does not understand takes a whole office program. *Simple.*

### D53. The server says when it is the bottleneck

When syncing is slow, the question is whether the server, the network or a computer is the cause. Trove measures itself and the machine every five seconds, and gives the answer in a sentence ([live.md](live.md)).

- **No agent and no monitoring program.** Everything comes from files that Linux keeps anyway. One look takes well under a thousandth of a second of processor time per second, so a very old machine does not notice.
- **A minute counts, not a peak.** A full processor for some seconds is good use of it.
- **A cause is only named if it can be seen.** In a container the network port is not visible, so nothing is said about it.
- **Only two hours at the limit is a problem that people are told about.** A first upload of everything keeps any server busy, and that is no fault.

### D54. The first window suggests a backup
**Adds**, asked for by the owner, 2026-12-31: whoever sets up a computer is asked whether Trove should back up their important folders, and is led through it ([client.md §5](client.md#5-desktop-documents-and-other-personal-folders)).

**Syncing, and no second mechanism.** The copy is an ordinary folder on the server, with older versions and deleted files for 30 days. A separate kind of backup would need its own rules, screens and restore. *Simple.*

**Others go first.** A folder that another service looks after is not offered, not even with advice to turn that service off. If Trove cannot tell, it ticks nothing. *Durable.*

**Asked once.** A suggestion that comes back is a nuisance. *Simple.*

### D55. What is open to strangers is small
**Adds**, after the security audit asked for by the owner, 2026-12-31: limits for everybody who has not signed in, and a longer list of what only the super admin can do.

**Strangers get a share, and never the whole.** Connections, memory and time for requests without a sign-in are limited ([keys.md §8](keys.md#8-failed-attempts)). Computers that are signed in have none of these limits, so a large first upload is not held up. *Secure, fast.*

**Wrong keys slow down only wrong keys.** Keys are too long to guess, so the wait is there for the log and the processor. It must not stop a computer that has a valid token. *Durable.*

**Alerts and the server's address belong to the super admin.** Alerts tell about the super admin too, and new computers go to the address that the server names. An admin sees both, and can send a test message. *Secure.*

**Deleted for good means at once.** Whether old content can still be fetched is decided by what is listed now, and not by whether the disk has been cleaned up yet. *Simple.*

**Names of users are for those who can share.** The list of people is only needed to choose somebody to share with, so whoever can share nothing does not get it. *Secure.*

## What v1 does not sync

Symbolic links, permissions, ownership, extended attributes and alternate data streams. A replaced file keeps its local permissions. Skipped links are reported as issues.

## How the sync rules were checked

The commit rules (protocol §6), change feed (§5) and planning and apply steps (§7) were run as a throwaway Python model. Two or three simulated devices made random creates, edits, renames, moves and deletes, with lost requests, lost responses, slow transfers, old batches replayed late, and some files and names that could never sync. Each run had to pass two checks:

1. With the bad items still stuck, every other file had reached the server, and every device with nothing stuck matched it exactly.
2. Once the bad items were fixed, all devices converged and no content had been lost.

The final model passed all 4,160 random runs. Deliberately broken versions failed, including one where a single bad item held back its batch, so the test can detect those faults. Earlier runs exposed four real gaps, now covered in [protocol §7.3](protocol.md#73-push): merging a directory the device already holds elsewhere, the same when one is inside the other, a file held up by a stuck file's name, and a leftover reference to a deleted parent.

Skipped subfolders (§7.6) were then added, with devices skipping and restoring random directories. All 1,200 runs of that version ended with every device identical and nothing lost once the skips were removed.

The server's own disk was not modelled separately, because it follows the same rules as a device. What is special to it was not tested: other programs overwriting files before Trove sees them, and serving a file that has just changed.

The model did not cover crashes partway through an apply, restored backups, purging, viewers, splitting a failed batch, partial transfers or real file systems. The Phase 2 harness must.
