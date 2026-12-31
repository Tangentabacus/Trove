# Trove specification

This is the specification: what gets built in Phases 1 and 2, precise enough to code against. The server (Phase 1) and the app for Windows are built; [client.md §10](client.md#10-what-is-there-so-far) lists what the app does not do yet. Priorities, in order: **simple → fast → secure → durable**.

The test for every goal: **scrappy, universal, and it just works.** The same files, on a new Mac, a Windows laptop, a browser and any server, as ordinary files that any program can open. A goal that conflicts with that is dropped ([what was dropped](decisions.md#goals-that-were-dropped)).

| Read | For |
|---|---|
| [decisions.md](decisions.md) | Why the design is the way it is, where it departs from the original brief, and what is still open |
| [protocol.md](protocol.md) | Sync protocol: entries, blocks, batches, conflicts, client algorithm |
| [platforms.md](platforms.md) | Servers, computers and browsers supported, the browser app, and the build order |
| [client.md](client.md) | How the client runs: background service, shared computers, staying connected, Desktop and Documents |
| [away.md](away.md) | Reaching the server from other networks, through Tailscale |
| [storage.md](storage.md) | How the server keeps files as ordinary files; old versions, verification, backup |
| [schema.sql](schema.sql) | The server's SQLite schema |
| [keys.md](keys.md) | Keys, devices, scopes, roles; issue → use → roll → revoke; TLS and pairing |
| [events.md](events.md) | Event log schema and the full list of event types |
| [alerts.md](alerts.md) | What counts as a problem, and how people hear of it by email or phone |
| [live.md](live.md) | What goes on right now, whether the server is at its limit, and who uses it how much |
| [api.md](api.md) | Every HTTP operation, who may call it, how dangerous it is, and every error code |
| [ai-guide.md](ai-guide.md) | Format of `/ai-guide`, the tool manifest and the MCP endpoint |

Each fact has one home. Other documents link to it and do not restate it. If two documents disagree, the home wins: operations and errors in `api.md`, problems and alerts in `alerts.md`, event types in `events.md`, tables in `schema.sql`, permissions in `keys.md`, sync behaviour in `protocol.md`, how the client runs in `client.md`.

"Must" is a requirement that a test has to cover. "Should" is a default that needs a reason to break.

## Glossary

| Term | Meaning |
|---|---|
| **Key** | The identity and the permission. Has a stable `key_id`, a label, scopes, and a role per folder. Its secret can be replaced without changing the `key_id`. |
| **Device** | One installation using a key. Holds its own token, so it can be revoked alone. One engine on one computer is one device. |
| **Engine** | The client's background process, which does all syncing. |
| **Issue** | One item a device cannot sync, with the reason. Everything else continues. |
| **Folder** | A top-level synced tree: one directory on the server, and the unit of sharing. |
| **Library** | All synced files on the server's own disk. |
| **Role** | `viewer`, `editor` or `owner`, granted to one key on one folder. |
| **Scope** | A server-wide permission on a key: `admin`, `audit.read`, `config.write`, `folders.create`. |
| **Entry** | One file or directory in a folder, with a stable `entry_id` that survives renames and moves. |
| **Block** | Up to 4 MiB of a file, used for transfer and checking. |
| **Content** | A file's bytes, named by its `content_hash`. |
| **Version** | An earlier content of an entry, kept for a while. |
| **Change** | One committed mutation of one entry, numbered by `seq`. |
| **Seq** | The server-wide counter for changes. Strictly increasing. |
| **Rev** | The `seq` of the last change to an entry. |
| **Cursor** | An opaque string saying how far a device has read a folder's changes. |
| **Batch** | An ordered list of operations a device submits together. |
| **Event** | One record in the audit log. |

## Conventions

- **IDs** are a prefix plus a ULID: `key_`, `dev_`, `fld_`, `ent_`, `ver_`, `req_`. IDs are not secret.
- **Hashes** are BLAKE3-256, written as 64 lowercase hex characters.
- **Times** are RFC 3339 UTC with milliseconds in the API, and integer Unix milliseconds in SQLite.
- **Sizes** are bytes. KiB, MiB and GiB are powers of 1024.
- **JSON** field names are `snake_case`. Receivers must ignore fields they do not know.

## Invariants

These hold at all times. Each maps to a test in Phase 1 or 2.

1. **No silent loss.** Content accepted by the server stops being current only when a device that had already seen it replaced or deleted it. In every other case it survives as a live file. (Programs that write directly to the server's disk are outside this promise: see [storage.md §5](storage.md#5-old-versions-and-trash).)
2. **No silent overwrite.** A client never replaces or deletes a local file whose content differs from what it last synced.
3. **Convergence.** Once devices stop editing and can reach the server, all of them hold the same tree, except for entries reported as issues ([protocol.md §9](protocol.md#9-names)).
4. **Logged or it did not happen.** A mutation and its event commit in the same SQLite transaction.
5. **Acknowledged means durable.** A success response is sent only after the data would survive a power cut.
6. **Replay is harmless.** Sending a sync batch, or any request with an `Idempotency-Key`, twice or late has the effect of sending it once.
7. **No hostages.** An item that cannot sync delays only itself and anything that cannot exist without it, and is reported.
8. **Files stay files.** On every disk, each synced file is one ordinary file under its own name, usable without Trove.
9. **Nothing hidden.** Every action in the dashboard is an operation in `api.md`.

## Phase 0 exit checklist

- [x] The documents above exist and agree with each other
- [ ] Open questions in [decisions.md](decisions.md#open-questions) answered, or their defaults accepted
