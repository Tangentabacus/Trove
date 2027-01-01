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
- Secrets are never stored. A repeated `create_key`, `roll_key`, `create_super_admin`, `confirm_code`, `register_device` or `create_handoff` returns the result without its secret; if the first response was lost, roll the key or register again.

The dashboard, the client and official tools must always send it. Scripts may leave it out, and must then check the current state before retrying. `submit_ops` has its own protection ([protocol.md §6.1](protocol.md#61-batches)), and repeating `begin_uploads`, `upload_blocks` or `report_status` is harmless, so these ignore the header.

## 2. Reading the tables

**Who**: `public`; `any` (every valid credential); a role (`viewer`, `editor`, `owner`), meaning at least that role on the folder; a scope. `admin` always satisfies the other scopes. It also satisfies every role, on every folder. What changes files that way has `as_admin: true` in the data of its event. `super` is the super admin alone, and each of these takes a code from its phone ([keys.md §11](keys.md#11-codes-from-a-phone)). Some requests of other operations are left to it as well; [keys.md §2](keys.md#the-super-admin) lists them all.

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
| `check_setup` | `POST /api/v1/setup/check` | public, with setup code | read | no | none |
| `run_setup` | `POST /api/v1/setup` | public, with setup code | high | no | `key.created` |
| `get_openapi` | `GET /api/v1/openapi.json` | public | read | no | none |
| `get_ai_guide` | `GET /ai-guide` | public | read | no | none |
| `list_tools` | `GET /api/v1/tools` | any | read | no | `api.called` |
| `mcp` | `POST /mcp` | any | low | no | that of the operation called |
| `get_status` | `GET /api/v1/status` | audit.read | read | yes | `api.called` |
| `get_load` | `GET /api/v1/load` | audit.read | read | yes | none |
| `get_usage` | `GET /api/v1/usage` | audit.read | read | yes | `api.called` |
| `get_config` | `GET /api/v1/config` | audit.read | read | yes | `api.called` |
| `update_config` | `PATCH /api/v1/config` | config.write | high | yes | `config.updated` |
| `get_away` | `GET /api/v1/away` | admin | read | no | `api.called` |
| `update_away` | `PATCH /api/v1/away` | super | high | no | `config.updated` |
| `create_snapshot` | `POST /api/v1/snapshot` | admin | low | yes | `server.snapshot` |
| `get_alerts` | `GET /api/v1/alerts` | admin | read | yes | `api.called` |
| `update_alerts` | `PATCH /api/v1/alerts` | admin | high | no | `config.updated` |
| `test_alerts` | `POST /api/v1/alerts/test` | admin | low | yes | `server.alert` |
| `get_backup` | `GET /api/v1/backup` | audit.read | read | yes | `api.called` |
| `set_backup` | `PUT /api/v1/backup` | super | high | no | `config.updated` |
| `remove_backup` | `DELETE /api/v1/backup` | super | high | yes | `config.updated` |
| `run_backup` | `POST /api/v1/backup/run` | admin | low | yes | `server.backup` |
| `restore_backup` | `POST /api/v1/backup/restore` | super | high | no | `server.restored` |
| `check_restore` | `POST /api/v1/setup/backup` | public, with setup code | read | no | none |
| `run_restore` | `POST /api/v1/setup/restore` | public, with setup code | high | no | `server.restored` |

- `get_health` returns `{"status": "ok" | "setup_required", "version", "api": ["v1"]}`.
- `check_setup` takes `code`. It returns the checks with their results, the places files could live with their free space, and a suggested value for every answer `run_setup` takes.
- `run_setup` takes `code`, `label`, and optionally `server_name`, `address`, `library`, `folder` (a new name, or a `directory` to adopt), `retention_days` and `min_free_bytes`. Anything left out gets the suggested value. It returns the same as `create_key` for the first user, who is an admin, and the `super_admin_key`.
- `get_status` returns uptime, disk use and free space, counts of keys, devices, folders and files, space used by old versions, the last snapshot and scrub, damaged files, missing folders, silent devices, open issues, the number of `denied` and `failed` events in the last 24 hours, `problems` ([alerts.md §1](alerts.md#1-problems)), `array_bytes` (all data disks of an Unraid array, else null), and `away` with its `state` and `expires_at`.
- `get_away` tells how access from other networks goes ([away.md](away.md)): `on`, `state` (`off`, `unavailable`, `starting`, `sign_in`, `approve` or `on`), `why_not`, `address`, `name`, `account`, `expires_at`, `sign_in_url` and `trouble`.
- `update_away` takes `on`, and `sign_in` to ask for a new `sign_in_url`. It returns the same as `get_away`. Neither is offered to agents, because whoever opens the sign-in link takes the server into their own network.
- `update_config` is `high` because shortening a retention period destroys data.
- `get_alerts`, `update_alerts` and `test_alerts` are described in [alerts.md](alerts.md).
- `get_load` returns what goes on right now and what holds the server back; `get_usage` returns who used it how much. Both are in [live.md](live.md).
- `get_backup` returns `target` and `where` it is in words, `keep_days`, whether it is `encrypted`, whether an `open_copy` that is not encrypted lies beside it, when the last backup was tried and finished, its `error`, how many files it holds, the last `check`, the `progress` of what is running, and `choices`: the disks and shares that could be used. It never returns the secret key or the password. `get_status` has the same under `backup`, without the choices.
- `set_backup` takes `kind`. With `directory` it needs `path`, one of the choices. With `s3` it needs `endpoint`, `bucket`, `access_key` and `secret_key`, and may take `region` and `prefix`. With `encrypted` it needs a `password` of at least 12 characters the first time; later, a `password` replaces the one there is, and without one everything stays as it is. It writes and reads a test file there before it changes anything, and then starts a backup.
- `restore_backup`, `check_restore` and `run_restore` are described in [storage.md §8](storage.md#8-backup-and-restore). `check_restore` with only `code` lists the backups found on the server's disks. With a place as in `set_backup`, it says what is in that backup. Without its `password`, an encrypted one only answers `locked`. If an encrypted and an ordinary one lie there, it lists both as `found`, and `encrypted` has to say which is meant.

## 4. Self, keys and devices

| Operation | Request | Who | Danger | Tool | Event |
|---|---|---|---|---|---|
| `get_self` | `GET /api/v1/self` | any | read | yes | `api.called` |
| `put_setting` | `PUT /api/v1/self/settings/{name}` | any | low | no | `api.called` |
| `get_challenge` | `GET /api/v1/self/challenge` | any, with a device token | read | no | none |
| `prove_device` | `POST /api/v1/self/proof` | any, with a device token | low | no | `device.chip` |
| `list_keys` | `GET /api/v1/keys` | audit.read | read | yes | `api.called` |
| `get_key` | `GET /api/v1/keys/{key_id}` | audit.read | read | yes | `api.called` |
| `create_key` | `POST /api/v1/keys` | admin | high | yes | `key.created` |
| `update_key` | `PATCH /api/v1/keys/{key_id}` | admin | high | yes | `key.updated` |
| `roll_key` | `POST /api/v1/keys/{key_id}/roll` | admin | high | yes | `key.rolled` |
| `revoke_key` | `DELETE /api/v1/keys/{key_id}` | admin | high | yes | `key.revoked` |
| `create_deploy_link` | `POST /api/v1/keys/{key_id}/deploy-link` | admin | high | no | `key.deploy_link` |
| `remove_deploy_link` | `DELETE /api/v1/keys/{key_id}/deploy-link` | admin | low | yes | `key.deploy_link` |
| `request_key` | `POST /api/v1/key-requests` | public | low | no | `key.requested` |
| `claim_key` | `POST /api/v1/key-requests/claim` | public, with the token of the request | high | no | `key.rolled` |
| `list_key_requests` | `GET /api/v1/key-requests` | admin | read | yes | `api.called` |
| `approve_key_request` | `POST /api/v1/key-requests/{request_id}/approve` | admin | high | yes | `key.request_approved` |
| `dismiss_key_request` | `DELETE /api/v1/key-requests/{request_id}` | admin | low | yes | `key.request_dismissed` |
| `register_device` | `POST /api/v1/devices` | any, with a key secret, handoff code or deploy link | low | no | `device.registered` |
| `list_devices` | `GET /api/v1/devices` | any | read | yes | `api.called` |
| `get_device` | `GET /api/v1/devices/{device_id}` | any | read | yes | `api.called` |
| `update_device` | `PATCH /api/v1/devices/{device_id}` | any | low | yes | `device.updated` |
| `revoke_device` | `DELETE /api/v1/devices/{device_id}` | any | high | yes | `device.revoked` |
| `reset_chip` | `DELETE /api/v1/devices/{device_id}/chip` | admin | high | yes | `device.chip` |
| `create_handoff` | `POST /api/v1/handoff` | any | low | no | `api.called` |
| `rename_group` | `POST /api/v1/groups/rename` | admin | low | yes | `key.updated` |
| `create_super_admin` | `POST /api/v1/super-admin` | admin | high | no | `key.created` |
| `begin_code` | `POST /api/v1/self/code` | any | low | no | `api.called` |
| `confirm_code` | `POST /api/v1/self/code/confirm` | any | low | no | `key.code` |
| `remove_code` | `DELETE /api/v1/keys/{key_id}/code` | any | high | no | `key.code` |

- `get_self` returns the key's ID, label, scopes, `color`, `group` and `role` (`super`, `admin` or `user`), whether the server has a `super_admin`, since when the key asks for codes (`code_since`) and how many `recovery_codes_left`, its folders with roles, the calling device, `away`: the `address` for other networks, or null, and `settings`: the key's app settings as `values`, with a `version` that grows with every change.
- `put_setting` takes `on`. The server only keeps the settings and does not know what they mean ([client.md §12](client.md#12-settings)).
- `create_key` takes `label`, `scopes` (default none) and `access`, a list of `{folder_id, role}`. It returns the key, its `secret` and a `pairing_link`. This, `roll_key` and `claim_key` are the only times a secret is shown.
- `request_key`, `claim_key` and the other three are the way back for somebody who lost their key ([keys.md §3](keys.md#3-lifecycle-of-a-key)). `request_key` takes `name` and returns a `token` and a `code`. `claim_key` takes the `token` and returns `state`: `waiting`, or `approved` with the new `secret`. `approve_key_request` takes `key_id` and the `code`, which `list_key_requests` never shows.
- `update_key` takes `label`, `scopes`, `color` and `group`. The color is one of `teal`, `blue`, `indigo`, `purple`, `pink`, `red`, `orange`, `amber`, `green` and `slate`; null goes back to the one picked for the key. A group is a word that several keys share, and is there as long as one has it. `rename_group` takes `from` and `to`, and with null dissolves the group.
- `create_super_admin` is for a server from before 0.7, which has none. The first call returns a key and changes nothing. The second, with that `key`, puts it in force.
- `begin_code` returns `secret`, `uri` and `qr`, the rows of the QR code as text of 0 and 1. `confirm_code` takes `code`, six digits or a recovery code. It turns codes on and then returns the `recovery_codes`, or answers an earlier `code_required` ([keys.md §11](keys.md#11-codes-from-a-phone)). `remove_code` turns them off, for the key itself or, by an admin, for somebody else.
- `create_deploy_link` returns the `link` that sets up any number of computers with a key ([keys.md §4](keys.md#4-lifecycle-of-a-device)). A key shows since when it has one as `deploy_link_since`.
- `create_handoff` takes `kind` (`browser` or `sync`) and returns a one-time link ([keys.md §4](keys.md#4-lifecycle-of-a-device)).
- `revoke_device` takes `keep_added` (default false): whether devices added through this one survive.
- `roll_key` takes `grace_seconds` and `revoke_devices`; see [keys.md §3](keys.md#3-lifecycle-of-a-key).
- `get_key` includes when the key was last used, since when it has its secret, its devices, what is shared with it one by one (`shared_with`) and what it shares (`shares`).
- `register_device` takes `kind` (`sync` or `browser`), `name`, `shared` (default false), `platform`, `app_version` and `replaces`: the token that this computer had before, whose device is then cut off if it belongs to the same key. It returns the device and its `token`. With a key that asks for codes it also takes `code`, or `known_browser`: what this browser got the last time it gave a code.
- A page that somebody uses sends the header `X-Trove-Used: 1` with what it asks for. Only this keeps the super admin signed in.
- `get_challenge` and `prove_device` are how the app shows with the computer's security chip which computer it is, and `reset_chip` makes the server forget that chip ([keys.md §10](keys.md#10-security-chips)). A device shows since when it has one as `chip_since`.
- Device operations cover the caller's own devices. `list_devices` and `get_device` cover all devices with `audit.read`; `update_device` and `revoke_device` do with `admin`. `list_devices` filters by `key_id` and `folder_id`.
- A device includes when it was last seen, its address, and per folder its lag, pause state and issues.
- A `sync` device's token cannot call `revoke_device` on other devices, so a stolen laptop cannot cut off the rest.

## 5. Folders and access

| Operation | Request | Who | Danger | Tool | Event |
|---|---|---|---|---|---|
| `list_folders` | `GET /api/v1/folders` | any | read | yes | `api.called` |
| `get_folder` | `GET /api/v1/folders/{folder_id}` | viewer or audit.read | read | yes | `api.called` |
| `list_directories` | `GET /api/v1/library` | admin | read | yes | `api.called` |
| `create_folder` | `POST /api/v1/folders` | folders.create | low | yes | `folder.created`, `access.set` |
| `update_folder` | `PATCH /api/v1/folders/{folder_id}` | owner or admin | low | yes | `folder.updated` |
| `remove_folder` | `DELETE /api/v1/folders/{folder_id}` | owner or admin | high | yes | `folder.removed` |
| `list_holds` | `GET /api/v1/holds` | any | read | yes | `api.called` |
| `answer_hold` | `POST /api/v1/holds/{hold_id}/answer` | any | high | yes | `folder.answered` |
| `preview_rewind` | `GET /api/v1/folders/{folder_id}/rewind` | editor | read | yes | `api.called` |
| `rewind_folder` | `POST /api/v1/folders/{folder_id}/rewind` | editor | high | yes | `folder.rewound` |
| `list_access` | `GET /api/v1/folders/{folder_id}/access` | owner or audit.read | read | yes | `api.called` |
| `set_access` | `PUT /api/v1/folders/{folder_id}/access/{key_id}` | owner or admin | high | yes | `access.set` |
| `remove_access` | `DELETE /api/v1/folders/{folder_id}/access/{key_id}` | owner or admin | high | yes | `access.removed` |
| `list_people` | `GET /api/v1/people` | any | read | yes | `api.called` |
| `list_shared` | `GET /api/v1/shared` | any | read | yes | `api.called` |
| `list_shares` | `GET /api/v1/folders/{folder_id}/shares` | owner or audit.read | read | yes | `api.called` |
| `set_share` | `PUT /api/v1/folders/{folder_id}/entries/{entry_id}/shares/{key_id}` | owner or admin | high | yes | `share.set` |
| `remove_share` | `DELETE /api/v1/folders/{folder_id}/entries/{entry_id}/shares/{key_id}` | owner or admin | high | yes | `share.removed` |

- `list_folders` returns folders the key has a role on, or all of them with `audit.read`. These then have `people`: who has a role, each with name, color and group.
- `get_folder` returns size, file count, health (devices behind, open issues, damaged files, whether its disk is present) and each device's lag.
- `list_directories` lists directories that are not synced yet: those in the library, and in a container also whatever else is mounted. `name` is what to call one, and `host` the system Trove runs on, for wording advice.
- `create_folder` takes `name` and makes the caller its owner, or as an admin the key in `owner`. The super admin has no files, so its folders belong to nobody until it says to whom. With `directory`, it adopts an existing directory in place. That needs `admin`, because it gives access to files already there.
- `remove_folder` stops syncing a folder. All files stay where they are, on the server and on every device. Old versions and trash go after `retention_days`. Adding it back means adopting the directory, after which devices join it again.
- `list_holds` returns the mass changes that wait for an answer ([protocol.md §6.5](protocol.md#65-mass-changes)): `hold_id`, folder, device, `kind` (`damaged`, `changed` or `deleted`), the number of `files` and up to 20 `paths`. A key sees those of its own computers and of the folders it owns, and an admin sees all.
- `answer_hold` takes `answer`: `undo` puts the files back, and `allow` lets the change through.
- `rewind_folder` puts a folder back to how it was `at` a time, or with `entry_id` one directory in it ([storage.md §5](storage.md#5-old-versions-and-trash)). Files added since stay, unless `remove_added=true` moves them to the trash. `preview_rewind` takes the same `at` and `entry_id` and changes nothing. Both return the numbers of files `changed`, `deleted`, `moved` and `added` since then, of `directories` that come back or go to their old place and `added_directories`, of those that come back `older` than asked, and of those that are `not_recoverable`, with up to 20 paths of these. `rewind_folder` also returns `undo_at`: going back to that time with `remove_added=true` undoes it.
- `set_access` takes `role`, and `download` (default true). With `download: false` the folder is not among the key's folders any more, so no computer syncs it. It appears in `list_shared` instead.
- `list_people` returns the ID and name of every other key in use, and nothing else about them. It is for admins and for whoever owns a folder or has full control of something shared. Others get `forbidden`.
- `list_shared` returns what is shared with the caller one by one. The `folder_id` of each item starts with `shr_` ([keys.md §2](keys.md#sharing-one-file-or-directory)).
- `list_shares` returns the shares in a folder. With `entry_id`, only those that reach this entry: its own and those of the directories it is in.
- `set_share` takes `role` and `download` (default true).

## 6. Files

For people, scripts and agents. All but `open_link` also accept the ID of a share as `folder_id`. Paths and `parent_id` then start at the shared item.

| Operation | Request | Who | Danger | Tool | Event |
|---|---|---|---|---|---|
| `list_entries` | `GET /api/v1/folders/{folder_id}/entries` | viewer | read | yes | `api.called` |
| `find_files` | `GET /api/v1/files` | admin | read | yes | `api.called` |
| `get_entry` | `GET /api/v1/folders/{folder_id}/entries/{entry_id}` | viewer | read | yes | `api.called` |
| `list_versions` | `GET /api/v1/folders/{folder_id}/entries/{entry_id}/versions` | viewer | read | yes | `api.called` |
| `create_content_link` | `POST /api/v1/folders/{folder_id}/entries/{entry_id}/link` | viewer | read | yes | `api.called` |
| `open_link` | `GET /c/{code}/{name}` | public, with a link code | read | no | `file.downloaded` |
| `download_file` | `GET /api/v1/folders/{folder_id}/entries/{entry_id}/content` | viewer | read | yes | `file.downloaded` |
| `create_directory` | `POST /api/v1/folders/{folder_id}/entries` | editor | low | yes | `file.created` |
| `upload_file` | `PUT /api/v1/folders/{folder_id}/files` | editor | low | yes | `file.created` or `file.modified` |
| `move_entry` | `PATCH /api/v1/folders/{folder_id}/entries/{entry_id}` | editor | low | yes | `file.moved` or `file.renamed` |
| `delete_entry` | `DELETE /api/v1/folders/{folder_id}/entries/{entry_id}` | editor | high | yes | `file.deleted` |
| `restore_entry` | `POST /api/v1/folders/{folder_id}/entries/{entry_id}/restore` | editor | low | yes | `file.restored` |
| `purge_entry` | `DELETE /api/v1/folders/{folder_id}/entries/{entry_id}/trash` | owner | high | yes | `file.purged` |

- `list_entries` lists one directory, given by `parent_id` or `path`; the default is the top level. `recursive=true` includes everything below, `deleted=true` lists the trash, where a deleted directory appears once, and `q` matches names. With `changes=true`, each entry also has `changed_at` and `changed_by`, as in `get_entry`.
- `find_files` looks through the folders of all users. `owner` may repeat, and `nobody` stands for folders without an owner. `page` counts from the start, so something can appear twice or be missed if files change in between.
- `get_entry` with `totals=true` adds `totals` to a directory: `files` and `size` of everything in it.
- `download_file` accepts `Range` and `version_id`.
- `create_content_link` returns an address that works without a header for 1 hour, for this one entry, so that a browser can open, play or save it. For a directory it gives a zip, and with `also`, a list of up to 9,999 more entry IDs of the folder, one zip of all of them. It takes `version_id` and `inline`. `url` uses the server's own address, and `path` is the same without it, for a page that came from the server. It stops working if the device that made it is revoked. This is not a sharing feature.
- `open_link` serves inline only the safe types in [platforms.md §3](platforms.md#3-browser), sandboxed; anything else is a download. PDFs are the exception to the sandbox, because browsers do not show them in one; scripts are still blocked.
- `create_directory` takes `path`, and creates missing parents. If the directory is there already, it is returned.
- `upload_file` takes the raw bytes as the body and the location as `?path=`, creating missing directories. To replace a file, pass its current hash as `base_content`. Without it, or if the file has changed since, the rules for `create` in [protocol.md §6.3](protocol.md#63-commit-rules) apply with the current time as `mtime`, so the old content is kept as a conflict copy.
- `list_versions` gives `current` (null for a deleted file) and `items`, the old ones, newest first. Each has its `number`, `saved_at`, `key_label` and `device_name` of who made it, `size`, and `restored_from` with a number if it was brought back. Numbers count the contents a file has had and never change. They skip versions that are gone ([storage.md §5](storage.md#5-old-versions-and-trash)).
- `move_entry` takes `parent_id`, `name` or both. If the name is taken, it answers `name_taken`.
- `delete_entry` on a directory that is not empty needs `recursive=true`, and then logs one event per entry.
- `restore_entry` brings back a deleted entry, and for a directory everything deleted with it. "With it" means within the two minutes before, because a device can need several batches. With `version_id` it makes an old version current, as a new version, and what was current becomes an old one. If the original name is taken, a conflict name is used. After retention it answers `gone`.
- `purge_entry` permanently removes a deleted entry's content before retention ends.

For sync clients, as specified in [protocol.md](protocol.md):

| Operation | Request | Who | Danger | Tool | Event |
|---|---|---|---|---|---|
| `stream_heads` | `GET /api/v1/stream` | any | read | no | none |
| `list_changes` | `GET /api/v1/folders/{folder_id}/changes` | viewer | read | no | `sync.pulled` |
| `submit_ops` | `POST /api/v1/folders/{folder_id}/ops` | editor, with a device token | high | no | `sync.pushed`, `file.*` |
| `list_wanted_contents` | `GET /api/v1/folders/{folder_id}/wanted` | editor | read | no | none |
| `report_status` | `PUT /api/v1/folders/{folder_id}/status` | viewer, with a device token | low | no | `device.issue` for new issues |
| `begin_uploads` | `POST /api/v1/folders/{folder_id}/uploads` | editor | low | no | none |
| `upload_blocks` | `POST /api/v1/folders/{folder_id}/blocks` | editor | low | no | none |
| `get_content` | `GET /api/v1/folders/{folder_id}/contents/{content_hash}` | viewer | read | no | `sync.pulled` |
| `fetch_contents` | `POST /api/v1/folders/{folder_id}/contents/fetch` | viewer | read | no | `sync.pulled` |

- `list_changes` takes `since` and `limit`.
- `list_wanted_contents` returns the hashes of damaged files the server wants a good copy of.
- `report_status` takes `cursor`, `state` (`ok`, `syncing`, `paused` or `stopped`), `reason` when stopped, `synced_at` (when it was last fully in step), `pending` (count and bytes) and `issues`, each with `issue`, `path` and `detail`.
- `begin_uploads`, `upload_blocks`, `get_content` and `fetch_contents` are described in [protocol.md §4](protocol.md#4-moving-data).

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
| `address` | from setup | The name or address other computers use, with a port if it is not 8443. Pairing links carry it, and the certificate covers it |
| `retention_days` | 30 | How long old versions and deleted files are kept; 1 to 3650. Versions saved close together [thin out earlier](storage.md#5-old-versions-and-trash) |
| `event_retention_days` | null | Null keeps events forever; otherwise at least 30 |
| `min_free_bytes` | 10 GB, or 5% of a disk under 200 GB | Below this much free space, purge the oldest versions, then refuse uploads |
| `scrub_interval_days` | 30 | How often every file is verified |
| `silent_after_days` | 3 | Log `device.silent` for a device not heard from for this long |
| `tls_names` | `[]` | Extra names and addresses for the certificate |
| `trusted_proxies` | `[]` | Addresses whose forwarded headers are believed |
| `mdns` | true | Announce the server on the local network |
| `chip_check` | on | Whether computers prove with their security chip which one they are: `off`, `on` for those that have one, or `required` ([keys.md §10](keys.md#10-security-chips)) |

Changes apply at once. A few things are needed before the API is up, so they are environment variables: `TROVE_DATA` (`/data`), `TROVE_LISTEN` (`0.0.0.0:8443`), `TROVE_SETUP_CODE`, `TROVE_PLAIN_HTTP` ([keys.md §7](keys.md#7-tls-and-trust)), `TROVE_BACKUP`, a directory to offer for backups that is not a disk of its own ([storage.md §8](storage.md#8-backup-and-restore)), and those in [away.md §6](away.md#6-settings-and-limits).

## 8. Error codes

| Code | Status | Meaning |
|---|---|---|
| `invalid_request` | 400 | Malformed or out of range; `message` names the field |
| `block_mismatch` | 400 | Block data does not match its hash |
| `unauthorized` | 401 | Missing, unknown, expired or revoked credential |
| `session_expired` | 401 | The hour since the computer proved itself is over; prove it again |
| `forbidden` | 403 | The credential is valid and lacks the scope or role |
| `device_token_required` | 403 | This operation needs a device token, not a key secret |
| `chip_required` | 403 | This server only accepts computers with a security chip |
| `chip_wrong` | 403 | Signed by another security chip than the one this computer was connected with |
| `code_required` | 403 | A code from the key owner's phone is needed first |
| `code_setup_required` | 403 | The super admin has to set up codes from a phone before the first sign-in |
| `code_wrong` | 403 | The code from the phone is wrong or too old |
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
| `unsupported_version` | 426 | The server does not have this version of the API ([protocol.md §12](protocol.md#12-versions)) |
| `rate_limited` | 429 | See `Retry-After` |
| `internal` | 500 | Logged as `server.error` with this `request_id` |
| `folder_missing` | 503 | The folder's disk is not there at the moment |
| `setup_required` | 503 | Finish first-run setup |
| `disk_full` | 507 | Uploads are refused until space is freed |

## 9. One source

Each operation is declared once in Rust, in a registry holding its name, method, path, permission, danger level, tool flag, summary, description and parameter types. The router is built from that registry, so a route cannot exist without an entry. The OpenAPI document, the tool manifest, `/mcp` and `/ai-guide` are generated from it at build time.

The OpenAPI document adds `x-trove-danger`, `x-trove-who` and `x-trove-tool` to each operation.

Once Phase 1 code exists, a CI test must compare the registry with the tables above, and fail if they differ.
