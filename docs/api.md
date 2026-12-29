# API

Everything Trove can do is listed here. The dashboard, the client and AI agents use the same operations.

## 1. Basics

- Base path `/api/v1`. JSON in and out, except where noted.
- Authenticate with `Authorization: Bearer <key secret or device token>`.
- Every response has an `X-Request-Id` header, which also appears in the log.
- Folders and entries the caller may not see answer `not_found`, not `forbidden`, so their existence is not revealed.
- Lists return `{"items": […], "next": "<token or null>"}`; pass `next` back as `?page=`. `list_events` and `list_changes` use their own positions.
- `PATCH` changes only the fields given.
- To make a retry safe, send `Idempotency-Key` (below).

**Errors**

```json
{ "error": { "code": "forbidden", "message": "This key needs the admin scope.",
             "hint": "Ask an admin to change the key's scopes.", "request_id": "req_01J…" } }
```

`code` is stable and meant for programs. `message` and `hint` are for people and language models.

**Safe retries**

If the response to a change is lost, sending it again could undo what someone did in between. Any operation that is not `read` therefore accepts an `Idempotency-Key` header holding a new ULID for each intended action:

- The first request runs, and its outcome is stored for 7 days in the same transaction as the change. An error response other than `internal` is stored too.
- A repeat by the same key returns the stored outcome and changes nothing. That holds for recursive deletes as a whole.
- The same ULID with a different method, path, query or body gets `request_reused`.
- A ULID whose built-in time is more than 7 days old gets `request_expired`, so even a very late repeat cannot run.
- Secrets are never stored. A repeated `create_key`, `roll_key`, `register_device` or `create_browser_link` returns the result without its secret; if the first response was lost, roll the key or register again.

The dashboard, the client and official tools must always send it. Scripts may leave it out, and must then check the current state before retrying. `submit_ops` has its own protection ([protocol.md §6.1](protocol.md#61-batches)), and repeating `upload_chunks` or `report_status` is harmless, so these three ignore the header.

## 2. Reading the tables

**Who**: `public`; `any` (every valid credential); a role (`viewer`, `editor`, `owner`), meaning at least that role on the folder; a scope. `admin` always satisfies the other scopes, and never satisfies a role.

**Danger**

| Level | Meaning | An agent should |
|---|---|---|
| `read` | Changes nothing | Call freely |
| `low` | Changes something, and it is easily undone | Call when asked |
| `high` | Destroys data, cuts off access or changes permissions | Get a person's approval each time |

**Tool**: `yes` if it is offered to AI agents in the tool manifest. Sync traffic and sign-in are left out.

**Event**: what is logged on success; see [events.md](events.md).

## 3. Server

| Operation | Request | Who | Danger | Tool | Event |
|---|---|---|---|---|---|
| `get_health` | `GET /api/v1/health` | public | read | no | none |
| `run_setup` | `POST /api/v1/setup` | public, with setup code | high | no | `key.created` |
| `get_openapi` | `GET /api/v1/openapi.json` | public | read | no | none |
| `get_ai_guide` | `GET /ai-guide` | public | read | no | none |
| `list_tools` | `GET /api/v1/tools` | any | read | no | `api.called` |
| `mcp` | `POST /mcp` | any | low | no | that of the operation called |
| `get_status` | `GET /api/v1/status` | audit.read | read | yes | `api.called` |
| `get_config` | `GET /api/v1/config` | audit.read | read | yes | `api.called` |
| `update_config` | `PATCH /api/v1/config` | config.write | high | yes | `config.updated` |
| `create_snapshot` | `POST /api/v1/snapshot` | admin | low | yes | `server.snapshot` |

- `get_health` returns `{"status": "ok" | "setup_required", "version", "api": ["v1"]}`.
- `run_setup` takes `code`, `label`, and optional `folder_name`. It returns the same as `create_key`.
- `get_status` returns uptime, disk use and free space, counts of keys, devices, folders and files, dedup savings, the last snapshot, garbage collection and scrub, corrupt chunks, silent devices, open issues, and the number of `denied` and `failed` events in the last 24 hours.
- `update_config` is `high` because shortening a retention period destroys data.

## 4. Self, keys and devices

| Operation | Request | Who | Danger | Tool | Event |
|---|---|---|---|---|---|
| `get_self` | `GET /api/v1/self` | any | read | yes | `api.called` |
| `list_keys` | `GET /api/v1/keys` | audit.read | read | yes | `api.called` |
| `get_key` | `GET /api/v1/keys/{key_id}` | audit.read | read | yes | `api.called` |
| `create_key` | `POST /api/v1/keys` | admin | high | yes | `key.created` |
| `update_key` | `PATCH /api/v1/keys/{key_id}` | admin | high | yes | `key.updated` |
| `roll_key` | `POST /api/v1/keys/{key_id}/roll` | admin | high | yes | `key.rolled` |
| `revoke_key` | `DELETE /api/v1/keys/{key_id}` | admin | high | yes | `key.revoked` |
| `register_device` | `POST /api/v1/devices` | any, with a key secret or handoff code | low | no | `device.registered` |
| `list_devices` | `GET /api/v1/devices` | any | read | yes | `api.called` |
| `get_device` | `GET /api/v1/devices/{device_id}` | any | read | yes | `api.called` |
| `update_device` | `PATCH /api/v1/devices/{device_id}` | any | low | yes | `device.updated` |
| `revoke_device` | `DELETE /api/v1/devices/{device_id}` | any | high | yes | `device.revoked` |
| `create_browser_link` | `POST /api/v1/browser-link` | any | low | no | `api.called` |

- `get_self` returns the key's ID, label and scopes, its folders with roles, and the calling device.
- `create_key` takes `label`, `scopes` (default none) and `access`, a list of `{folder_id, role}`. It returns the key, its `secret` and a `pairing_link`. This and `roll_key` are the only times the secret is shown.
- `update_key` takes `label` and `scopes`.
- `roll_key` takes `grace_seconds` and `revoke_devices`; see [keys.md §3](keys.md#3-lifecycle-of-a-key).
- `get_key` includes when the key was last used and its devices.
- `register_device` takes `kind` (`sync` or `browser`), `name`, `shared` (default false), `platform` and `app_version`. It returns the device and its `token`.
- Device operations cover the caller's own devices. `list_devices` and `get_device` cover all devices with `audit.read`; `update_device` and `revoke_device` do with `admin`. `list_devices` filters by `key_id` and `folder_id`.
- A device includes when it was last seen, its address, and per folder its lag, pause state and issues.
- A `sync` device's token cannot call `revoke_device` on other devices, so a stolen laptop cannot cut off the rest.

## 5. Folders and access

| Operation | Request | Who | Danger | Tool | Event |
|---|---|---|---|---|---|
| `list_folders` | `GET /api/v1/folders` | any | read | yes | `api.called` |
| `get_folder` | `GET /api/v1/folders/{folder_id}` | viewer or audit.read | read | yes | `api.called` |
| `create_folder` | `POST /api/v1/folders` | folders.create | low | yes | `folder.created`, `access.set` |
| `update_folder` | `PATCH /api/v1/folders/{folder_id}` | owner or admin | low | yes | `folder.updated` |
| `delete_folder` | `DELETE /api/v1/folders/{folder_id}` | owner or admin | high | yes | `folder.deleted` |
| `restore_folder` | `POST /api/v1/folders/{folder_id}/restore` | admin | low | yes | `folder.restored` |
| `list_access` | `GET /api/v1/folders/{folder_id}/access` | owner or audit.read | read | yes | `api.called` |
| `set_access` | `PUT /api/v1/folders/{folder_id}/access/{key_id}` | owner or admin | high | yes | `access.set` |
| `remove_access` | `DELETE /api/v1/folders/{folder_id}/access/{key_id}` | owner or admin | high | yes | `access.removed` |

- `list_folders` returns folders the key has a role on, or all of them with `audit.read`. `?deleted=true` lists deleted ones.
- `get_folder` returns size, file count, health (devices behind, open issues, corrupt files) and each device's lag.
- `create_folder` takes `name` and makes the caller its owner.
- `set_access` takes `role`.

## 6. Files

For people, scripts and agents:

| Operation | Request | Who | Danger | Tool | Event |
|---|---|---|---|---|---|
| `list_entries` | `GET /api/v1/folders/{folder_id}/entries` | viewer | read | yes | `api.called` |
| `get_entry` | `GET /api/v1/folders/{folder_id}/entries/{entry_id}` | viewer | read | yes | `api.called` |
| `list_versions` | `GET /api/v1/folders/{folder_id}/entries/{entry_id}/versions` | viewer | read | yes | `api.called` |
| `download_file` | `GET /api/v1/folders/{folder_id}/entries/{entry_id}/content` | viewer | read | yes | `file.downloaded` |
| `upload_file` | `PUT /api/v1/folders/{folder_id}/files` | editor | low | yes | `file.created` or `file.modified` |
| `move_entry` | `PATCH /api/v1/folders/{folder_id}/entries/{entry_id}` | editor | low | yes | `file.moved` or `file.renamed` |
| `delete_entry` | `DELETE /api/v1/folders/{folder_id}/entries/{entry_id}` | editor | high | yes | `file.deleted` |
| `restore_entry` | `POST /api/v1/folders/{folder_id}/entries/{entry_id}/restore` | editor | low | yes | `file.restored` |
| `purge_entry` | `DELETE /api/v1/folders/{folder_id}/entries/{entry_id}/trash` | owner | high | yes | `file.purged` |

- `list_entries` lists one directory, given by `parent_id` or `path`; the default is the top level. `recursive=true` includes everything below, `deleted=true` lists the trash, and `q` matches names.
- `download_file` accepts `Range` and `version_id`.
- `upload_file` takes the raw bytes as the body and the location as `?path=`, creating missing directories. To replace a file, pass its current hash as `base_content`. Without it, or if the file has changed since, the rules for `create` in [protocol.md §6.3](protocol.md#63-commit-rules) apply with the current time as `mtime`, so the old content is kept as a conflict copy.
- `move_entry` takes `parent_id`, `name` or both. If the name is taken, it answers `name_taken`.
- `delete_entry` on a directory that is not empty needs `recursive=true`, and then logs one event per entry.
- `restore_entry` brings back a deleted entry, and for a directory everything deleted with it. With `version_id` it makes an old version current. If the original name is taken, a conflict name is used. After retention it answers `gone`.
- `purge_entry` permanently removes a deleted entry's content before retention ends.

For sync clients, as specified in [protocol.md](protocol.md):

| Operation | Request | Who | Danger | Tool | Event |
|---|---|---|---|---|---|
| `stream_heads` | `GET /api/v1/stream` | any | read | no | none |
| `list_changes` | `GET /api/v1/folders/{folder_id}/changes` | viewer | read | no | `sync.pulled` |
| `submit_ops` | `POST /api/v1/folders/{folder_id}/ops` | editor, with a device token | high | no | `sync.pushed`, `file.*` |
| `list_wanted_chunks` | `GET /api/v1/folders/{folder_id}/wanted` | editor | read | no | none |
| `report_status` | `PUT /api/v1/folders/{folder_id}/status` | viewer, with a device token | low | no | `device.issue` for new issues |
| `find_missing_chunks` | `POST /api/v1/chunks/missing` | editor on any folder | read | no | none |
| `upload_chunks` | `POST /api/v1/chunks` | editor on any folder | low | no | none |
| `fetch_chunks` | `POST /api/v1/chunks/fetch` | viewer | read | no | `sync.pulled` |
| `get_chunk` | `GET /api/v1/chunks/{hash}` | viewer | read | no | `sync.pulled` |

- `list_changes` takes `since` and `limit`.
- `list_wanted_chunks` returns hashes of corrupt chunks used in the folder.
- `report_status` takes `cursor`, `state` (`ok`, `syncing`, `paused` or `stopped`), `reason` when stopped, `synced_at` (when it was last fully in step), `pending` (count and bytes) and `issues`, each with `issue`, `path` and `detail`.
- `fetch_chunks` and `get_chunk` serve a chunk only if it is used in a folder the key can read.

## 7. Events and settings

| Operation | Request | Who | Danger | Tool | Event |
|---|---|---|---|---|---|
| `list_events` | `GET /api/v1/events` | any | read | yes | `api.called` |
| `export_events` | `GET /api/v1/events/export` | any | read | no | `api.called` |

Filters, paging and visibility are in [events.md](events.md#4-who-sees-what).

**Settings** for `get_config` and `update_config`:

| Setting | Default | Meaning |
|---|---|---|
| `server_name` | `Trove` | Shown to users and on the network |
| `retention_days` | 30 | How long old versions and deleted files are kept; 1 to 3650 |
| `event_retention_days` | null | Null keeps events forever; otherwise at least 30 |
| `min_free_bytes` | 1073741824 | Refuse uploads below this much free space |
| `scrub_interval_days` | 30 | How often every chunk is verified |
| `silent_after_days` | 3 | Log `device.silent` for a device not heard from for this long |
| `tls_names` | `[]` | Extra names and addresses for the certificate |
| `trusted_proxies` | `[]` | Addresses whose forwarded headers are believed |
| `mdns` | true | Announce the server on the local network |

Changes apply at once. Three things are needed before the API is up, so they are environment variables: `TROVE_DATA` (`/data`), `TROVE_LISTEN` (`0.0.0.0:8443`) and `TROVE_SETUP_CODE`.

## 8. Error codes

| Code | Status | Meaning |
|---|---|---|
| `invalid_request` | 400 | Malformed or out of range; `message` names the field |
| `chunk_mismatch` | 400 | Chunk data does not match its hash |
| `unauthorized` | 401 | Missing, unknown, expired or revoked credential |
| `forbidden` | 403 | The credential is valid and lacks the scope or role |
| `device_token_required` | 403 | This operation needs a device token, not a key secret |
| `setup_code_wrong` | 403 | |
| `not_found` | 404 | Does not exist, or the caller may not see it |
| `setup_done` | 409 | The server already has a key |
| `last_admin` | 409 | Would leave no active admin key |
| `name_taken` | 409 | |
| `not_empty` | 409 | The directory has contents; use `recursive=true` |
| `cursor_invalid` | 409 | Reconcile ([protocol.md §8](protocol.md#8-reconcile)) |
| `request_reused` | 409 | This `Idempotency-Key` was used for a different request |
| `request_expired` | 409 | This `Idempotency-Key` is more than 7 days old |
| `batch_stale` | 409 | A later batch was already processed |
| `batch_reused` | 409 | Same batch number, different contents |
| `gone` | 410 | The content is past its retention period |
| `too_large` | 413 | |
| `unsupported_version` | 426 | The client is too old or too new |
| `rate_limited` | 429 | See `Retry-After` |
| `internal` | 500 | Logged as `server.error` with this `request_id` |
| `setup_required` | 503 | Finish first-run setup |
| `disk_full` | 507 | Uploads are refused until space is freed |

## 9. One source

Each operation is declared once in Rust, in a registry holding its name, method, path, permission, danger level, tool flag, summary, description and parameter types. The router is built from that registry, so a route cannot exist without an entry. The OpenAPI document, the tool manifest, `/mcp` and `/ai-guide` are generated from it at build time.

The OpenAPI document adds `x-trove-danger`, `x-trove-who` and `x-trove-tool` to each operation.

Once Phase 1 code exists, a CI test must compare the registry with the tables above, and fail if they differ.
