# Keys, devices and trust

There are no accounts. A key is both the identity and the permission.

## 1. Secrets

| Prefix | What | Lifetime |
|---|---|---|
| `trv_` | Key secret | Until rolled or revoked |
| `trd_` | Device token | Until revoked; browser tokens expire after 12 idle hours |
| `trh_` | Handoff code, to add a browser or a computer | One use; 60 seconds for a browser, 10 minutes for a computer |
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
| Create, change, move, delete, restore | | ✓ | ✓ |
| Rename the folder, manage who has access, purge, delete the folder | | | ✓ |

**Scopes**, server-wide:

| Scope | Allows |
|---|---|
| `admin` | Everything except file contents: keys, devices, folders, access, settings. Includes the others |
| `audit.read` | Read-only view of the whole server: every event, key, device, folder and setting. No file contents, no secrets |
| `config.write` | Change settings |
| `folders.create` | Create folders, which the key then owns. For people who sync their own Desktop and Documents. Their sync devices can do so too |

Any key can always see itself, its own devices and its own events. An admin who needs a file grants itself a role, which is logged ([D10](decisions.md#d10-admin-does-not-mean-can-read-files)).

Permissions are checked on every request against current data, so changes take effect at once.

## 3. Lifecycle of a key

```
 issue ──▶ active ──▶ revoked
             │ ▲
             └─┘ roll: same key_id, new secret
```

**Issue.** `create_key` takes a label, scopes and folder roles, and returns the secret and a pairing link. The dashboard shows them once, with a QR code.

**Use.** With a key secret, a caller can register a device, or call the API directly as agents and scripts do. Direct calls are attributed to a `direct` device created with the key, so every event names a device. `auth.used` is logged when a device appears from a new address or after an hour's silence, and not for each request.

**Roll.** `roll_key` does the following in one transaction:

1. Creates a new secret for the same `key_id`. Label, scopes, roles, devices and history carry over.
2. Expires the old secret: now, or after `grace_seconds` (default 0, at most 7 days).
3. With `revoke_devices: true`, also revokes all of the key's `sync` and `browser` devices. A grace period cannot be combined with this.
4. Logs `key.rolled`, and returns the new secret and the list of devices.

At most two secrets are valid at once. Rolling again during a grace period ends the older one immediately.

| Situation | Use |
|---|---|
| Routine change | Defaults. Devices keep syncing; scripts need the new secret |
| A script needs time to switch | `grace_seconds` |
| The key leaked | `revoke_devices: true`, then pair the devices again |

**Revoke.** `revoke_key` ends every secret and every device of the key at once and closes their streams. It cannot be undone. The row stays so that old events keep their meaning. The last active admin key cannot be revoked or lose `admin` (`last_admin`).

**Lost every admin key?** `trove-server new-admin-key` creates one. It needs access to the data directory, which already implies full control. This, `trove-server restore` and `trove-server add-library` are the only actions outside the API.

## 4. Lifecycle of a device

`register_device` takes a key secret or a handoff code, plus a kind and a name, and returns a token.

| Kind | Used by | Scopes | Ends |
|---|---|---|---|
| `sync` | The client | None | On revocation |
| `browser` | The dashboard | The key's | After 12 idle hours, on sign-out or on revocation |
| `direct` | API calls made with the key secret | The key's | With the key |
| `library` | The server's own disk | None | Never; one, built in |

A device always has exactly its key's folder roles. A `sync` token never expires, so a computer stays connected until someone decides otherwise. The client forgets the key secret after registering and keeps only the token ([client.md §4](client.md#4-staying-connected)).

A `sync` device may be marked `shared`, meaning that several people on that computer use it ([client.md §3](client.md#3-shared-computers)).

`revoke_device` ends the token and closes its stream. A `direct` device cannot be revoked alone; roll the key. Files already on a revoked device stay there, because the server cannot reach into it.

**Adding a computer from a computer.** `create_handoff` with `kind: sync` lets any `sync` or `browser` device add another device to the same key, without the key secret. The new one never has more access than the key's folder roles. The risk is that a stolen, unlocked computer could add another, so each addition is logged, and `revoke_device` on a device also ends every device added through it unless told otherwise.

## 5. The dashboard

The user pastes a key, and the page registers a `browser` device and drops the key. The token lives in `sessionStorage`, so closing the tab ends the session. There are no cookies, so cross-site request forgery does not apply. Pages are served with a strict content security policy: scripts from the server itself only, and nothing inline.

**Opening the log from the tray.** The tray calls `create_handoff` with `kind: browser` and opens the returned URL. The code is in the URL fragment, which browsers do not send. The page exchanges it through `register_device`. A device made this way has no scopes.

## 6. First run

While no key exists, the server is in setup mode. Everything answers `setup_required` except `get_health`, `check_setup`, `run_setup` and static files.

1. The server prints a setup code to its log: 8 characters, new at each start. `TROVE_SETUP_CODE` sets it in advance. A native install shows it on screen.
2. The wizard ([platforms.md §1](platforms.md#setup)) sends the code to `check_setup`, which reports what the server found and suggests an answer for each step.
3. `run_setup` applies the answers, creates an admin key and the first folder, owned by that key, and returns the key.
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

**Pairing link**, also the content of the QR code:

```
trove://nas.local:8443/#pin=<base64url SHA-256 of the public key>&key=trv_…
```

With a link the client checks the pin before sending anything, so even the first connection is protected. When the address is typed by hand there is nothing to check against, and someone intercepting that first connection could capture the key. The client therefore shows a short fingerprint to compare with the dashboard, and the link is the recommended way to pair.

**Browsers** warn about the self-signed certificate. That is unavoidable without a public name; installing a trusted certificate removes the warning.

## 8. Failed attempts

Any bad credential gets `unauthorized`, with no hint as to why, and logs `auth.denied` with the reason. After 10 failures in a minute from one address, the server answers `rate_limited` for a minute. Repeats of the same failure from the same address are combined into one event per minute with a count, so an attacker cannot flood the log.

Behind a reverse proxy every request appears to come from the proxy. Forwarded headers are ignored unless the proxy's address is in `trusted_proxies`.

## 9. Room for profiles (v2)

A profile will be a row that keys point to. Nothing else changes: permissions stay on keys, and events already record `key_id`. Using one team folder from a shared computer does not wait for profiles. Only naming the person does.
