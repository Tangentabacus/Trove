-- Trove server schema, version 1. Times are Unix milliseconds. Hashes are 32-byte BLOBs.
-- See storage.md for behaviour. Each table lists what owns it.

CREATE TABLE meta (name TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;   -- schema_version, server_id
CREATE TABLE config (name TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID; -- JSON values; api.md §7

-- Identity (keys.md) -------------------------------------------------------------

CREATE TABLE key (
  key_id     TEXT PRIMARY KEY,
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

CREATE TABLE device (
  device_id    TEXT PRIMARY KEY,
  key_id       TEXT NOT NULL REFERENCES key,
  kind         TEXT NOT NULL CHECK (kind IN ('sync','browser','direct')),
  name         TEXT NOT NULL,
  token_hash   BLOB UNIQUE,                       -- NULL for kind 'direct'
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
CREATE INDEX device_key ON device (key_id);
CREATE UNIQUE INDEX device_direct ON device (key_id) WHERE kind = 'direct';

CREATE TABLE folder (
  folder_id  TEXT PRIMARY KEY,
  name       TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  deleted_at INTEGER
) WITHOUT ROWID;

CREATE TABLE access (
  folder_id TEXT NOT NULL REFERENCES folder,
  key_id    TEXT NOT NULL REFERENCES key,
  role      TEXT NOT NULL CHECK (role IN ('viewer','editor','owner')),
  PRIMARY KEY (folder_id, key_id)
) WITHOUT ROWID;
CREATE INDEX access_key ON access (key_id);

-- Files (protocol.md) ------------------------------------------------------------

CREATE TABLE chunk (
  hash       BLOB PRIMARY KEY,
  size       INTEGER NOT NULL CHECK (size BETWEEN 1 AND 4194304),
  state      TEXT NOT NULL DEFAULT 'ok' CHECK (state IN ('ok','corrupt')),
  unref_at   INTEGER                              -- when it last became unreferenced
) WITHOUT ROWID;
CREATE INDEX chunk_unref ON chunk (unref_at) WHERE unref_at IS NOT NULL;
CREATE INDEX chunk_corrupt ON chunk (hash) WHERE state = 'corrupt';

CREATE TABLE chunk_ref (                          -- versions in this folder that use this chunk
  hash      BLOB NOT NULL REFERENCES chunk,
  folder_id TEXT NOT NULL REFERENCES folder,
  count     INTEGER NOT NULL CHECK (count > 0),
  PRIMARY KEY (hash, folder_id)
) WITHOUT ROWID;

CREATE TABLE chunk_lease (
  hash       BLOB NOT NULL REFERENCES chunk,
  key_id     TEXT NOT NULL REFERENCES key,
  expires_at INTEGER NOT NULL,
  PRIMARY KEY (hash, key_id)
) WITHOUT ROWID;
CREATE INDEX chunk_lease_expiry ON chunk_lease (expires_at);

CREATE TABLE content (                            -- removed with its last version
  content_hash BLOB PRIMARY KEY,
  size         INTEGER NOT NULL,
  chunks       BLOB NOT NULL                      -- 32-byte hashes, concatenated in order
);

CREATE TABLE entry (                              -- rows are never deleted while the folder exists
  entry_id     TEXT PRIMARY KEY,
  folder_id    TEXT NOT NULL REFERENCES folder,
  parent_id    TEXT REFERENCES entry,             -- NULL = top level
  name         TEXT NOT NULL,
  name_key     TEXT NOT NULL,                     -- protocol.md §9
  type         TEXT NOT NULL CHECK (type IN ('file','dir')),
  version_id   TEXT REFERENCES version DEFERRABLE INITIALLY DEFERRED,  -- NULL for directories and purged files
  content_hash BLOB,                              -- kept on tombstones after purge
  size         INTEGER,
  mtime        INTEGER,
  rev          INTEGER NOT NULL UNIQUE,           -- seq of the last change
  deleted_at   INTEGER,
  CHECK ((type = 'file') = (content_hash IS NOT NULL))
) WITHOUT ROWID;
CREATE UNIQUE INDEX entry_name ON entry (folder_id, ifnull(parent_id, ''), name_key) WHERE deleted_at IS NULL;
CREATE INDEX entry_feed ON entry (folder_id, rev);
CREATE INDEX entry_parent ON entry (parent_id);

CREATE TABLE version (
  version_id     TEXT PRIMARY KEY,
  entry_id       TEXT NOT NULL REFERENCES entry,
  content_hash   BLOB NOT NULL REFERENCES content,
  mtime          INTEGER NOT NULL,
  seq            INTEGER NOT NULL,                -- change that made it current
  created_at     INTEGER NOT NULL,
  key_id         TEXT NOT NULL,
  device_id      TEXT NOT NULL,
  superseded_at  INTEGER                          -- NULL while current; set on replace or delete
) WITHOUT ROWID;
CREATE INDEX version_entry ON version (entry_id, seq);
CREATE INDEX version_content ON version (content_hash);
CREATE INDEX version_expiry ON version (superseded_at) WHERE superseded_at IS NOT NULL;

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
