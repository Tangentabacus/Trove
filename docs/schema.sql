-- Trove server schema, version 1. Times are Unix milliseconds. Hashes are 32-byte BLOBs.
-- See storage.md for behaviour. Each table lists what owns it.

CREATE TABLE meta (name TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;   -- schema_version, server_id
CREATE TABLE config (name TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID; -- JSON values; api.md §7

-- Identity (keys.md) -------------------------------------------------------------

CREATE TABLE key (
  key_id     TEXT PRIMARY KEY,                    -- 'key_server' is built in and has no secret
  label      TEXT NOT NULL,
  scopes     TEXT NOT NULL DEFAULT '[]',          -- JSON array
  created_at INTEGER NOT NULL,
  revoked_at INTEGER                              -- rows are never deleted
) WITHOUT ROWID;

CREATE TABLE key_secret (                         -- one row per secret a key has had
  secret_hash BLOB PRIMARY KEY,
  key_id      TEXT NOT NULL REFERENCES key,
  created_at  INTEGER NOT NULL,
  expires_at  INTEGER                             -- NULL = current; set when rolled or revoked
) WITHOUT ROWID;
CREATE UNIQUE INDEX key_secret_current ON key_secret (key_id) WHERE expires_at IS NULL;

-- Added after version 1 was in use. The server creates it when it is not there, and older servers ignore it.
CREATE TABLE IF NOT EXISTS key_request (          -- somebody lost their key; keys.md §3
  request_id  TEXT PRIMARY KEY,
  name        TEXT NOT NULL,                      -- as they typed it, so not to be believed
  code        TEXT NOT NULL,                      -- on their screen only; the approver has to ask them for it
  token_hash  BLOB NOT NULL UNIQUE,               -- what their browser holds to collect the new key
  ip          TEXT,
  created_at  INTEGER NOT NULL,
  expires_at  INTEGER NOT NULL,
  key_id      TEXT REFERENCES key,                -- set on approval
  approved_by TEXT REFERENCES key
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS deploy_code (          -- adds computers to a key, and does nothing else; keys.md §4
  key_id     TEXT PRIMARY KEY REFERENCES key,
  code_hash  BLOB NOT NULL UNIQUE,
  created_at INTEGER NOT NULL
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS key_setting (          -- what a person wants on all their computers; client.md §12
  key_id  TEXT NOT NULL REFERENCES key,
  name    TEXT NOT NULL,                          -- only the app knows what it means
  "on"    INTEGER NOT NULL,
  version INTEGER NOT NULL,                       -- grows with every change to any setting of the key
  PRIMARY KEY (key_id, name)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS key_look (             -- how a user is shown; keys.md §2
  key_id TEXT PRIMARY KEY REFERENCES key,
  color  TEXT,                                    -- NULL = one that follows from the key
  team   TEXT                                     -- the group it is in; a group is there while a key is in it
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS second_factor (        -- keys that are asked for a code from a phone; keys.md §11
  key_id     TEXT PRIMARY KEY REFERENCES key,
  secret     BLOB NOT NULL,                       -- shared with the authenticator app, so it cannot be a hash
  last_step  INTEGER NOT NULL,                    -- each code works once
  recovery   TEXT NOT NULL,                       -- JSON array of hashes
  created_at INTEGER NOT NULL
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS known_browser (        -- browsers that have shown a code and are not asked again
  token_hash BLOB PRIMARY KEY,
  key_id     TEXT NOT NULL REFERENCES key,
  expires_at INTEGER NOT NULL
) WITHOUT ROWID;

CREATE TABLE device (
  device_id    TEXT PRIMARY KEY,
  key_id       TEXT NOT NULL REFERENCES key,
  kind         TEXT NOT NULL CHECK (kind IN ('sync','browser','direct','library')),
  name         TEXT NOT NULL,
  token_hash   BLOB UNIQUE,                       -- NULL for 'direct' and 'library'
  added_by     TEXT REFERENCES device,            -- the device whose handoff code was used
  shared       INTEGER NOT NULL DEFAULT 0,        -- used by several people on one computer
  platform     TEXT,
  app_version  TEXT,
  created_at   INTEGER NOT NULL,
  last_seen_at INTEGER,
  last_ip      TEXT,
  silent_at    INTEGER,                           -- when device.silent was logged; cleared on contact
  expires_at   INTEGER,                           -- browser devices only
  revoked_at   INTEGER
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS device_chip (          -- the security chip that a computer is tied to; keys.md §10
  device_id  TEXT PRIMARY KEY REFERENCES device,
  public_key BLOB NOT NULL,                       -- a point on P-256, 65 bytes
  created_at INTEGER NOT NULL
) WITHOUT ROWID;

CREATE INDEX device_key ON device (key_id);
CREATE UNIQUE INDEX device_direct ON device (key_id) WHERE kind = 'direct';

CREATE TABLE folder (
  folder_id  TEXT PRIMARY KEY,
  name       TEXT NOT NULL,
  directory  TEXT NOT NULL,                       -- absolute, inside the library; does not change when renamed
  created_at INTEGER NOT NULL,
  removed_at INTEGER                              -- no longer synced; its files stay on disk
) WITHOUT ROWID;

CREATE UNIQUE INDEX folder_directory ON folder (directory) WHERE removed_at IS NULL;

CREATE TABLE access (
  folder_id TEXT NOT NULL REFERENCES folder,
  key_id    TEXT NOT NULL REFERENCES key,
  role      TEXT NOT NULL CHECK (role IN ('viewer','editor','owner')),
  PRIMARY KEY (folder_id, key_id)
) WITHOUT ROWID;
CREATE INDEX access_key ON access (key_id);

-- Also added later.
CREATE TABLE IF NOT EXISTS share (                -- a file or directory shared with one key; keys.md §2
  share_id   TEXT NOT NULL UNIQUE,                -- used by that key in place of a folder_id
  folder_id  TEXT NOT NULL REFERENCES folder,
  entry_id   TEXT NOT NULL,                       -- '' = the whole folder, without downloading
  key_id     TEXT NOT NULL REFERENCES key,
  role       TEXT NOT NULL CHECK (role IN ('viewer','editor','owner')),
  download   INTEGER NOT NULL,
  shared_by  TEXT NOT NULL REFERENCES key,
  created_at INTEGER NOT NULL,
  PRIMARY KEY (key_id, folder_id, entry_id)
) WITHOUT ROWID;

-- Files (protocol.md, storage.md) ------------------------------------------------

CREATE TABLE content (                            -- a file's bytes, described; removed when nothing refers to it
  content_hash BLOB PRIMARY KEY,
  size         INTEGER NOT NULL,
  blocks       BLOB NOT NULL                      -- 32-byte block hashes, concatenated in order
);

CREATE TABLE upload (                             -- contents being received, or received and not yet placed
  folder_id    TEXT NOT NULL REFERENCES folder,
  content_hash BLOB NOT NULL REFERENCES content,
  done         BLOB NOT NULL,                     -- one bit per block
  complete     INTEGER NOT NULL DEFAULT 0,        -- all blocks present and flushed to disk
  touched_at   INTEGER NOT NULL,
  PRIMARY KEY (folder_id, content_hash)
) WITHOUT ROWID;

CREATE TABLE block (                              -- where a folder already has a block, to avoid uploading it again
  folder_id    TEXT NOT NULL REFERENCES folder,
  hash         BLOB NOT NULL,
  content_hash BLOB NOT NULL REFERENCES content,
  position     INTEGER NOT NULL,
  PRIMARY KEY (folder_id, hash)
) WITHOUT ROWID;
CREATE INDEX block_content ON block (content_hash);

CREATE TABLE entry (                              -- the index; rows stay as tombstones while the folder exists
  entry_id     TEXT PRIMARY KEY,
  folder_id    TEXT NOT NULL REFERENCES folder,
  parent_id    TEXT REFERENCES entry,             -- NULL = top level
  name         TEXT NOT NULL,
  name_key     TEXT NOT NULL,                     -- protocol.md §9
  type         TEXT NOT NULL CHECK (type IN ('file','dir')),
  content_hash BLOB,                              -- kept on tombstones, when its content row is gone
  size         INTEGER,
  mtime        INTEGER,
  lost_at      INTEGER,                           -- rev of the last change on the server's disk that destroyed content
  rev          INTEGER NOT NULL UNIQUE,           -- seq of the last change
  deleted_at   INTEGER,
  CHECK ((type = 'file') = (content_hash IS NOT NULL))
) WITHOUT ROWID;
CREATE UNIQUE INDEX entry_name ON entry (folder_id, ifnull(parent_id, ''), name_key) WHERE deleted_at IS NULL;
CREATE INDEX entry_feed ON entry (folder_id, rev);
CREATE INDEX entry_parent ON entry (parent_id);
CREATE INDEX entry_content ON entry (content_hash);

CREATE TABLE library (                            -- the engine's `base` for the server's own disk (protocol.md §7.1)
  entry_id     TEXT PRIMARY KEY REFERENCES entry,
  folder_id    TEXT NOT NULL REFERENCES folder,
  parent_id    TEXT,
  name         TEXT NOT NULL,
  name_key     TEXT NOT NULL,
  type         TEXT NOT NULL CHECK (type IN ('file','dir')),
  content_hash BLOB,
  size         INTEGER,
  mtime_ns     INTEGER,
  change_ns    INTEGER,                           -- the file system's own change time
  file_id      BLOB,
  verified_at  INTEGER,                           -- last scrub
  damaged      INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;
CREATE INDEX library_place ON library (folder_id, ifnull(parent_id, ''), name_key);
CREATE INDEX library_file ON library (file_id);
CREATE INDEX library_content ON library (content_hash);
CREATE INDEX library_verified ON library (verified_at);

CREATE TABLE version (                            -- replaced or deleted files kept in .trove/versions/<version_id>
  version_id    TEXT PRIMARY KEY,
  entry_id      TEXT NOT NULL REFERENCES entry,
  content_hash  BLOB NOT NULL REFERENCES content,
  mtime         INTEGER NOT NULL,
  seq           INTEGER NOT NULL,                 -- change that had made it current
  placed        INTEGER NOT NULL DEFAULT 0,       -- 1 once the file is in versions/; until then it is still elsewhere
  key_id        TEXT NOT NULL,                    -- who had made it current
  device_id     TEXT NOT NULL,
  superseded_at INTEGER NOT NULL
) WITHOUT ROWID;
CREATE INDEX version_entry ON version (entry_id, seq);
CREATE INDEX version_content ON version (content_hash);
CREATE INDEX version_expiry ON version (superseded_at);
CREATE INDEX version_unplaced ON version (entry_id) WHERE placed = 0;

CREATE TABLE change (                             -- append-only
  seq          INTEGER PRIMARY KEY AUTOINCREMENT,
  tag          BLOB NOT NULL,                     -- 4 random bytes, part of the cursor
  folder_id    TEXT NOT NULL,
  entry_id     TEXT NOT NULL,
  kind         TEXT NOT NULL CHECK (kind IN ('create','modify','delete','rename','move','restore')),
  parent_id    TEXT,                              -- state after the change
  name         TEXT NOT NULL,
  content_hash BLOB,
  at           INTEGER NOT NULL,
  key_id       TEXT NOT NULL,
  device_id    TEXT NOT NULL
);
CREATE INDEX change_entry ON change (entry_id, seq);

CREATE TABLE IF NOT EXISTS admin_change (         -- changes by a key that was an admin's then; storage.md §5
  seq INTEGER PRIMARY KEY REFERENCES change
) WITHOUT ROWID;

-- Also added later: mass changes that wait for an answer; protocol.md §6.5.
CREATE TABLE IF NOT EXISTS hold (
  hold_id    TEXT PRIMARY KEY,
  folder_id  TEXT NOT NULL REFERENCES folder,
  device_id  TEXT NOT NULL REFERENCES device,
  kind       TEXT NOT NULL,                       -- 'damaged', 'changed' or 'deleted'
  since_seq  INTEGER NOT NULL,                    -- the last change before it began
  created_at INTEGER NOT NULL,
  allowed    INTEGER,                             -- the answer; NULL until there is one
  seen_at    INTEGER                              -- when the device sent something again after the answer
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS hold_item (
  hold_id      TEXT NOT NULL REFERENCES hold,
  entry_id     TEXT NOT NULL REFERENCES entry,
  content_hash BLOB,                              -- what the device wants it to have; NULL to delete it
  passed       INTEGER NOT NULL,                  -- 1 if it was done before the mass change was noticed
  PRIMARY KEY (hold_id, entry_id)
) WITHOUT ROWID;

CREATE TABLE device_folder (                      -- sync state of one device in one folder
  device_id      TEXT NOT NULL REFERENCES device,
  folder_id      TEXT NOT NULL REFERENCES folder,
  last_batch     INTEGER NOT NULL DEFAULT 0,
  batch_hash     BLOB,                            -- BLAKE3 of the request body
  batch_response BLOB,                            -- stored response, returned on replay
  cursor         TEXT NOT NULL DEFAULT '0',       -- last applied, as reported by the device
  status         TEXT NOT NULL DEFAULT '{}',      -- JSON; api.md §6 report_status
  reported_at    INTEGER,
  PRIMARY KEY (device_id, folder_id)
) WITHOUT ROWID;

CREATE TABLE request_done (                       -- api.md §1, safe retries; pruned after 7 days
  key_id       TEXT NOT NULL REFERENCES key,
  request_ulid TEXT NOT NULL,
  request_hash BLOB NOT NULL,                     -- BLAKE3 of method, path, query and body
  status       INTEGER NOT NULL,
  response     BLOB NOT NULL,                     -- secrets removed
  at           INTEGER NOT NULL,
  PRIMARY KEY (key_id, request_ulid)
) WITHOUT ROWID;
CREATE INDEX request_done_at ON request_done (at);

-- Also added later: what each key sent and received; live.md. Kept for 31 days.
CREATE TABLE IF NOT EXISTS usage (
  hour     INTEGER NOT NULL,                      -- hours since 1970
  key_id   TEXT NOT NULL,
  upload   INTEGER NOT NULL,                      -- bytes of files sent to the server
  download INTEGER NOT NULL,
  changes  INTEGER NOT NULL,                      -- files and directories changed
  PRIMARY KEY (hour, key_id)
) WITHOUT ROWID;

-- Audit (events.md) --------------------------------------------------------------

CREATE TABLE event (                              -- never updated
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  at          INTEGER NOT NULL,
  type        TEXT NOT NULL,
  result      TEXT NOT NULL CHECK (result IN ('ok','denied','failed','superseded')),
  operation   TEXT,
  key_id      TEXT,
  key_label   TEXT,
  device_id   TEXT,
  device_name TEXT,
  folder_id   TEXT,
  folder_name TEXT,
  entry_id    TEXT,
  path        TEXT,
  seq         INTEGER,
  ip          TEXT,
  request_id  TEXT,
  message     TEXT NOT NULL,
  data        TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX event_at     ON event (at);
CREATE INDEX event_key    ON event (key_id, id);
CREATE INDEX event_device ON event (device_id, id);
CREATE INDEX event_folder ON event (folder_id, id);
CREATE INDEX event_entry  ON event (entry_id, id);
CREATE INDEX event_type   ON event (type, id);
