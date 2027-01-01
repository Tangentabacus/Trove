# Client

The client has one job: once set up, it keeps syncing without anyone thinking about it. The sync algorithm is in [protocol.md §7](protocol.md#7-the-client). This document covers what surrounds it.

## 1. Requirements

These come from failures of existing products and are as binding as the invariants.

1. **One bad file never holds up the rest.** A computer left alone for days with a thousand videos and three broken files ends up with everything but the three, and says which three.
2. **A shared computer just works.** Several people who sign in to one computer use one copy of a team folder, with no manual setup of public folders or permissions.
3. **It stays connected.** Pairing happens once. No password change, update, reboot, address change or long absence requires signing in again.
4. **A full disk is never the user's problem.** Files turn online only and come back by themselves as space and use require, working with Storage Sense on Windows.
5. **It never fails quietly.** If a device stops syncing, both the person and the administrator can see it.

## 2. Parts

| Part | Runs as | Does |
|---|---|---|
| **Engine** | A headless binary that needs only libc | All syncing |
| **Tray app** | The signed-in user | Setup, status, pause, recent events. Holds no sync logic |

Closing the tray app does not stop syncing. They talk over a connection that never leaves the computer. Its port and a secret are in a file only this user can read, and each side has to prove that it knows the secret.

The same engine runs in two ways, and one computer can use both:

| | **Personal** | **Shared** |
|---|---|---|
| For | One person's files, such as Desktop and Documents | Team folders on a computer several people use |
| Runs as | That user, from sign-in, and on while the screen is locked | A system service, from boot, with nobody signed in |
| Files live in | The user's own folders | One place all users can reach (§3) |
| Sees | Only that user's files | Only the shared location |
| Installing needs | Nothing special | A computer administrator, once |

Each engine is its own device on the server, with its own token and state. A team folder is stored and transferred once per computer, however many people use it.

They are separate so that no process has access to everyone's personal files ([D22](decisions.md#d22-two-ways-to-run-one-engine)). The cost is that personal folders do not sync between a reboot and the next sign-in.

## 3. Shared computers

On Windows so far. macOS and Linux follow with their clients.

**Setup.** When somebody adds a folder of the server, "For everyone who uses this computer" makes it one copy that all of them use. Windows asks for an administrator, once. That installs the service if it is not there yet, connects it, and prepares the folder. The other users have nothing to set up and need no Trove of their own: the folder is there, in File Explorer's sidebar too.

| | Default location |
|---|---|
| Windows | `C:\Trove\<folder>` |
| macOS | `/Users/Shared/Trove/<folder>` |
| Linux | `/srv/trove/<folder>` |

Another disk can be chosen, which suits large media libraries. A place that belongs to one user, to Windows or to programs is refused, and so is one that is reached through a link.

**Files on demand** work for every user (§7). A file that one of them opens is downloaded once and is then there for all, and Explorer shows its state to each of them.

**Who can use it.** Every local user. Their rights follow the key's role: `editor` gives read and write, and `viewer` gives read only. If the role changes, so do the permissions here.

**Permissions stay right.** Windows lets a file that was moved from a private folder keep its private permissions, and then nobody else could open it. The engine puts the location's permissions on every directory it lists and every file it reads there, so what somebody moves in is open to everybody within seconds.

**Two engines never share a location.** `.trove/root` records which device owns it, and an engine refuses a location that belongs to another, or that is inside or around another. If a folder is there for everyone already, the window shows that copy instead of offering another one.

**All users see status.** Whoever has the Trove app sees the shared folders in it, with their problems, and can settle conflicts, odd names and mass changes. They can do that to the files anyway. What changes the computer for everyone needs an administrator: adding, moving or stopping a folder. When the last one is stopped, the service removes itself. "Trove for everyone on this computer" in Windows' list of apps does the same.

**Clearing by itself.** For a computer that many people copy large files to, such as footage from body cameras, an administrator chooses for each folder how long unused files stay: until the disk is nearly full (the default), some days after they were last used, or only until the server has them. This is Trove's own, because Storage Sense runs for one signed-in user at a time and is off until that user turns it on, while the service runs with nobody signed in.

- A file is freed only under the rules of [§7](#7-choosing-what-is-on-this-computer): the server has it as it is here, nobody has it open, and it is not set to stay.
- Coming here, arriving on the server and being opened all count as use. "Only until the server has them" therefore means about 10 to 15 minutes later.
- Files are copied in at the speed of the local disk, and the upload follows at its own pace, also with nobody signed in. The disk has to hold what the network has not carried away yet.
- Files under 64 KB stay, because they give no space.

**Attribution.** The log shows the shared computer and its key, not which person changed a file, because the service cannot reliably tell. The service gets the same access as the key of whoever sets it up. To limit it to the team's folders, connect with a key that has only those, such as one labelled with the computer's name. Naming the person needs profiles (v2).

**On the server's network only.** The service has no way through Tailscale ([away.md](away.md)). Away from home, the folders for everyone wait while the user's own go on. The window says so, and syncing goes on by itself once the computer is back.

**Several people editing at once.** Different files never interfere. If two people change the same file before syncing, both versions are kept. Trove does not lock files.

### The service

| | |
|---|---|
| Name | `TroveShared`, from boot, restarted by Windows if it ends |
| Account | `NT SERVICE\TroveShared`, which Windows makes for it. It is not an administrator and sees no user's own files |
| Program | `C:\Program Files\Trove`. Only administrators and the service can change it |
| Settings, token, state, log | `data` in there, which other users cannot read |

It writes in a place that ordinary users control, which is a classic way to trick a privileged program. Therefore:

- **Few rights.** The account has one privilege beyond those of a user, to restore permissions. It is on only while the permissions of one item are changed, and never to read a file.
- **No other file under a false name.** Everything is opened relative to the folder's own handle, and links and junctions are never followed. A file that has a second name through a hard link may be a part of Windows, so its permissions are left alone, and it is reported if the service cannot read it.
- **The very same folder.** The service remembers which directory the administrator chose, by its number on the disk. If another one, or a link, is in its place, it stops and says that the folder is not where it was.
- **Closed workshop.** `.trove` in a shared folder is only for the service and administrators, and nobody else can rename or delete the folder itself.
- **Two doors.** Every user can read the file that leads to the engine's status. The file for everything else is closed ([control.rs](../crates/client/src/control.rs)). An administrator's process is started for one request at a time.

## 4. Staying connected

**The token does not expire.** A `sync` device has no session, refresh or sign-in. It ends only when someone revokes it ([keys.md §4](keys.md#4-lifecycle-of-a-device)).

**The token is a file**, readable only by the account that runs the engine, in its application data. Operating system credential stores are avoided on purpose: they can lock, prompt or lose their contents after a password reset. Whoever can read this file can already read the synced files. A copy of it is of no use on another computer where the security chip is checked: the engine then signs in with the chip, silently, every hour ([keys.md §10](keys.md#10-security-chips)). So far only on Windows.

**The operating system keeps the engine running.** It starts the engine at sign-in or boot, and restarts it if it stops: Task Scheduler and the service manager on Windows, launchd on macOS, systemd on Linux. The engine also exits, and so restarts, if its loop makes no progress for 10 minutes while work is ready.

**No refusal is final.**

| Problem | The engine |
|---|---|
| No network, server down, any unexpected error | Retries after 1 second, doubling to 1 minute, with jitter. Retries at once when the network changes or the computer wakes. `Retry-After` wins if present |
| `unauthorized` | Tells the user, and keeps trying every 5 minutes |
| `chip_wrong`: the security chip is another one, or was cleared | Asks to connect again with the key, and keeps trying, in case an admin resets it |
| Server identity changed | Tells the user, sends nothing, and checks every minute |
| Role removed or folder removed | Tells the user; resumes by itself if it is given back |
| On another network than the server | Reaches it through Tailscale, once that is set up ([away.md](away.md)) |
| Server address changed | Tries every address it has used, and looks on the local network for the server with the same pinned key |

It never deletes its token, state or local files because of an error.

**Connecting for the first time** starts in the app and needs nothing copied:

1. The app asks for the server's address and opens `https://…/#/connect/<name of the computer>` in the browser.
2. The user signs in there with their key, if they are not signed in yet, and presses **Connect this computer**.
3. The page makes a one-time link ([keys.md §7](keys.md#7-tls-and-trust)) and opens it, which hands it to the app.

The app uses a link without asking only if it is for the server that it has just sent the user to. Any web page can open a `trove://` link, so for any other the app shows the address and asks first. Pasting a link stays possible, for a browser on another computer.

**Adding another computer** needs no key and no administrator. "Connect another computer" in the app shows a link that works once, for 10 minutes, and gives the new computer the same access.

**Pairing again** is needed only after a revocation, or if the server lost the device in a restore, or if the security chip is another one. It takes a pairing link, keeps the folders and their state, and transfers nothing again.

**Sleep.** While transfers are waiting and the computer is on mains power, the engine asks it not to sleep. The screen can still turn off and lock. This can be switched off ([§12](#12-settings)).

**Pause** offers 1 hour, until tomorrow, or until resumed, with 1 hour as the default. Changes made meanwhile are found on resume.

**Bandwidth caps** are a local setting for each direction.

## 5. Desktop, Documents and other personal folders

The tray app offers Desktop, Documents, Pictures, Downloads, Music and Videos as checkboxes, and any other folder can be chosen. **By default they are the same on all of a person's computers**: the first computer creates server folders such as `Documents (Sam)`, and later computers using that key join them. Sit down at another of your computers and your files are there. "Keep separate for this computer" makes a folder of its own instead, named like `Desktop (sam-laptop)`, for anyone who only wants a backup. The key needs the `folders.create` scope, which its sync devices then have as well. On a server before 0.2.0 they do not, and the app asks for the key itself once.

**Suggested once, at the start.** After a computer is connected, the window first asks what of the server should be on it, if there is anything. Then it suggests to back up Desktop, Documents and Pictures, which are ticked, with the others and "Choose folders…" one click away. **Not now** ends it, and it does not come back. "Add folders" has the same choices later.

**It does not compete.** What another service looks after is not offered, and the window says who has it. If that is all three, it says that there is nothing to do.

| Trove sees | Then |
|---|---|
| A folder that OneDrive, iCloud, Dropbox, Nextcloud or another sync program has, by what Windows knows or by the files that such programs leave | It is left out of the suggestion |
| One of these directly inside the folder, such as `Documents\Nextcloud` | The same, because Trove would sync it too |
| A folder on a network drive | The same |
| A program that may back up any folder and leaves no sign in it, such as Google Drive or Backblaze | The folders are offered, but none is ticked, and the window names the program |

What Trove goes by can be left over from a program that is gone. So this only decides what is suggested. Under "Add folders", the row has a warning, and only what is certain is refused (below). Somebody who moves from Nextcloud uses the same directory (§8).

**Any folder can stand for one on the server.** "Change…" beside a folder of this computer shows the folders on the server, with everything inside them, and makes new ones. So the Desktop of a laptop, the Desktop of a PC and `D:\Stuff\Desk` on a third computer can all be `Home/Desktop`. Each computer decides for itself. The rules are in [protocol.md §7.7](protocol.md#77-one-directory-instead-of-the-folder).

- **It follows.** The directory is remembered by its ID, so it can be renamed or moved on the server.
- **Never twice.** If the folder around it is on the computer as well, the directory is left out there. It moves over once the server has everything in it. "Subfolders" says where it is.
- **Deleted on the server.** The files here stay as they are, and nothing is synced until somebody presses "Put it back" or "Stop syncing it". Someone's whole Desktop should not empty itself.
- **To choose another place,** stop syncing and add it again. Files that are online only then leave this computer, and stay where they were on the server.
- **Not for everyone.** Shared computers (§3) take only whole folders. Single files and directories that somebody else shared cannot be chosen.
- **Older versions of the app** say that such a folder is not where it was, and leave it alone.

For all of them:

- **In place.** Folders stay where the operating system put them. Trove never redirects or moves them, so pausing or uninstalling it leaves every file where it was.
- **Joining never deletes.** Connecting a folder with files to a server folder with files merges them. Files that differ are both kept.
- **Open files.** Files are opened in a way that does not block other programs. One that is locked is retried and reported (§1).
- **Other sync programs.** Two programs syncing one folder damage each other's work. The client refuses a folder managed by OneDrive, iCloud or similar, and explains how to turn that off first.
- **What is not kept.** Finder tags, custom icons and permissions stay on the computer where they were set.

## 6. Making trouble visible

| Where | Shows |
|---|---|
| Tray icon | A sign in the corner: a green check when everything is connected and in step, blue arrows while something moves, a yellow exclamation point when somebody is needed, and grey bars while paused. The button in the taskbar carries the same sign |
| Window | The same sign with a sentence, the files that are moving and how far they are, and each problem with buttons that settle it |
| Notification | A problem that needs somebody, once, with a button that opens the window at it |
| Server's web page | The same signs at the bottom of the menu, and problems of all computers in the overview |
| `list_devices`, `get_folder` | The same, for every device |
| `device.issue` event | Each new issue |
| `device.silent` event | A device not heard from for `silent_after_days` |
| `get_status` | Silent devices and open issues |

**One place decides.** The engine works out the state, the words and the buttons ([health.rs](../crates/client/src/health.rs)), and the icon, the window and the notifications only show them. So they cannot disagree. `trove-engine health` prints the same.

**Yellow means that somebody is needed.** What passes by itself is not shown as a problem: a connection that is gone for less than 20 seconds, or a file that has been in use for less than 10 minutes. A problem never holds up other files.

| Problem | Buttons |
|---|---|
| The server cannot be reached | Try again; Its address has changed, which accepts only the server with the same key |
| The same, and the server can be reached from afar | Set up access from here ([away.md](away.md)) |
| Tailscale wants somebody to sign in, now or within a week | Sign in; Turn it off here |
| This computer has no network | Open network settings; Try again |
| The server does not accept this computer, or another one answers | Connect again |
| A file was changed in two places | Keep this one, for either version; Keep both. The version that goes is in Deleted files on the server. Trove refuses while one of the two is still changing |
| Many files changed or deleted at once here ([protocol.md §6.5](protocol.md#65-mass-changes)) | Put the files back; Keep the changes, or Delete them everywhere |
| A name that cannot be used everywhere | Rename to the nearest name that can; Other name |
| The directory on the server that a folder here stands for was deleted (§5) | Put it back; Stop syncing it |
| The folder is not where it was | Find it; Download it again; Stop syncing it |
| The server is so much newer that it no longer understands this app | Update Trove |
| No access any more | Stop syncing it |
| A disk is full, here or on the server | Free up space, or Open the server |
| A file changed although no program saved it ([§14](#14-check-up)) | Get it from the server; Keep what is here |
| A folder here has the name of a subfolder that is left out | Rename it, which syncs it; Choose subfolders |
| In use for long, not readable, read only, links | Try again, Show in folder or Ignore, whichever can help |

"Ignore" keeps quiet about one file's problem until the user asks to see it again. Conflicts are found by their name (`conflict copy`) beside the original, so they show on every computer, survive a restart, and are gone everywhere once settled anywhere.

The engine calls `report_status` after each loop that did something, and at least hourly. "Up to date" appears only when nothing is waiting and there are no issues.

A silent device is the case that loses data: the person believes they are protected and they are not. That is why the server watches for it, and not only the client.

## 7. Choosing what is on this computer

**On-demand files** (on Windows; macOS comes in Phase 3). Every file is visible as soon as its folder's listing arrives, and downloads when something opens it. Each file is in one of three states, shown in Explorer and Finder:

| State | Takes disk space | Works offline |
|---|---|---|
| Online only | No | No |
| On this computer | Yes; may be freed when space is needed | Yes |
| Always keep | Yes; never freed | Yes |

- **Default.** Every folder is on demand where the system can do it, which on Windows means an NTFS disk. Elsewhere, every file is kept here. `"on_demand": false` for a folder in `config.json` turns it off. A folder that was synced before becomes on demand by itself, and its files stay where they are. New files arrive as online only. Everything starts as "on this computer" once opened or created there, Desktop and Documents included, so it can be freed when space is short. "Always keep" is the user's choice, for a file or a whole directory.
- **Freeing space.** Only files that match `base` and that the server has confirmed it holds may become online only. The user can ask for it at any time, and further down is when it is automatic. In File Explorer, "Free up space" is for one file or directory. In the window, **Free up space…** is for all folders at once: files that were not used for a month, for a week, or all of them, with the space that each choice gives. It leaves alone what is always kept, what was used in the last 10 minutes, files under 4 KB, and files that [§14](#14-check-up) found damaged.
- **An online-only file is not a missing file.** The scan reads its state and never its data, so scanning downloads nothing, and freeing space can never look like a deletion or an edit.
- **New versions.** When a file changes on the server, a file that is on this computer is downloaded again, and one that is online only stays online only.
- **Trove has to run.** Without it, or without a connection, online-only files are visible and cannot be opened. Pausing does not stop files from being opened.
- **Renaming the folder itself.** Windows does not let anybody rename or move an on-demand folder while Trove runs. What is in it can be renamed as usual.
- **An ordinary folder again.** When syncing stops, or Trove is removed, Windows takes away files that are online only. They stay on the server. The engine forgets the folder's state before that happens, and starts from nothing if it ever finds that Windows no longer knows the folder, so this can never look like a deletion.
- **When a download fails**, the program opening the file gets an ordinary error, and nothing else is affected. Files being opened go ahead of all other transfers.
- **Opening brings it back at once.** Reading starts as the first blocks arrive, so a long video plays while it downloads.
- **Old copies.** If content is lost on the server's disk ([storage.md §5](storage.md#5-old-versions-and-trash)), online-only files cannot help to recover it.

| | Through | Still to be proved |
|---|---|---|
| Windows | [Cloud Files API](https://learn.microsoft.com/windows/win32/cfapi/build-a-cloud-file-sync-engine) | That Storage Sense lists Trove and frees its files, on Windows 10 and 11: the test machines run Windows Server, which has no Storage Sense. |
| macOS | [File Provider](https://developer.apple.com/documentation/updates/fileprovider.md), which can also take over Desktop and Documents if the user agrees | Where shared folders can live, and signing: Apple requires provisioning for this kind of extension, so the Developer account is probably needed by then |
| Linux | FUSE, after the candidate | |

**File Explorer.** Windows shows the state of each file in the Status column, and adds "Always keep on this device" and "Free up space" to the right-click menu. Windows sometimes leaves the column out, for example in a window that was open when the folder was added. The engine looks at the Trove folders that Explorer shows, and adds the column where it is missing, once for each folder, so that removing it by hand lasts. Registering a folder also puts it into the sidebar, as "Trove - Files". Open and save windows show it as well, and so does every other file manager that shows Windows' own sidebar entries. Those that draw a list of their own need a favourite set by hand.

**Older versions** is in the right-click menu of every file in Trove's folders. It opens the window with the versions that the server keeps ([storage.md §5](storage.md#5-old-versions-and-trash)). **Open** fetches one and shows it as a read-only copy, and **Restore** makes it the current one, on all computers. What was current stays as an older version.

- **A change that is not on the server yet** would be lost, so Trove refuses to restore a file until it has arrived. New files that were never sent have no versions.
- **Not offered:** opening older versions in a folder for everyone on a shared computer (§3), because the service would have to hand the file over. Restoring them works, for those who may change the folder.
- **Copies** are in `%LOCALAPPDATA%\Trove\versions`, and go when another one is opened a day later.
- **The two menus of Windows 11.** Ordinary entries are only under "Show more options". The first menu takes entries of packages, and an unsigned package needs an administrator once. So the entry starts out under "Show more options", and the list of versions and the settings (§12) offer to move it. The package holds only names. Its library, `trove-menu.dll`, runs in a process of its own and only starts `Trove.exe`. With a signed package the question could go.
- **Where it is.** The entry is in `HKCU\Software\Classes\*\shell\Trove.Versions`. The window's program keeps the folders in it up to date.

**Storage Sense and automatic freeing.** Two mechanisms work together, because Storage Sense is off by default for most providers and works in days, while a disk can fill in an hour.

| | Storage Sense (Windows) | The engine (Windows and macOS) |
|---|---|---|
| Frees | Files not opened for the number of days set in Windows | The files unused for longest |
| When | On Windows' own schedule | As soon as free space drops below 10% of the disk or 20 GB, whichever is smaller, until free space is 1.5 times that limit |
| Leaves alone | "Always keep" files, and any file not marked in sync | The same |

- Trove registers each on-demand folder as a Windows cloud provider and sets [`AUTO_DEHYDRATION_ALLOWED`](https://learn.microsoft.com/windows/win32/api/cfapi/ns-cfapi-cf_sync_policies), which lets Windows itself free files. Trove should then have its own entry in the Storage Sense settings, next to OneDrive.
- With that permission Windows may free any file marked **in sync** without asking. The engine therefore sets that mark only after the server has the content safely on disk, and never on a file with an issue or an edit still waiting. This mark is the safety rule for the whole feature.
- **Work with Storage Sense** in Trove's settings turns both columns off together, so that files only leave the computer when somebody asks for it. Windows then loses its permission, and a full disk becomes a `disk_full` issue. The switch closes each on-demand folder and opens it again, which tells Windows.
- The settings page and **Free up space…** have a button that opens Storage Sense in Windows, where it can be run at once. Windows offers programs no documented way to run it. Trove does not change Windows settings itself.
- On macOS the system frees File Provider files by its own rules, and the engine asks it to when space is short.
- The engine leaves alone what was used in the last 10 minutes, and files under 64 KB.
- A download that would leave too little space first frees older files. If nothing can be freed, it becomes a `disk_full` issue and everything else continues.

**New folders come by themselves.** When a folder is added on the server, or somebody gives this person access to one, every connected computer of that person has it within seconds, in `Trove` in the user's own directory. If something with that name is there already, the new one goes beside it, as `Photos (2)`. Nothing is merged without being asked for. The files are online only, so even a huge folder takes hardly any space.

- **Only what is new.** What was on the server when the computer was connected is the user's choice in the first window, and what was stopped here stays away. Both are listed in the window as not on this computer, with a button to add them. For this, `known` in `config.json` remembers which folders the computer has heard of. A computer updated from 0.4.0 starts with everything that is there at that moment.
- **One try.** A folder that cannot be added is offered in the same list, and `engine.log` says why.
- **Not by themselves:** `Documents (Sam)` and the like on another computer of Sam's, because they belong into the Documents there, which are the user's to join (§5), and folders that are there for everyone already (§3).
- **For everyone.** A folder that came by itself has to be stopped before it can be added for everyone who uses the computer.
- **Where every file would be downloaded,** which is on every system but Windows so far, this is off until somebody turns it on (§12).

**Skipping subfolders** works on every system, with or without on-demand files. **Subfolders** beside a folder in the window lists what the server has in it, with sizes, and any subfolder can be unticked at any depth. It stays on the server and on other computers, and each file is removed from this disk only once the server has it as it is here. New subfolders on the server arrive as usual. The choice is `skip` in `config.json`, by the server's IDs, so that renaming a subfolder does not bring it back. The rules are in [protocol.md §7.6](protocol.md#76-skipped-subfolders).

## 8. Moving from Nextcloud

Nextcloud normally keeps each user's files as ordinary files in `<data directory>/<user>/files`, so nothing has to be exported.

1. **Server.** Back up. Stop Nextcloud. Mount that `files` directory at `/data/files/<name>` and adopt it. It is indexed in place.
2. **Computers.** Quit the Nextcloud client and stop it from starting. In Trove, connect the same local folder to the new server folder. Files that match are recognised and not transferred again; files that differ are both kept, which also rescues anything Nextcloud never uploaded.
3. **Check.** Each computer shows what it found: matched, only here, only on the server, and different.

This does not work if Nextcloud's server-side encryption was turned on, or if it stores files in object storage. Those must be downloaded through Nextcloud first. The person moving should not need to know which they have: before adopting a directory, Trove samples its files, and if they look encrypted by Nextcloud it stops and says so in plain words. Nextcloud's old versions, trash, shares, calendars and contacts do not move. Keep the Nextcloud backup until the week of unattended use has passed.

## 9. Tests for Phases 2 and 3

| Test | Passes when |
|---|---|
| The same folder on a Mac, a Windows laptop and a Linux server, with accented, upper and lower case names | All hold the same files; names one of them cannot store are listed as issues |
| A copy of a real Nextcloud library and a computer that was synced to it | Joins with no file lost and no matching file transferred again |
| Second computer added from the first | It has the same Desktop and Documents, with no key typed |
| 200 GB of video with one locked, one unreadable and one endlessly changing file, left alone | All the others arrive, and exactly three issues are listed |
| Three Windows users take turns on one computer with a team folder, creating and moving in files | Each can open every file, and the server sees one device |
| Windows password reset by an administrator; reboot; server address change; 60 days offline | Syncing resumes with no action beyond signing in to Windows |
| Engine killed repeatedly | It returns by itself each time |
| A Windows disk filled to the threshold by other programs | Space is freed without anyone acting, no file waiting to upload is touched, and freed files open normally |
| Storage Sense run by hand with a short limit | Unopened Trove files become online only; "always keep" files do not |
| Engine disabled | `device.silent` appears on time |

## 10. What is there so far

Version 0.7.0 has both engines for Windows, with the window, tray icon and installer, and on-demand files (§7).

| Part | How |
|---|---|
| Programs | `%LOCALAPPDATA%\Programs\Trove`: `Trove.exe` is the window and icon, `trove-engine.exe` does the syncing, `trove-away.exe` reaches the server from other networks, `trove-menu.dll` is the entry in the first right-click menu (§7) |
| Settings, state, log | `%LOCALAPPDATA%\Trove`. `engine.log` is the place to look when something is odd |
| Starting | A scheduled task for the user, at sign-in and every 5 minutes if it is not running. The tray icon starts it too |
| Command line | `trove-engine` without arguments lists what it can do |

Not there yet, and described above as if it were:

- Shared computers (§3) on macOS and Linux, and for one group of users only.
- Choosing subfolders before a folder is added for the first time (§7), or for a folder that everyone on a computer shares, "keep separate for this computer" (§5), bandwidth caps and finding a moved server on the network (§4).
- macOS and Linux. The engine runs on Linux, where the tests use it, but has no autostart there.
- A changed file takes over blocks only from its own previous version on that computer. A copy of a large file is downloaded as a whole.
- A signed installer ([platforms.md](platforms.md)).

## 11. Updates

Windows only so far. `Trove.exe` looks for a new release half a minute after it starts and then every 6 hours, or sooner after something went wrong. It downloads the installer first and asks afterwards, so that updating takes seconds:

> **There's a new version of Trove. Do you want to update?**
> ☐ Always automatically update Trove

| Choice | Then |
|---|---|
| **Update** | The installer shows its progress and asks nothing. Trove goes on syncing, and its window opens again if it was open |
| **Not now** | The question comes back after a week, or with the next version. The window has an **Update** button meanwhile |
| **Always** ticked | This and later updates install without a question, while the window is closed and no transfer is running, or after a day at most. The box is also in the settings, to change it later |

- **Nobody is interrupted** during a presentation, a game or a film on the whole screen. The question waits.
- **What is offered.** The latest release on GitHub that is not marked as a pre-release, once its `windows.update` file is there. The release workflow adds that file last.
- **What is trusted.** `windows.update` names the version, the installer and its SHA-256, and is signed with Ed25519. The app holds the public key. It refuses a wrong signature, a file that differs, and a version that is not newer. It checks the file again right before running it.
- **All programs or none.** The installer moves the old programs aside first, which works even while another program has them open, and puts them back if anything goes wrong.
- **Shared computers** (§3). The service follows the app: once somebody's app is newer than the service, it asks the service to update itself. That needs no administrator, because the service takes only a program that is signed in the same way. `windows.update` names that program too.
- **If it fails**, the installer starts the old version again, and Trove tries again the next day. `%LOCALAPPDATA%\Trove\update.log` has the reasons.
- **What GitHub learns.** An address that asks for the latest version. Nothing about the computer, the user or the server is sent.

**The key.** The private half is the repository secret `UPDATE_KEY`: an Ed25519 key as PKCS #8 in base64. The public half is `KEY` in `crates/client/src/update.rs`. Without the secret, a release is still published, but its workflow ends with an error and the app does not offer it.

## 12. Settings

**Settings** in the window has a switch for each of these, and nothing else. All but the last two are on until somebody turns them off.

**They are the same on all of a person's computers.** A change on one is on the others within seconds, or as soon as they are on again. The server keeps them with the key. If two computers change the same setting, the later change to reach the server counts. A setting that was changed before the server knew any goes to the others too, unless one of them was first.

| Switch | Off means |
|---|---|
| Same settings on all my computers | This computer keeps settings of its own, and its changes stay here. Turned on again, it takes the ones of the others |
| Work with Storage Sense | No file becomes online only unless somebody asks for it (§7) |
| Notify me when something needs my attention | No notifications. The icon and the window still show problems |
| Keep this computer awake while files are syncing | It sleeps when Windows says so, and transfers go on afterwards |
| Show new folders on this computer | Folders that are new on the server are only offered (§7) |
| Older versions in the first right-click menu | The entry is under "Show more options" (§7). Only on Windows 11, only for this computer, and off until somebody turns it on |
| Always automatically update Trove | Trove asks before it installs a new version (§11) |

**Away from home** is there too, once the server offers it. It is a sign-in and no switch ([away.md](away.md)).

Some things always belong to one computer: which folders and subfolders it syncs and where they are, pausing, signing in for away from home, and problems that somebody chose to ignore. The service for everyone who uses a computer (§3) takes no part.

The settings are in `config.json` under `settings`, and survive disconnecting from a server. Whether to update automatically is also in `update.json`, which the window's program goes by. Server 0.4.0 and older cannot keep settings, so each computer then has its own, and the first switch is not shown. A switch earns its place only if people would reasonably want both positions. That is why there is none for starting at sign-in: a computer that quietly stopped syncing is the failure this client exists to prevent (§1).

## 13. Computers that IT sets up

One package and one line set up a computer with nobody signed in and no question asked. Every folder of the key is then there for everyone who uses the computer (§3).

`msiexec /i Trove-Managed-<version>.msi /qn LINK="trove://…"`

The server's page makes the line, under **Connect a computer** and **Set up many computers**. It creates a key for these computers with the folders that were chosen, and a link that can only connect computers ([keys.md §4](keys.md#4-lifecycle-of-a-device)). The choices are in the link, so that there is one thing to paste:

| In the link | Means | Without it |
|---|---|---|
| `root` | Where the folders go. Each becomes a directory in there, such as `C:\Trove\Team` | `C:\Trove` |
| `free_after` | Days without use until files become online only | When the disk is nearly full (§3) |

- **The server may be out of reach.** The computer then remembers the link and connects itself as soon as it can. Once it is connected it forgets the link. A link that was ended, or that is damaged, makes the installation fail, and the reason is in the registry: `HKLM\SOFTWARE\Trove`, value `Problem`.
- **The server decides about folders.** A folder that the key gets later comes within seconds. Nobody can stop one on the computer. If the key loses a folder, the computer stops syncing it and keeps what is on it.
- **Nothing about it can be changed on the computer.** Every way to change the setup is closed, for administrators of the computer too: pausing, stopping or moving a folder, how long files stay, the server's address, another key, sharing further folders and removing Trove. The service refuses these itself, whatever program asks, and takes a new line from the package only. What stays open concerns files and undoes nothing: syncing now, checking, giving a file another name, settling two versions, restoring an older one, and freeing space. Whether many deleted files were meant to go is answered on the server's page. Explorer does not offer "Always keep on this device", which would hold on to files that should leave. The package takes a line only from the system or an administrator.
- **It stays quiet.** Trove's window, if somebody has it, shows these folders without buttons that would be refused, and notifies only about what the people at the computer can settle.
- **An administrator of the computer stays an administrator.** Somebody with these rights can stop any service or delete its files, and no program can prevent that. The lock is against changes in Trove. People who should not have such power must not be administrators.
- **Safe to run again.** Intune may install the package at any time. A connection that works is left alone, and an older package never replaces a newer program. A line with a new link connects the computer with that one.
- **It updates itself** like every service (§11), and looks for updates on its own because there may be no app to tell it.
- **Only the service comes with it**: no window and no icon next to the clock. Explorer shows the folders in the sidebar, under **Trove**, and the state of each file. Problems show on the server's page. Somebody who installs the ordinary app as well sees these folders in it.
- **Removing the package**, in Intune or with `msiexec /x`, removes the service and leaves the files that are on the computer. A list in `.trove` inside `root` remembers which directory belonged to which folder, so installing it again goes on with the same ones.
- **Disk images.** Install the package on each computer and not in an image that is copied. Copies would share one token, and the server would take them for one computer.

### Later: each person's own folders

Not built, and put off by the owner on 2026-12-31. Today the folders on such a computer are the same for everybody. The wish is that somebody signs in to any computer of the team and finds their own Trove folders there too, with nothing to type.

- **Who it is** comes from their Microsoft work account (Entra), as the owner chose. Windows has them signed in already, and Trove asks it for a token without a question. The name of the Windows user is not enough, because a computer could claim any name.
- **The server checks the token** against the keys that Microsoft publishes, and accepts only the organization and the app that an administrator entered. It then connects a device for this person on this computer, with a token of its own. Microsoft is needed only for that first time.
- **An administrator links people to keys** by their work address or a group, once. Somebody who is not linked gets nothing, and the shared folders work as before.
- **The app has to be there for everybody.** The package brings only the service so far. It would also need the window and icon for each user, installed once for the computer, and a way to update them without an administrator.
- **To find out first:** whether the silent sign-in works at the first sign-in to a new computer, what consent the organization has to give, and what happens to somebody's files on a computer that they used once. This needs a real Entra organization to test with.

## 14. Check-up

Syncing goes by sizes, times and what the server tells. A check-up trusts none of that ([checkup.rs](../crates/client/src/checkup.rs)). For each folder it

1. tries again everything that failed, and compares the whole folder as at the start,
2. asks the server for its complete list, and compares it with what this computer believes and with what it did about it,
3. reads every file that is on this computer, and compares its hash with the server's.

| Finds | Then |
|---|---|
| Something that this computer had wrong about the server | It is put right, by the same rules as any news from the server |
| A file whose content changed while its size and times did not | It is reported, and the user chooses: get it from the server, or keep what is here. The one that goes is kept for 30 days in `.trove/kept`, or is an old version on the server. Until then it is not sent anywhere, and neither Trove nor Windows frees its space |
| A file that is changing, on its way or in use | It is counted, and left to ordinary syncing |

- **When.** Once a week by itself, and with **Check now** in the window or **Check everything now** at the icon. By itself it works only while nobody has used the computer for 3 minutes, on mains power, with no transfer running, and at half speed. After a week of waiting for such a moment, it no longer waits for the user to be away. It goes on where it was after a restart.
- **Nothing is downloaded.** A file that is online only has no content here that could be wrong. It is counted.
- **Reading is not using.** The check-up leaves the time of last use as it was, because freeing space and Storage Sense go by it.
- **Syncing goes on meanwhile.** The check-up runs beside it and changes nothing itself. The folder's own loop looks again before it acts on what was found.

The window shows when the last one ended and what it found. `trove-engine check` starts one, and `trove-engine status` has the numbers under `check`.
