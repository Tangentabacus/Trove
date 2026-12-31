//! Writing the event log (docs/events.md).

use crate::error::Result;
use rusqlite::{Connection, params};
use serde_json::{Value, json};

/// Every event type and when it is logged.
pub const TYPES: &[(&str, &str)] = &[
    ("auth.used", "A device appeared from a new address, or after an hour's silence"),
    ("auth.denied", "A credential or permission check failed"),
    ("auth.super", "The super admin signed in, or got a new key on the server itself"),
    ("key.created", "A key was created"),
    ("key.updated", "A key's label, scopes, color or group changed"),
    ("key.deploy_link", "The link that connects many computers to a key was made or ended"),
    ("key.code", "Codes from a phone were turned on or off for a key"),
    ("key.rolled", "A key's secret was replaced"),
    ("key.requested", "Somebody without a key asked for a new one"),
    ("key.request_approved", "An admin confirmed who asked for a new key"),
    ("key.request_dismissed", "An admin refused a request for a new key"),
    ("key.revoked", "A key was ended for good"),
    ("device.registered", "A device was added to a key"),
    ("device.updated", "A device was renamed"),
    ("device.revoked", "A device was cut off"),
    ("device.chip", "A computer was tied to its security chip, or an admin reset that"),
    ("device.issue", "A device reported something it cannot sync"),
    ("device.silent", "A device has not been heard from for silent_after_days"),
    ("folder.created", "A folder was created, or an existing directory adopted"),
    ("folder.updated", "A folder was renamed"),
    ("folder.removed", "A folder is no longer synced; its files stay"),
    ("folder.missing", "A folder's directory or disk is not there, so it has stopped"),
    ("folder.found", "A missing folder is back"),
    (
        "folder.held",
        "A computer changed or deleted very many files at once, so that part waits for an answer",
    ),
    ("folder.answered", "Somebody said what is to become of the held changes"),
    ("folder.rewound", "A folder or directory was put back to how it was at an earlier time"),
    ("access.set", "A role was granted or changed"),
    ("access.removed", "A role was taken away"),
    ("share.set", "A file or directory was shared with a key, or that was changed"),
    ("share.removed", "A file or directory is no longer shared with a key"),
    ("file.created", "A file or directory was created"),
    ("file.modified", "A file's content changed"),
    ("file.renamed", "Renamed within the same directory"),
    ("file.moved", "Moved to another directory"),
    ("file.deleted", "Deleted"),
    ("file.restored", "Brought back from trash or an old version, or by a newer edit"),
    ("file.conflict", "Two contents competed; both were kept"),
    ("file.downloaded", "Downloaded by a person or program, not by sync"),
    ("file.purged", "Content permanently removed"),
    ("sync.pushed", "A device sent a batch of changes"),
    ("sync.pulled", "A device received changes or files; at most once a minute"),
    ("sync.reconciled", "A device's cursor was refused, so it starts over"),
    ("api.called", "An authenticated call with no other event"),
    ("config.updated", "Settings changed"),
    ("server.started", "The server started"),
    ("server.stopped", "The server stopped"),
    ("server.snapshot", "A backup snapshot of the database was written"),
    ("server.backup", "The files were copied to the backup, or that failed"),
    ("server.backup_checked", "Part of the backup was read back, to see that it can be restored"),
    ("server.restored", "The database, or the files of a folder, were brought back from the backup"),
    ("server.scrub", "Verification of the library finished"),
    ("server.file_damaged", "The disk damaged a file; it is withheld until a good copy arrives"),
    ("server.file_healed", "A damaged file was replaced by a good copy"),
    ("server.disk_low", "Free space is below the limit, so uploads are refused"),
    ("server.alert", "People were told about problems by email or phone, or that failed"),
    ("server.error", "Internal error"),
];

/// Who is acting, as recorded in every event.
#[derive(Clone, Debug, Default)]
pub struct Actor {
    pub key_id: Option<String>,
    pub key_label: Option<String>,
    pub device_id: Option<String>,
    pub device_name: Option<String>,
    pub ip: Option<String>,
    pub request_id: Option<String>,
    pub operation: Option<&'static str>,
}

impl Actor {
    /// The server's own work.
    pub fn none() -> Actor {
        Actor::default()
    }
    /// Changes found on the server's disk.
    pub fn library() -> Actor {
        Actor {
            key_id: Some(crate::db::SERVER_KEY.into()),
            key_label: Some("Server".into()),
            device_id: Some(crate::db::LIBRARY_DEVICE.into()),
            device_name: Some("Server disk".into()),
            ..Actor::default()
        }
    }
    pub fn is_library(&self) -> bool {
        self.device_id.as_deref() == Some(crate::db::LIBRARY_DEVICE)
    }
    pub fn label(&self) -> &str {
        self.key_label.as_deref().unwrap_or("Someone")
    }
    /// "from sam-laptop", or nothing.
    pub fn from(&self) -> String {
        match &self.device_name {
            Some(d) if Some(d) != self.key_label.as_ref() => format!(" from {d}"),
            _ => String::new(),
        }
    }
}

pub struct Event {
    pub kind: &'static str,
    pub result: &'static str,
    pub folder: Option<(String, String)>,
    pub entry_id: Option<String>,
    pub path: Option<String>,
    pub seq: Option<i64>,
    pub message: String,
    pub data: Value,
}

impl Event {
    pub fn new(kind: &'static str, message: impl Into<String>) -> Event {
        debug_assert!(TYPES.iter().any(|t| t.0 == kind), "{kind} is not in the list");
        Event {
            kind,
            result: "ok",
            folder: None,
            entry_id: None,
            path: None,
            seq: None,
            message: message.into(),
            data: json!({}),
        }
    }
    pub fn result(mut self, r: &'static str) -> Event {
        self.result = r;
        self
    }
    pub fn data(mut self, d: Value) -> Event {
        self.data = d;
        self
    }
    pub fn folder(mut self, id: &str, name: &str) -> Event {
        self.folder = Some((id.into(), name.into()));
        self
    }
    pub fn insert(&self, c: &Connection, at: i64, who: &Actor) -> Result<()> {
        let mut q = c.prepare_cached(
            "INSERT INTO event (at, type, result, operation, key_id, key_label, device_id, device_name, folder_id,
             folder_name, entry_id, path, seq, ip, request_id, message, data)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)",
        )?;
        let (fid, fname) = self.folder.as_ref().map(|(a, b)| (a, b)).unzip();
        q.execute(params![
            at,
            self.kind,
            self.result,
            who.operation,
            who.key_id,
            who.key_label,
            who.device_id,
            who.device_name,
            fid,
            fname,
            self.entry_id,
            self.path,
            self.seq,
            who.ip,
            who.request_id,
            self.message,
            self.data.to_string()
        ])?;
        Ok(())
    }
}
