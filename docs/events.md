# Event log

The log answers "what happened, who did it, from which device, and did it work?" It is append-only and kept forever by default.

## 1. The record

```json
{
  "id": 90211,
  "at": "2026-12-29T08:47:45.120Z",
  "type": "file.deleted",
  "result": "ok",
  "operation": "submit_ops",
  "key_id": "key_01J…",
  "key_label": "Sam",
  "device_id": "dev_01J…",
  "device_name": "sam-laptop",
  "folder_id": "fld_01H…",
  "folder_name": "Family",
  "entry_id": "ent_01G…",
  "path": "/Taxes/2025/return.pdf",
  "seq": 5140,
  "ip": "192.168.1.23",
  "request_id": "req_01J…",
  "message": "Sam deleted /Taxes/2025/return.pdf in Family from sam-laptop",
  "data": { "entry_type": "file", "size": 48211, "content_hash": "d992…", "recoverable_until": "2027-01-28T08:47:45.120Z" }
}
```

| Field | Notes |
|---|---|
| `id` | Increasing. Also the paging position |
| `at` | Server clock |
| `type` | From §3 |
| `result` | `ok`, `denied` (not allowed), `failed` (an error), `superseded` (a sync operation that lost to newer state) |
| `operation` | The API operation that caused it; null for the server's own work |
| `key_id`, `device_id` | Who. Null only for the server's own work and for failed sign-ins |
| `key_label`, `device_name`, `folder_name`, `path` | As they were at that moment, so old events stay readable after renames |
| `folder_id`, `entry_id`, `seq` | Null where they do not apply |
| `ip`, `request_id` | `request_id` is also in the API response |
| `message` | One plain English sentence. For people and language models; programs should not parse it |
| `data` | Extra fields for the type (§3) |

Secrets never appear. Values under `data` only gain fields over time.

## 2. Guarantees

- **Mutations and their events commit together.** If the event cannot be written, the mutation does not happen.
- **Everything is attributed.** Each mutation carries key, device, time and result. A change made directly on the server's disk is attributed to the built-in key "Server" and device "Server disk", because the operating system does not say which program made it.
- **Refusals are logged too**, as `auth.denied`.
- **Sync traffic is summarised.** Calls to `begin_uploads`, `upload_blocks`, `get_content`, `fetch_contents`, `list_changes`, `list_wanted_contents`, `report_status` and `stream_heads` do not get an event each. What they achieve is logged as `file.*`, `sync.pushed` and `sync.pulled`.
- **Every other authenticated call is logged**, either by its own event or as `api.called`.
- **Append-only** is enforced by the server's code and by having no API to change or delete events. Someone with access to the data directory can alter the file; the log is not tamper-proof against them.

`event_retention_days` is null, meaning forever. If it is set, older events are pruned daily. Expect roughly 0.5 KB per event, so ten million events take about 5 GB.

## 3. Event types

### Sign-in

| Type | When | `data` |
|---|---|---|
| `auth.used` | A device appears from a new address, or after an hour's silence | `credential` (`key` or `device`) |
| `auth.denied` | A credential or permission check failed | `reason` (`unknown`, `checksum`, `revoked`, `expired`, `setup_code`, `scope`, `role`, `code`: a wrong code from a phone, or `chip`: the token of a computer without its security chip), `count`, `needed` |
| `auth.super` | The super admin signed in, or got a new key on the server itself | `how` (`page` or `command`) |

### Keys and devices

| Type | When | `data` |
|---|---|---|
| `key.created` | Including the first key, from setup or the command line | `target_key_id`, `scopes`, `access` |
| `key.updated` | Label, scopes, color or group changed | `target_key_id`, `before`, `after` |
| `key.deploy_link` | | `target_key_id`, `on` |
| `key.code` | Codes from a phone were turned on or off | `target_key_id`, `on` |
| `key.rolled` | | `target_key_id`, `grace_until`, `devices_revoked` |
| `key.requested` | Somebody without a key asked for a new one | `request_id`, `name` |
| `key.request_approved` | An admin confirmed who it is | `request_id`, `target_key_id` |
| `key.request_dismissed` | An admin refused it | `request_id`, `name` |
| `key.revoked` | | `target_key_id`, `devices_revoked` |
| `device.registered` | | `added_by` (a device, if a handoff was used), `kind`, `shared`, `platform`, `app_version`, `deployed` (with the link for many computers) |
| `device.updated` | Renamed | `target_device_id`, `before`, `after` |
| `device.revoked` | One per device, also when caused by a key | `target_device_id`, `cause` |
| `device.chip` | A computer was tied to its security chip, or an admin reset that | `target_device_id`, `on` |
| `device.issue` | A device reported a new problem | `issue`, `detail` |
| `device.silent` | A `sync` device has not been heard from for `silent_after_days`. Once per silence | `target_device_id`, `last_seen_at`, `pending` |

`key_id` is always who acted. The key acted upon is `target_key_id`.

### Folders and access

| Type | When | `data` |
|---|---|---|
| `folder.created` | | `directory`, `adopted` |
| `folder.updated` | Renamed | `before`, `after` |
| `folder.removed` | No longer synced; files stay | |
| `folder.missing` | The directory or its disk is not there, so the folder has stopped | `directory` |
| `folder.found` | It is back | `directory` |
| `folder.held` | A mass change by one computer waits for an answer | `hold_id`, `kind` |
| `folder.answered` | Somebody let it through or undid it | `hold_id`, `kind`, `answer`, `files` |
| `folder.rewound` | Put back to an earlier time, in full or one directory | `at`, `undo_at`, `changed`, `deleted`, `moved`, `added`, `directories`, `added_directories`, `older`, `not_recoverable`, `removed_added` |
| `access.set` | Role granted or changed | `target_key_id`, `before`, `after` |
| `access.removed` | | `target_key_id`, `before` |
| `share.set` | One file or directory was shared, or that was changed | `target_key_id`, `before`, `after` |
| `share.removed` | | `target_key_id`, `before` |

### Files

These cover directories too; `data.entry_type` says which. All carry `entry_type`, and for files `size` and `content_hash`.

| Type | When | Extra `data` |
|---|---|---|
| `file.created` | | |
| `file.modified` | | `previous_hash`, `previous_size` |
| `file.renamed` | Same directory | `from` |
| `file.moved` | Different directory | `from` |
| `file.deleted` | | `recoverable_until`, null if deleted directly on the server's disk |
| `file.restored` | From trash, from an old version, or by a newer edit | `cause` (`request`, `version`, `edit`, `child`, `rewind`) |
| `file.conflict` | Two contents competed. Written in addition to the events for the files themselves | `winner`, `loser` (each `key_id`, `device_id`, `mtime`, `content_hash`), `copy_id`, `copy_path` |
| `file.downloaded` | Through `download_file` or `open_link`, not by sync | `version_id` |
| `file.purged` | Content permanently removed | `cause` (`retention`, `thinned`, `request`, `space`), `versions`, `bytes` |

What an admin changes in a folder where its key has no role to do so says "as an admin" in `message` and has `as_admin: true` in `data`.

A `delete` or `move` that is superseded is logged under `file.deleted`, `file.moved` or `file.renamed` with result `superseded` and `data.reason`. A rejected operation is logged under the type it would have had, with result `failed`.

### Sync

| Type | When | `data` |
|---|---|---|
| `sync.pushed` | Each batch | `batch`, `counts` by result status |
| `sync.pulled` | At most once a minute per device and folder, if anything was sent | `entries`, `files`, `bytes`, `cursor` |
| `sync.reconciled` | A device's cursor was refused | `cursor` |

### Server and settings

| Type | When | `data` |
|---|---|---|
| `api.called` | An authenticated call with no other event | `status`, `query` |
| `config.updated` | | `before`, `after` |
| `server.started` | | `version`, `clean_shutdown` |
| `server.stopped` | | |
| `server.snapshot` | Backup snapshot written | `bytes`, `ms` |
| `server.backup` | Files copied to the backup, or that failed | `target`, `copied`, `files`, `bytes`, `left_out`, `ms` or `detail` |
| `server.backup_checked` | Part of the backup was read back | `files`, `bytes`, `damaged` or `detail` |
| `server.restored` | The database, or the files of a folder, came back from the backup | `target`, or for a folder `files`, `earlier`, `missing`, `directory` |
| `server.scrub` | Verification finished | `files`, `damaged`, `ms` |
| `server.file_damaged` | The disk damaged a file; it is withheld until a good copy arrives | `content_hash` |
| `server.file_healed` | | `content_hash` |
| `server.disk_low` | Once when entered, and daily while it lasts | `free_bytes` |
| `server.alert` | People were told about problems, or that failed. A way that keeps failing is logged once | `ways` (`email`, `phone`), `titles` |
| `server.error` | Internal error | `detail` |

## 4. Who sees what

One endpoint, `list_events`, serves two views.

- **Whole log**: keys with `audit.read` or `admin`.
- **Own view**: every other key. It contains events where the caller's key acted, was the target or owns the device, plus every `file.*`, `folder.*` and `access.*` event in folders the key can read now. When another key acted, `ip` is null. For folders the key cannot read as a whole, events about a file or directory have no `folder_id` and `folder_name`, `path` and `message` leave out the folder and the directories, and `data` is empty, so that a share does not give away what it is in.

The own view includes other people's actions in shared folders on purpose. "Why is my file gone?" is often answered by someone else's delete.

## 5. Queries

Filters combine with AND. They apply equally to `list_events` and `export_events`.

| Parameter | Matches |
|---|---|
| `key_id`, `device_id`, `folder_id`, `entry_id` | Exactly. `key_id` and `device_id` also match the target |
| `type` | A type, or a group such as `file.*`. Repeatable, combined with OR |
| `result` | Exactly. Repeatable |
| `since`, `until` | `at`, from inclusive to exclusive |
| `q` | Text within `path` or `message`, ignoring ASCII case |
| `limit` | 1 to 1,000; default 100 |
| `before` | Only events with a lower `id`, for paging |

Results are newest first. `next_before` in the response is the value for the next page, or null.

`q` scans, newest first. A request stops after 2 seconds and returns what it found with a `next_before`, so a rare term in a huge log takes several calls and never stalls the server.

**Export** streams every match with no limit. `format=ndjson` gives one record per line. `format=csv` has the fields of §1 in order, with `data` as JSON text. Cells beginning with `=`, `+`, `-` or `@` are prefixed with an apostrophe, because a spreadsheet would otherwise run a file name as a formula.

## 6. "Why is my file gone?"

`GET /api/v1/events?folder_id=…&q=return.pdf&type=file.*`

| Newest event | Answer |
|---|---|
| `file.deleted` | Who and which device, and how long it can be restored. For "Server disk", check devices for a kept copy |
| `file.moved` or `file.renamed` | Where it is now |
| `file.conflict` | It exists as a conflict copy; see `copy_path` |
| `file.purged` | With cause `thinned`, only versions in between are gone and the file is not affected. Otherwise it passed the retention period, or space ran out |
| Nothing | It never reached the server. Check the device's issues with `list_devices` |

## 7. The client's own log

The client keeps a local rolling log in the same record format: 5 files of 2 MB. It covers what the server cannot see, such as failed connections. The tray shows recent entries from it and links to the full log ([keys.md §5](keys.md#5-the-dashboard)).
