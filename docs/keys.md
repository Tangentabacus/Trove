# Keys, devices and trust

There are no accounts. A key is both the identity and the permission.

## 1. Secrets

| Prefix | What | Lifetime |
|---|---|---|
| `trv_` | Key secret | Until rolled or revoked |
| `trd_` | Device token | Until revoked; browser tokens expire after 12 idle hours |
| `trh_` | Handoff code, to add a browser or a computer | One use; 60 seconds for a browser, 10 minutes for a computer |
| `tre_` | Code that sets up many computers with one key (§4) | Until ended or replaced |
| `trs_` | What a computer gets for proving itself with its security chip (§10) | 1 hour |
| `trq_` | Token of a request for a new key; it collects the key once an admin has approved | 7 days |
| `trb_` | Says that a browser has given a code from a phone (§11). Opens nothing by itself | 90 days after the last sign-in |
| `trl_` | Content link code, for one file or directory | 1 hour |

All have the same form: the prefix, 32 characters of secret, and 4 of checksum.

- **Secret**: 20 bytes from the operating system's random source (160 bits), encoded big-endian with the alphabet `0123456789abcdefghjkmnpqrstvwxyz`.
- **Checksum**: the first 20 bits of `BLAKE3(prefix ‖ secret characters)`, in the same alphabet. It catches typing errors before anything is sent.
- **Input**: ignore case, spaces and hyphens. The alphabet has no `i`, `l`, `o` or `u`; read `i` and `l` as `1`, and `o` as `0`.

The server stores only `BLAKE3(full canonical string)` and looks secrets up by that hash. A slow password hash would add nothing, because 160 random bits cannot be guessed. A secret is returned once, by the call that creates it, and never appears in a log, event or error.

Test vectors:

| Random bytes | Result | Stored hash |
|---|---|---|
| `00 01 02 … 13` | `trv_000g40r40m30e209185gr38e1w8124gk8rr8` | `0d45cf1ed969487eb207fe479b7a0e9224ea65e0a9a71e40ff3970f3b56e1d58` |
| `ff` × 20 | `trd_zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzat0z` | `2cbeefc33060472614db7775ea2ada21df88aaefbd90084cbde54de29f89a4f6` |

## 2. What a key may do

Two independent parts.

**Roles**, one per folder:

| | viewer | editor | owner |
|---|---|---|---|
| List, download, see versions and trash | ✓ | ✓ | ✓ |
| Create, change, move, delete, restore, go back to a date | | ✓ | ✓ |
| Rename the folder, manage who has access, purge, delete the folder | | | ✓ |

**Scopes**, server-wide:

| Scope | Allows |
|---|---|
| `super` | The super admin alone, together with `admin` |
| `admin` | Keys, devices, folders, access and settings, and every file in every folder. Includes the ones below |
| `audit.read` | Read-only view of the whole server: every event, key, device, folder and setting. No file contents, no secrets |
| `config.write` | Change settings |
| `folders.create` | Create folders, which the key then owns. For people who sync their own Desktop and Documents. Their sync devices can do so too |

Any key can always see itself, its own devices and its own events. An admin can open and change every file, without a role. Downloads are logged, and so is every change, with the remark that it was made as an admin ([D52](decisions.md#d52-an-admin-works-with-all-files)). `get_self` and `list_folders` show only roles that were granted. Computers connected with an admin key sync only the folders that key has a role on.

Permissions are checked on every request against current data, so changes take effect at once.

### The super admin

Every server has exactly one super admin. It is a key with the scope `super`, which only setup, `create_super_admin` and the command on the server can make. It runs the server and is nobody's own key:

- It has no folders, and nobody can give it one. No computer can be connected with it, and it cannot get a link for many computers. A folder that it creates belongs to whoever it names as the owner.
- It cannot be revoked, and its scopes cannot change.
- Its key opens nothing by itself. It signs in on the web page, together with a code from a phone (§11).
- A page that it is signed in to ends after 15 minutes without use, and after 12 hours in any case. What a page asks for by itself is no use.
- Each sign-in, each failed attempt and each new key from the command line goes out as an alert.

An **admin** is a person: any key can have the scope `admin` beside its own folders and computers. Admins see and manage all users, computers, folders and files. Only the super admin can:

| What | Operations |
|---|---|
| Give or take the scope `admin` | `create_key` and `update_key` with `scopes` |
| Change, reset or cut off another admin | `update_key`, `roll_key`, `revoke_key`, `create_deploy_link`, `remove_deploy_link`, `approve_key_request`, `remove_code`, and `update_device`, `revoke_device` and `reset_chip` for their computers |
| Change what protects the server | `update_config` with `chip_check`, `trusted_proxies`, `tls_names`, `address` or `event_retention_days` |
| Decide who hears of problems | `update_alerts` |
| Decide where the backup goes, turn it off, or bring the server back from it | `set_backup`, `remove_backup`, `restore_backup` |
| Open the server to other networks | `update_away` |

So a stolen key of an admin cannot lock anybody else out for good, lead the backup or new computers elsewhere, silence the alerts, or erase the traces. Colors and groups are only for looks, so every admin can change them for everybody. One function decides this for every request before it runs, whatever way it came in (`only` in `crates/server/src/superadmin.rs`).

**Servers from before 0.7.0** have no super admin at first, and everything goes on as it was: their admins may do all of the above. The dashboard offers to make a super admin. It shows the key first, and puts it in force only when the person says that they saved it. All admins stay admins with their files and computers.

A restore keeps the super admin, its key and its phone as they are now, and nobody who lost the scope `admin` gets it back that way.

### Sharing one file or directory

An owner of a folder, or an admin, can share one file or directory in it with another key. A share has a role and says whether downloading is allowed.

| | viewer | editor | owner |
|---|---|---|---|
| Open files, see older versions and trash | ✓ | ✓ | ✓ |
| Create, change, move, delete and restore what is inside | | ✓ | ✓ |
| Delete a file that was shared by itself, purge, share it with others | | | ✓ |

To its recipient, a share is a small folder with an ID of its own, `shr_…`, which the file operations accept as `folder_id`. The shared item is its top level. Nothing in it can be named that lies outside, and nothing says what it lies in. Operations have to be on a list to work with shares, so a new one is refused until somebody has thought about it.

- **It belongs to the item.** It follows when the item is moved within its folder, does nothing while the item is deleted, and works again when it is restored.
- **It adds up.** Whoever has a role on the folder keeps it. Several shares that reach one file are separate ways in, each with its own limits.
- **Nobody hands on more than they have.** An owner without downloading can share only without it, and cannot move files to where they could download them.
- **It lives in the browser.** Computers sync whole folders. To have something on a computer, share the whole folder.

**Without downloading**, the server gives out only what a browser shows itself: pictures, films, sound, text and PDF. It gives no other files, no zip and no sync. This keeps honest people from making copies by accident. It is not protection against somebody who wants one, because what is on a screen can be saved, and the page says so to whoever shares. A whole folder can be shared this way too. It is then stored as a share and not as a role, so that apps of any version see no folder that they could sync.

## 3. Lifecycle of a key

```
 issue ──▶ active ──▶ revoked
             │ ▲
             └─┘ roll: same key_id, new secret
```

**Issue.** `create_key` takes a label, scopes and folder roles, and returns the secret and a pairing link. The dashboard shows them once.

**Use.** With a key secret, a caller can register a device, or call the API directly as agents and scripts do. Direct calls are attributed to a `direct` device created with the key, so every event names a device. `auth.used` is logged when a device appears from a new address or after an hour's silence, and not for each request.

**Roll.** `roll_key` does the following in one transaction:

1. Creates a new secret for the same `key_id`. Label, scopes, roles, devices and history carry over.
2. Expires the old secret: now, or after `grace_seconds` (default 0, at most 7 days). Handoff codes and download links made with the key itself end now.
3. With `revoke_devices: true`, also revokes all of the key's `sync` and `browser` devices. A grace period cannot be combined with this.
4. Logs `key.rolled`, and returns the new secret and the list of devices.

At most two secrets are valid at once. Rolling again during a grace period ends the older one immediately.

| Situation | Use |
|---|---|
| Routine change | Defaults. Devices keep syncing; scripts need the new secret |
| A script needs time to switch | `grace_seconds` |
| The key leaked | `revoke_devices: true`, then pair the devices again |

**Revoke.** `revoke_key` ends every secret and every device of the key at once and closes their streams. It cannot be undone. The row stays so that old events keep their meaning. The last active admin key cannot be revoked or lose `admin` (`last_admin`).

**A computer was stolen?**

1. Cut it off on the page Computers. It cannot sync from then on, and neither can computers that were added from it.
2. If a key was stored on it, for example in a password manager that was open, roll that key with `revoke_devices: true`.
3. Look at the computers and the events since the theft. What was deleted or changed can be brought back: [storage.md §5](storage.md#5-old-versions-and-trash).
4. The files on it are as safe as its disk. Only encryption by the system, such as BitLocker, protects them, and it has to be on before.

**Lost a key?** An admin can roll it and hand over the new one. If the admin is not there, the person asks for it where they would sign in:

1. `request_key` takes a name and returns a six-digit `code` and a `token`. The page shows the code and keeps the token.
2. Admins see the name, the time and the address. The code is **not** among them. They call the person, or meet them, and ask for it.
3. `approve_key_request` takes that code and the key that was lost.
4. The page collects the new secret with `claim_key`, which rolls the key at that moment. Devices stay connected. The secret is never stored, and the admin never sees it. If the answer is lost on the way, the page can collect again for 10 minutes.

Anybody who reaches the server can ask, so at most 50 requests are open at a time, and 5 from one address. All addresses of one IPv6 network (`/64`) count as one. Somebody with many addresses can still fill the list. Then nobody else can ask there until an admin presses **Dismiss all**, and an admin can roll the key as always. Making room by itself would be worse: it would let a flood push out the one real request, and fill the log without end.

| Somebody tries to | What stops it |
|---|---|
| Ask in another person's name | The name proves nothing. The admin asks the real person for the code, and that person has none. What remains is an admin who takes the code from whoever calls, so the page tells them to use a number they already had |
| Learn who has a key | Every name gets the same answer |
| Flood the admin | At most 5 open requests from one address and 50 in all, and each ends after 7 days |
| Collect a key that is not theirs | The token has 160 random bits |

**Lost the super admin's key or phone?** `trove-server recover-super-admin` prints a new key at once, also while the server runs; in Docker, `docker exec trove /trove-server recover-super-admin`. It ends the old key, the super admin's open pages and the codes from the old phone, and touches no file and no other user. It asks nothing back, because whoever can run it has the data directory and with it everything already. It cannot be reached over the network. It is logged, and it goes out as an alert, so that it does not happen unnoticed. On a server without a super admin, it makes one. The name it had before 0.7.0, `new-admin-key`, does the same.

This, `trove-server restore`, `trove-server read-backup` and `trove-server add-library` are the only actions outside the API.

## 4. Lifecycle of a device

`register_device` takes a key secret, a handoff code or the code of a deploy link, plus a kind and a name, and returns a token.

| Kind | Used by | Scopes | Ends |
|---|---|---|---|
| `sync` | The client | None | On revocation |
| `browser` | The dashboard | The key's | After 12 idle hours, on sign-out or on revocation. For the super admin after 15 idle minutes |
| `direct` | API calls made with the key secret | The key's | With the key |
| `library` | The server's own disk | None | Never; one, built in |

A device always has exactly its key's folder roles. A `sync` token never expires, so a computer stays connected until someone decides otherwise. Where the computer has a security chip, the token works only together with it (§10). The client forgets the key secret after registering and keeps only the token ([client.md §4](client.md#4-staying-connected)).

A `sync` device may be marked `shared`, meaning that several people on that computer use it ([client.md §3](client.md#3-shared-computers)).

`revoke_device` ends the token and closes its stream. A `direct` device cannot be revoked alone; roll the key. Files already on a revoked device stay there, because the server cannot reach into it.

**Adding a computer from a computer.** `create_handoff` with `kind: sync` lets any `sync` or `browser` device add another device to the same key, without the key secret. The new one never has more access than the key's folder roles. The risk is that a stolen, unlocked computer could add another, so each addition is logged, and `revoke_device` on a device also ends every device added through it unless told otherwise.

**A page opened from a computer**, with "Open Trove in the browser" or a link that a computer made, works with the key's folders like any other page. But nobody showed the key for it, so it can cut off only itself and cannot set up codes from a phone.

**Adding many computers.** `create_deploy_link` makes a link for one key that works any number of times, for the command with which IT installs Trove ([client.md §13](client.md#13-computers-that-it-sets-up)). Install commands end up in management systems and logs, so neither a key nor an admin's access belongs there. The code in this link can register `sync` devices for that key, and nothing else: it cannot list a file or a folder.

- Whoever has it can connect a computer of their own and then has what the key has. So give such computers a key of their own, with only the folders they need. The dashboard makes one.
- Each key has at most one. A new one ends the one before, and so do `remove_deploy_link`, revoking the key, and rolling it with `revoke_devices`. Computers that are connected stay connected otherwise.
- Every computer gets a token of its own, so one can be cut off alone. The event `device.registered` says `deployed`.

## 5. The dashboard

The user pastes a key, and the page registers a `browser` device and drops the key. The token lives in `sessionStorage`, so closing the tab ends the session. Signing out uses `keep_added`, so computers that were connected from the page stay. There are no cookies, so cross-site request forgery does not apply. Pages are served with a strict content security policy: scripts from the server itself only, and nothing inline.

**Opening the log from the tray.** The tray calls `create_handoff` with `kind: browser` and opens the returned URL. The code is in the URL fragment, which browsers do not send. The page exchanges it through `register_device`. A device made this way has no scopes.

## 6. First run

While no key exists, the server is in setup mode. Everything answers `setup_required` except `get_health`, `check_setup`, `run_setup` and static files.

1. The server prints a setup code to its log: 8 characters, new at each start. `TROVE_SETUP_CODE` sets it in advance. A native install shows it on screen.
2. The wizard ([platforms.md §1](platforms.md#setup)) sends the code to `check_setup`, which reports what the server found and suggests an answer for each step.
3. `run_setup` applies the answers, creates a key for the first user, who is an admin, the first folder, owned by that key, and the key of the super admin. It returns both keys.
4. The address given for other computers is added to `tls_names` (§7).
5. Setup mode ends for good. Later calls get `setup_done`.

Nothing is changed until `run_setup`, so leaving the wizard halfway is harmless. Five wrong codes generate a new one, which is printed to the log.

## 7. TLS and trust

Traffic is always encrypted with TLS 1.3. The one exception is a server behind a proxy that provides TLS: `TROVE_PLAIN_HTTP=true` makes it speak plain HTTP to that proxy, and must not be used without one. Clients refuse addresses that are not `https`.

Otherwise the server provides TLS itself. On first start it creates an ECDSA P-256 key and a self-signed certificate covering `localhost`, its hostname and every name in `tls_names`. It is valid for 397 days and is renewed automatically with the **same key**. To use your own certificate, replace the files in `tls/` and restart.

**How a client decides to trust the server**, chosen at pairing and then fixed:

| Mode | When | Later connections |
|---|---|---|
| `pin` | The certificate is not publicly trusted | The certificate's public key must have the same SHA-256 as at pairing. Name and expiry are ignored. If the key differs but the certificate is publicly trusted for the name used at pairing, accept it and switch to `public` |
| `public` | The certificate is publicly trusted for that name | Normal validation, so renewals by an authority such as Let's Encrypt keep working |

So installing a trusted certificate later does not disconnect anyone who paired by name. If trust fails, the client sends nothing, says the server's identity changed, and keeps checking. Pairing again accepts the new identity.

**Pairing link**:

```
trove://nas.local:8443/#pin=<base64url SHA-256 of the public key>&key=trv_…
```

With a link the client checks the pin before sending anything, so even the first connection is protected. When the address is typed by hand there is nothing to check against, and someone intercepting that first connection could capture the key. The client therefore never sends a secret to a typed address. It opens the address in the browser, and the link comes back from there ([client.md §4](client.md#4-staying-connected)). That is as safe as the browser's own connection.

**Browsers** warn about the self-signed certificate. That is unavoidable without a public name; installing a trusted certificate removes the warning.

## 8. Failed attempts

Any bad credential gets `unauthorized`, with no hint as to why, and logs `auth.denied` with the reason. After 10 failures in a minute from one address, the server answers `rate_limited` for a minute. Repeats of the same failure from the same address are combined into one event per minute with a count, so an attacker cannot flood the log.

**A valid credential always gets in**, also from an address that has to wait. Otherwise one wrong key in an office, or behind a proxy, would stop everybody there.

**Whoever has not signed in gets little.** Such a request may carry 64 KB and has 20 seconds to arrive, and only 64 of them are read at once. A connection on which nobody signs in ends after about a minute, and one address can hold at most a quarter of all connections that way. A body that is signed in may be as large and as slow as it needs, but ends if nothing at all comes for a minute.

Behind a reverse proxy every request appears to come from the proxy. Forwarded headers are ignored unless the proxy's address is in `trusted_proxies`.

## 9. Room for profiles (v2)

A profile will be a row that keys point to. Nothing else changes: permissions stay on keys, and events already record `key_id`. Using one team folder from a shared computer does not wait for profiles. Only naming the person does.

## 10. Security chips

A token is only data. Whoever copies the disk of a computer, or its backup, has the token too. So where a computer has a security chip (TPM 2.0), the token is tied to it. Nobody has to do anything for that.

1. The app has the chip make a private key. It cannot be taken out of the chip, not even by an administrator.
2. The app asks for a random challenge with `get_challenge`, and signs it. With `prove_device` it sends the signature, and the first time also the public key, which the server keeps with the device.
3. The answer is a session, `trs_…`, which opens everything that the token opened before. It lasts an hour and lives only in memory, on both sides. Then the app proves itself again.

Once the server knows the chip, the token alone gets nothing but a challenge.

The signed message is `Trove computer 1`, a line feed, the stored hash of the token (32 bytes) and the challenge as text. So a signature is good for one computer on one server, and a challenge for one attempt within a minute. The signature is ECDSA with P-256 and SHA-256, as `r` and `s`.

| Setting `chip_check` | Meaning |
|---|---|
| `on`, the default | Computers with a chip are tied to it. Others use the token alone, and the page Computers does not show them as verified |
| `required` | Others are refused with `chip_required`, and so are apps before 0.7.0 |
| `off` | The token is enough for all. What is known of the chips is kept for when it is turned on again |

**Another chip.** After a repair, or when the chip was cleared, the app cannot prove itself any more. It shows that, sends nothing else, and asks the person to connect again with their key. That takes the place of the old device in the list. Or an admin uses `reset_chip`: the server forgets the chip, and the computer goes on by itself with the one it has now. On computers that IT set up ([client.md §13](client.md#13-computers-that-it-sets-up)) nobody is asked for a key: an admin resets the chip, or IT installs the package with a new link.

**A reset opens a door for a moment.** Until the computer has come back, the token alone is enough, and the first chip that comes with it is taken for the right one. The page says so, and to cut off a computer that may have been stolen or copied.

**What it does not do**

- It proves which computer it is, and not who sits at it. A stolen, unlocked laptop works until it is cut off.
- A program that runs as the same user can have the chip sign, or read the session from memory. That needs the computer itself.
- The server cannot tell a chip from a program that acts like one. `required` keeps out computers whose app finds no chip, and not somebody who has a valid key and writes an app of their own.
- An older app that takes the place of a newer one does not know about the chip and is refused. Updating it or connecting again helps.
- Keys, browsers and programs that use the API are not tied to anything.

## 11. Codes from a phone

A key is long and cannot be guessed, but it can be found. With this, whoever has the key also needs a code from an authenticator app (TOTP, RFC 6238: six digits, 30 seconds, HMAC-SHA1, which is what all such apps have in common). Passkeys would be more comfortable, but browsers refuse them for a server with a certificate of its own making or without a name.

| | Asked for a code |
|---|---|
| The super admin | At every sign-in, and once for each thing that only it can do (§2). One code never covers two |
| Everybody else, if they turned codes on | In a browser that is new, and before connecting a computer, making, replacing or ending keys, cutting off a computer, removing a folder, purging, and changing settings, alerts or the backup. One code covers the next 10 minutes |
| Computers that sync, links for many computers, scripts with a key that has no codes | Never |

- **Turning it on.** `begin_code` gives a secret and its QR code, in a page that was opened with the key. Nothing counts until a code from the phone has come back through `confirm_code`. It then returns 8 recovery codes, each of which works once in place of the phone.
- **In a page.** An operation that needs a code answers `code_required` and does nothing. The page asks, sends the code with `confirm_code`, and repeats the request. If an action of the super admin fails, its code is not used up.
- **A known browser** gets a token, `trb_…`, when it gives a code. It keeps it for 90 days after the last sign-in. The token only saves the question: it opens nothing without the key. The super admin's browsers are never remembered.
- **The key alone.** With codes on, a key by itself can do nothing but sign in. A program gets a key of its own.
- **Guessing.** A code works once. After 5 wrong ones, the key has to wait 15 minutes, then 30, up to a day. Pages and computers that are signed in go on meanwhile.
- **Lost phone.** A recovery code, or an admin turns the codes off with `remove_code`. For an admin's codes, that takes the super admin, and for the super admin's the command on the server (§3).

The server has to know the secret to check the codes, so it is in the database as it is. Whoever can read the database could make codes, but they have no key, because of keys there are only hashes.
