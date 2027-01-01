//! The registry: every operation, declared once (docs/api.md §9). The router, the OpenAPI document, the
//! tool manifest, `/mcp` and `/ai-guide` are all made from it.

use crate::{
    alerts,
    app::App,
    auth::{Caller, Who},
    away,
    backup::api as backup,
    chip, codes,
    config::ChipCheck,
    db::Tx,
    error::{ApiError, Result},
    event::Actor,
    events, files, folders, guard, guide,
    http::{Body, Response},
    keys, mcp, meter, rewind, setup, shares, status, stream, superadmin, transfer,
};
use rusqlite::Connection;
use serde_json::{Map, Value, json};
use std::{future::Future, pin::Pin, sync::Arc};
use trove_core::hash::Hash;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Danger {
    Read,
    Low,
    High,
}

impl Danger {
    pub fn as_str(self) -> &'static str {
        ["read", "low", "high"][self as usize]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum At {
    Path,
    Query,
    Body,
}

#[derive(Clone, Copy, Debug)]
pub enum Type {
    Text,
    Whole(i64, i64),
    Flag,
    Time,
    ContentHash,
    OneOf(&'static [&'static str]),
    /// One or more texts. In a query the name may repeat.
    Texts,
    Scopes,
    Access,
    /// Checked by the handler; holds its JSON schema.
    Json(&'static str),
}

#[derive(Clone, Copy, Debug)]
pub struct Param {
    pub name: &'static str,
    pub at: At,
    pub ty: Type,
    pub need: bool,
    /// May also be null, to clear it or to mean the top level.
    pub null: bool,
    pub about: &'static str,
}

const fn p(name: &'static str, about: &'static str) -> Param {
    Param { name, at: At::Path, ty: Type::Text, need: true, null: false, about }
}
const fn q(name: &'static str, ty: Type, about: &'static str) -> Param {
    Param { name, at: At::Query, ty, need: false, null: false, about }
}
const fn b(name: &'static str, ty: Type, about: &'static str) -> Param {
    Param { name, at: At::Body, ty, need: false, null: false, about }
}
impl Param {
    const fn need(mut self) -> Param {
        self.need = true;
        self
    }
    const fn or_null(mut self) -> Param {
        self.null = true;
        self
    }
}

/// One request, with its parameters checked.
pub struct Call {
    pub app: Arc<App>,
    pub op: &'static Operation,
    /// `None` only for public operations.
    pub who: Option<Caller>,
    pub actor: Actor,
    pub args: Map<String, Value>,
    pub now: i64,
    /// Set when the request names a share instead of a folder. `folder_id` is the real folder by then.
    pub scope: Option<shares::Scope>,
    /// It used up a code from the super admin's phone.
    pub coded: bool,
}

impl Call {
    pub fn who(&self) -> &Caller {
        self.who.as_ref().expect("only public operations have no caller")
    }
    pub fn has(&self, name: &str) -> bool {
        self.args.contains_key(name)
    }
    pub fn text(&self, name: &str) -> Option<&str> {
        self.args.get(name).and_then(Value::as_str)
    }
    /// A required text. Validation has made sure that it is there.
    pub fn need(&self, name: &str) -> &str {
        self.text(name).unwrap_or_default()
    }
    pub fn whole(&self, name: &str) -> Option<i64> {
        self.args.get(name).and_then(Value::as_i64)
    }
    pub fn flag(&self, name: &str) -> bool {
        self.args.get(name).and_then(Value::as_bool).unwrap_or(false)
    }
    pub fn hash(&self, name: &str) -> Option<Hash> {
        self.text(name).and_then(|h| h.parse().ok())
    }
    pub fn time(&self, name: &str) -> Option<i64> {
        self.text(name).and_then(trove_core::time::parse)
    }
    pub fn texts(&self, name: &str) -> Vec<&str> {
        match self.args.get(name) {
            Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).collect(),
            Some(Value::String(s)) => vec![s],
            _ => vec![],
        }
    }
}

pub type Later<T> = Pin<Box<dyn Future<Output = Result<T>> + Send>>;

#[derive(Clone, Copy)]
pub enum Run {
    Read(fn(&Call, &Connection) -> Result<Value>),
    Write(fn(&Call, &mut Tx) -> Result<Value>),
    /// Handles its own body and response.
    Raw(fn(Call, Body) -> Later<Response>),
}

pub struct Operation {
    pub name: &'static str,
    pub method: &'static str,
    pub path: &'static str,
    pub who: Who,
    pub danger: Danger,
    pub tool: bool,
    pub event: &'static str,
    pub about: &'static str,
    /// What comes back, in words.
    pub returns: &'static str,
    pub params: &'static [Param],
    pub run: Run,
}

impl Operation {
    pub fn title(&self) -> String {
        let mut t = self.name.replace('_', " ");
        t[..1].make_ascii_uppercase();
        t
    }
    /// Whether calls appear in the log one by one when nothing else does.
    pub fn logged(&self) -> bool {
        self.event != "none" && !self.event.starts_with("sync.") && !self.event.starts_with("device.issue")
    }
    /// Whether `Idempotency-Key` has a meaning here.
    pub fn repeatable(&self) -> bool {
        self.danger != Danger::Read
            && !matches!(self.event, "none" | "device.issue")
            && self.name != "submit_ops"
            && self.name != "mcp"
    }

    /// Checks parameters against their declarations. Texts from a query are read as what they stand for.
    pub fn check(&self, given: Map<String, Value>) -> Result<Map<String, Value>> {
        let mut out = Map::new();
        for (name, v) in given {
            let Some(d) = self.params.iter().find(|d| d.name == name) else {
                let known: Vec<_> = self.params.iter().map(|d| d.name).collect();
                let hint = if known.is_empty() {
                    "It takes none.".into()
                } else {
                    format!("It takes: {}.", known.join(", "))
                };
                return Err(ApiError::invalid(format!("{} has no parameter {name:?}", self.name)).hint(hint));
            };
            if v.is_null() && !d.null {
                continue;
            }
            out.insert(name, if v.is_null() { v } else { d.read(v)? });
        }
        match self.params.iter().find(|d| {
            // Raw operations read their own bodies.
            d.need && !out.contains_key(d.name) && !(d.at == At::Body && matches!(self.run, Run::Raw(_)))
        }) {
            Some(d) => Err(ApiError::invalid(format!("{} is missing: {}", d.name, d.about))),
            None => Ok(out),
        }
    }
}

impl Param {
    fn read(&self, v: Value) -> Result<Value> {
        let bad = |what: &str| Err(ApiError::invalid(format!("{} must be {what}", self.name)));
        match self.ty {
            Type::Text => match v {
                Value::String(s) if !s.contains('\0') => Ok(Value::String(s)),
                _ => bad("a text"),
            },
            Type::Whole(min, max) => {
                let n = v.as_i64().or_else(|| v.as_str()?.parse().ok());
                match n.filter(|n| (min..=max).contains(n)) {
                    Some(n) => Ok(n.into()),
                    None => bad(&format!("a whole number from {min} to {max}")),
                }
            }
            Type::Flag => match (&v, v.as_str()) {
                (Value::Bool(_), _) => Ok(v),
                (_, Some("true" | "1")) => Ok(true.into()),
                (_, Some("false" | "0")) => Ok(false.into()),
                _ => bad("true or false"),
            },
            Type::Time => match v.as_str().and_then(trove_core::time::parse) {
                Some(_) => Ok(v),
                None => bad("a time such as 2026-12-29T08:00:00Z"),
            },
            Type::ContentHash => match v.as_str().map(str::parse::<Hash>) {
                Some(Ok(_)) => Ok(v),
                _ => bad("a content hash of 64 hexadecimal digits"),
            },
            Type::OneOf(list) => match v.as_str() {
                Some(s) if list.contains(&s) => Ok(v),
                _ => bad(&format!("one of {}", list.join(", "))),
            },
            Type::Texts | Type::Scopes => {
                let list = match v {
                    Value::String(s) => vec![Value::String(s)],
                    Value::Array(a) if a.iter().all(Value::is_string) => a,
                    _ => return bad("a list of texts"),
                };
                if matches!(self.ty, Type::Scopes)
                    && let Some(s) =
                        list.iter().filter_map(Value::as_str).find(|s| !crate::auth::SCOPES.contains(s))
                {
                    return bad(&format!("a list of {}; {s:?} is not one", crate::auth::SCOPES.join(", ")));
                }
                Ok(list.into())
            }
            Type::Access => {
                let ok = v.as_array().is_some_and(|a| {
                    a.iter().all(|x| {
                        x["folder_id"].is_string()
                            && x["role"].as_str().is_some_and(|r| crate::auth::ROLES.contains(&r))
                    })
                });
                if ok { Ok(v) } else { bad("a list of {folder_id, role}, with role viewer, editor or owner") }
            }
            Type::Json(_) => Ok(v),
        }
    }

    pub fn schema(&self) -> Value {
        let mut s = match self.ty {
            Type::Text => json!({"type": "string"}),
            Type::Whole(min, max) if max == i64::MAX => json!({"type": "integer", "minimum": min}),
            Type::Whole(min, max) => json!({"type": "integer", "minimum": min, "maximum": max}),
            Type::Flag => json!({"type": "boolean"}),
            Type::Time => json!({"type": "string", "format": "date-time"}),
            Type::ContentHash => json!({"type": "string", "pattern": "^[0-9a-f]{64}$"}),
            Type::OneOf(list) => json!({"type": "string", "enum": list}),
            Type::Texts => json!({"type": "array", "items": {"type": "string"}}),
            Type::Scopes => {
                json!({"type": "array", "items": {"type": "string", "enum": crate::auth::SCOPES}})
            }
            Type::Access => json!({"type": "array", "items": {"type": "object", "properties": {
                "folder_id": {"type": "string"}, "role": {"type": "string", "enum": crate::auth::ROLES}},
                "required": ["folder_id", "role"]}}),
            Type::Json(s) => serde_json::from_str(s).expect("schemas in the registry are valid"),
        };
        if self.null
            && let Some(t) = s.get("type").and_then(Value::as_str)
        {
            s["type"] = json!([t, "null"]);
        }
        s["description"] = self.about.into();
        s
    }

    /// The type in a few words, for the guide.
    pub fn words(&self) -> String {
        let t = match self.ty {
            Type::Text => String::new(),
            Type::Whole(min, max) if max == i64::MAX => format!("{min} or more"),
            Type::Whole(min, max) => format!("{min}–{max}"),
            Type::Flag => "true/false".into(),
            Type::Time => "time".into(),
            Type::ContentHash => "hash".into(),
            Type::OneOf(l) => l.join(" | "),
            Type::Texts => "list".into(),
            Type::Scopes => format!("list of {}", crate::auth::SCOPES.join(" | ")),
            Type::Access => "list of {folder_id, role}".into(),
            Type::Json(_) => "JSON".into(),
        };
        match (t.is_empty(), self.need) {
            (true, true) => " (required)".into(),
            (true, false) => String::new(),
            (false, true) => format!(" (required, {t})"),
            (false, false) => format!(" ({t})"),
        }
    }
}

const FOLDER: Param = p("folder_id", "The folder");
const ENTRY: Param = p("entry_id", "The file or directory");
const KEY: Param = p("key_id", "The key");
const REQUEST: Param = p("request_id", "The request");
const DEVICE: Param = p("device_id", "The device");
const PAGE: Param = q("page", Type::Text, "The value of next from the previous page");
const LIMIT: Param = q("limit", Type::Whole(1, 1000), "How many to return at most; default 100");
const KIND: Param =
    b("kind", Type::OneOf(&["directory", "s3"]), "A disk or share, or cloud storage that speaks S3");
const PLACE: Param = b("path", Type::Text, "For a directory: one of the choices");
const ENDPOINT: Param =
    b("endpoint", Type::Text, "For s3: its address, such as https://s3.us-west-004.backblazeb2.com");
const REGION: Param = b("region", Type::Text, "For s3: the region, if the storage has them");
const BUCKET: Param = b("bucket", Type::Text, "For s3: the bucket");
const PREFIX: Param = b("prefix", Type::Text, "For s3: a directory in the bucket; default none");
const ACCESS_KEY: Param = b("access_key", Type::Text, "For s3: the key ID");
const SECRET_KEY: Param =
    b("secret_key", Type::Text, "For s3: the secret key. Left out, the one from before is used");
const ENCRYPTED: Param = b(
    "encrypted",
    Type::Flag,
    "Which one is meant. Needed if the place has an encrypted backup and an ordinary one",
);
const PASSWORD: Param = b("password", Type::Text, "The password, if the backup is encrypted");
const API: &str = "api.called";

use Danger::{High, Low, Read};
use Run::{Raw, Read as R, Write as W};
use Type::{Access, ContentHash, Flag, Json, OneOf, Scopes, Text, Texts, Time, Whole};

macro_rules! ops {
    ($($name:ident $method:ident $path:literal, $who:literal, $danger:ident, $tool:ident, $event:expr, $about:literal, $returns:literal,
       [$($param:expr),* $(,)?], $run:expr;)*) => {
        pub static OPERATIONS: &[Operation] = &[$(Operation {
            name: stringify!($name), method: stringify!($method), path: $path, who: Who($who), danger: $danger,
            tool: stringify!($tool).len() == 3, event: $event, about: $about, returns: $returns,
            params: &[$($param),*], run: $run,
        }),*];
    };
}

ops! {
    // Server
    get_health GET "/api/v1/health", "public", Read, no, "none",
        "Whether the server is up.", "status (ok or setup_required), version and api versions.",
        [], R(status::get_health);
    check_setup POST "/api/v1/setup/check", "public, with setup code", Read, no, "none",
        "First run only: what the server found, and a suggested answer for everything run_setup takes.", "checks, places and suggested.",
        [b("code", Text, "The setup code from the server's log").need()], R(setup::check_setup);
    run_setup POST "/api/v1/setup", "public, with setup code", High, no, "key.created",
        "First run only: apply the settings, create the first folder, a key for the first user, who is an admin, and one for the super admin.", "The same as create_key, for the first user, and super_admin_key.",
        [b("code", Text, "The setup code from the server's log").need(),
         b("label", Text, "Who or what the first key is for").need(),
         b("server_name", Text, "The server's name"),
         b("address", Text, "The name or address other computers will use"),
         b("library", Text, "The directory that will hold synced folders"),
         b("folder", Json(r#"{"type":"object","properties":{"name":{"type":"string"},"directory":{"type":"string"}}}"#),
           "The first folder: a new name, or a directory to adopt"),
         b("retention_days", Whole(1, 3650), "How long to keep old versions and deleted files"),
         b("min_free_bytes", Whole(0, 1 << 50), "Disk space to leave free")], W(setup::run_setup);
    get_openapi GET "/api/v1/openapi.json", "public", Read, no, "none",
        "This API as an OpenAPI document.", "The document.", [], R(guide::get_openapi);
    get_ai_guide GET "/ai-guide", "public", Read, no, "none",
        "One page that tells an AI agent how to run this server.", "Markdown.", [], Raw(guide::get_ai_guide);
    list_tools GET "/api/v1/tools", "any", Read, no, API,
        "The operations this key may use, as a tool list.", "tools.", [], R(guide::list_tools);
    mcp POST "/mcp", "any", Low, no, "that of the operation called",
        "The same operations through the Model Context Protocol.", "A JSON-RPC response.", [], Raw(mcp::mcp);
    get_status GET "/api/v1/status", "audit.read", Read, yes, API,
        "Health of the whole server: disk space, devices, folders, damaged files, snapshots and recent failures.",
        "One object with all of it.", [], R(status::get_status);
    get_load GET "/api/v1/load", "audit.read", Read, yes, "none",
        "What goes on right now: who is connected and what they send and receive, how hard the server works, and what holds it back if it is at its limit.",
        "level, summary, strains with their causes, figures of the last seconds and minute, and devices.",
        [q("history", OneOf(&["hour", "day"]), "Also the figures over this time")], R(meter::get_load);
    get_usage GET "/api/v1/usage", "audit.read", Read, yes, API,
        "Who uses the server the most: what each key sent, received and changed.", "items, the largest first, total and timeline.",
        [q("hours", Whole(1, meter::KEPT_DAYS * 24), "How far back; default 24"), q("key_id", Text, "Only this key")], R(meter::get_usage);
    get_config GET "/api/v1/config", "audit.read", Read, yes, API,
        "All settings.", "Each setting by name.", [], R(status::get_config);
    update_config PATCH "/api/v1/config", "config.write", High, yes, "config.updated",
        "Change settings. Shortening retention_days destroys old versions and deleted files.", "All settings.",
        [b("server_name", Text, "Shown to users and on the network"),
         b("address", Text, "The name or address other computers use, with a port if it is not 8443. Used in pairing links"),
         b("retention_days", Whole(1, 3650), "How long old versions and deleted files are kept"),
         b("event_retention_days", Whole(30, 36_500), "How long events are kept; null keeps them forever").or_null(),
         b("min_free_bytes", Whole(0, 1 << 50), "Below this, purge old versions, then refuse uploads; null picks by disk size").or_null(),
         b("scrub_interval_days", Whole(1, 3650), "How often every file is verified"),
         b("silent_after_days", Whole(1, 3650), "Log device.silent for a device not heard from for this long"),
         b("tls_names", Texts, "Extra names and addresses for the certificate"),
         b("trusted_proxies", Texts, "Addresses whose forwarded headers are believed"),
         b("mdns", Flag, "Announce the server on the local network"),
         b("chip_check", OneOf(ChipCheck::NAMES), "Whether computers prove with their security chip (TPM) which one they are: off, on for those that have one, or required, which refuses all others")], W(status::update_config);
    get_away GET "/api/v1/away", "admin", Read, no, API,
        "Whether computers can reach the server away from home, through its own Tailscale.",
        "state (off, starting, sign_in, approve, on or unavailable), on, why_not, address, name, account, expires_at, sign_in_url and trouble.",
        [], R(away::get_away);
    update_away PATCH "/api/v1/away", "super", High, no, "config.updated",
        "Turn access away from home on or off, or ask for a new sign_in_url. Whoever opens that address takes the server into their Tailscale network.",
        "The same as get_away.",
        [b("on", Flag, "Whether the server joins the owner's Tailscale network. Turning it off also signs it out there"),
         b("sign_in", Flag, "Ask Tailscale for an address to sign in at again")], Raw(away::update_away);
    create_snapshot POST "/api/v1/snapshot", "admin", Low, yes, "server.snapshot",
        "Write a backup snapshot of the database now. One is also written every night.", "bytes and ms.",
        [], Raw(status::create_snapshot);
    get_alerts GET "/api/v1/alerts", "admin", Read, yes, API,
        "Where the server sends word of serious problems. The problems themselves are in get_status.",
        "email and push, each null if it is not used, and failed: the ways that did not work the last time, with the reason.",
        [], R(alerts::get_alerts);
    update_alerts PATCH "/api/v1/alerts", "admin", High, no, "config.updated",
        "Choose where alerts go: by email, to a phone through ntfy, both or neither. Null turns a way off.", "The same as get_alerts, without failed.",
        [b("email", Json(r#"{"type":"object","required":["to","host"],"properties":{"to":{"type":"string"},"host":{"type":"string"},"port":{"type":"integer"},"user":{"type":"string"},"password":{"type":"string"},"from":{"type":"string"}}}"#),
           "The recipient, and the mail server that sends it").or_null(),
         b("push", Json(r#"{"type":"object","required":["url"],"properties":{"url":{"type":"string"}}}"#),
           "The address of an ntfy topic, such as https://ntfy.sh/a-long-secret-name").or_null()], W(alerts::update_alerts);
    test_alerts POST "/api/v1/alerts/test", "admin", Low, yes, "server.alert",
        "Send a test message by every way that is set up.", "For email and phone, whether it was sent, and if not, why.",
        [], Raw(alerts::test_alerts);

    get_backup GET "/api/v1/backup", "audit.read", Read, yes, API,
        "The backup of all files to a second place: where, how the last one went, whether it could be read back, and disks that could be used.",
        "One object with all of it. target is null when no backup is set up.", [], R(backup::get_backup);
    set_backup PUT "/api/v1/backup", "super", High, no, "config.updated",
        "Choose where all files are backed up every night, and start the first backup. Unless it is encrypted, whoever can read that place can read every file.",
        "The same as get_backup.",
        [KIND, PLACE, ENDPOINT, REGION, BUCKET, PREFIX, ACCESS_KEY, SECRET_KEY,
         b("keep_days", Whole(1, 3650), "How long replaced and deleted files stay in the backup; default 90"),
         b("encrypted", Flag, "Encrypt files and names. Default as before, and at first no. Turning it on or off starts a new backup beside the old one"),
         b("password", Text, "For an encrypted backup: at least 12 characters. Later, a new password for it. Without the password, nobody can open the backup")], Raw(backup::set_backup);
    remove_backup DELETE "/api/v1/backup", "super", High, yes, "config.updated",
        "Stop making backups. What is in the backup stays there.", "Nothing.", [], W(backup::remove_backup);
    run_backup POST "/api/v1/backup/run", "admin", Low, yes, "server.backup",
        "Start a backup now, without waiting for the night.", "started.", [], R(backup::run_backup);
    restore_backup POST "/api/v1/backup/restore", "super", High, no, "server.restored",
        "Go back to the last backup: users, computers, folders and settings become what they were then, and folders whose disk is lost get their files back. Files that are there stay. The server restarts.",
        "restarting.", [], Raw(backup::restore_backup);
    check_restore POST "/api/v1/setup/backup", "public, with setup code", Read, no, "none",
        "First run only: look for backups on the disks of the server, or see what is in one.", "found, or server_name, finished_at, encrypted and folders. Without its password, an encrypted one is locked and says no folders.",
        [b("code", Text, "The setup code from the server's log").need(), KIND, PLACE, ENDPOINT, REGION, BUCKET, PREFIX, ACCESS_KEY, SECRET_KEY, ENCRYPTED, PASSWORD],
        Raw(backup::check_restore);
    run_restore POST "/api/v1/setup/restore", "public, with setup code", High, no, "server.restored",
        "First run only: bring a whole server back from its backup. The server restarts, and the old keys work again.", "restarting.",
        [b("code", Text, "The setup code from the server's log").need(), KIND, PLACE, ENDPOINT, REGION, BUCKET, PREFIX, ACCESS_KEY, SECRET_KEY, ENCRYPTED, PASSWORD],
        Raw(backup::run_restore);

    // Self, keys and devices
    get_self GET "/api/v1/self", "any", Read, yes, API,
        "Your own key: label, scopes, folders with roles, and the calling device.", "The key and device.", [], R(keys::get_self);
    put_setting PUT "/api/v1/self/settings/{name}", "any", Low, no, API,
        "Remember a setting of the app for all computers of your key.", "version and values: all settings of the key.",
        [p("name", "The app's name for it"), b("on", Flag, "Whether it is on").need()], W(keys::put_setting);
    get_challenge GET "/api/v1/self/challenge", "any, with a device token", Read, no, "none",
        "For the app on a computer: something to sign with the computer's security chip.", "check (whether this server wants proof), known (whether it knows this computer's chip) and challenge, good for a minute.",
        [], R(chip::get_challenge);
    prove_device POST "/api/v1/self/proof", "any, with a device token", Low, no, "device.chip",
        "For the app on a computer: prove with its security chip which computer it is. The first time, this ties the computer to the chip.",
        "token, which the computer uses for everything else, and expires_in, in seconds.",
        [b("challenge", Text, "From get_challenge").need(),
         b("signature", Text, "ECDSA P-256 with SHA-256, as r and s of 32 bytes each, in hexadecimal").need(),
         b("public_key", Text, "The first time: the chip's key, as 65 bytes in hexadecimal")], W(chip::prove_device);
    list_keys GET "/api/v1/keys", "audit.read", Read, yes, API,
        "All keys.", "items.", [], R(keys::list_keys);
    get_key GET "/api/v1/keys/{key_id}", "audit.read", Read, yes, API,
        "One key, when it was last used, and its devices.", "The key.", [KEY], R(keys::get_key);
    create_key POST "/api/v1/keys", "admin", High, yes, "key.created",
        "Create a key for a person, program or agent.",
        "The key, with its secret and a pairing_link. They are shown only once; hand them to the person and do not store or repeat them.",
        [b("label", Text, "Who or what it is for").need(),
         b("scopes", Scopes, "Server-wide permissions; default none"),
         b("access", Access, "Folders it may use")], W(keys::create_key);
    update_key PATCH "/api/v1/keys/{key_id}", "admin", High, yes, "key.updated",
        "Change a key's label, scopes, color or group.", "The key.",
        [KEY, b("label", Text, "New label"), b("scopes", Scopes, "The complete new list of scopes. Only the super admin can add or take away admin"),
         b("color", OneOf(keys::COLORS), "The color that people see it in; null picks one").or_null(),
         b("group", Text, "The group it is listed in, such as Office; null for none").or_null()], W(keys::update_key);
    rename_group POST "/api/v1/groups/rename", "admin", Low, yes, "key.updated",
        "Rename a group of keys, or with null as the new name, dissolve it. The keys stay as they are. A group is there as long as a key is in it.", "changed, how many keys.",
        [b("from", Text, "The group").need(), b("to", Text, "Its new name").need().or_null()], W(keys::rename_group);
    create_super_admin POST "/api/v1/super-admin", "admin", High, no, "key.created",
        "On a server from before 0.7, which has no super admin yet. Without key, returns a new key and changes nothing. With that key, puts it in force; admins then cannot do what is left to the super admin.",
        "secret and created.",
        [b("key", Text, "The key from the first call, to show that it was kept")], W(superadmin::create_super_admin);
    begin_code POST "/api/v1/self/code", "any", Low, no, API,
        "Start asking for codes from an authenticator app for your key. Nothing changes until confirm_code, or the super admin's first sign-in, has shown one.",
        "secret, uri and qr, the rows of its QR code.", [], R(codes::begin_code);
    confirm_code POST "/api/v1/self/code/confirm", "any", Low, no, "key.code",
        "Show a code from the phone in an open page: to turn codes on, or because an operation answered code_required.",
        "recovery_codes, when codes were turned on just now. Each works once in place of the phone.",
        [b("code", Text, "The six digits, or a recovery code").need()], W(codes::confirm_code);
    remove_code DELETE "/api/v1/keys/{key_id}/code", "any", High, no, "key.code",
        "Stop asking for codes for your own key, or as an admin for somebody who lost their phone. The super admin sets them up again at the next sign-in.", "The key.",
        [KEY], W(codes::remove_code);
    roll_key POST "/api/v1/keys/{key_id}/roll", "admin", High, yes, "key.rolled",
        "Replace a key's secret. The old one stops working now, or after grace_seconds. Devices keep syncing unless revoke_devices is true.",
        "The new secret, once. Give it to the person and do not store or repeat it.",
        [KEY, b("grace_seconds", Whole(0, 604_800), "How long the old secret still works; default 0"),
         b("revoke_devices", Flag, "Also cut off every device; use when the key leaked. Default false")], W(keys::roll_key);
    revoke_key DELETE "/api/v1/keys/{key_id}", "admin", High, yes, "key.revoked",
        "End a key and all its devices at once. It cannot be undone.", "The key.", [KEY], W(keys::revoke_key);
    create_deploy_link POST "/api/v1/keys/{key_id}/deploy-link", "admin", High, no, "key.deploy_link",
        "Make a link with which any number of computers connect themselves to this key, for example when IT installs Trove on them. It can do nothing else. The one before stops working; computers stay connected.",
        "The link, once. Whoever has it can connect a computer and so open the folders of this key.", [KEY], W(keys::create_deploy_link);
    remove_deploy_link DELETE "/api/v1/keys/{key_id}/deploy-link", "admin", Low, yes, "key.deploy_link",
        "End that link. Computers that were connected with it stay connected.", "The key.", [KEY], W(keys::remove_deploy_link);
    request_key POST "/api/v1/key-requests", "public", Low, no, "key.requested",
        "For somebody who lost their key: ask an admin for a new one.", "token, which collects the key later, and code, which the admin will ask for.",
        [b("name", Text, "Who is asking").need()], W(keys::request_key);
    claim_key POST "/api/v1/key-requests/claim", "public, with the token of the request", High, no, "key.rolled",
        "Collect the new key once an admin has approved the request. The old one stops working then.", "state (waiting or approved), and when approved the key with its secret.",
        [b("token", Text, "From request_key").need()], W(keys::claim_key);
    list_key_requests GET "/api/v1/key-requests", "admin", Read, yes, API,
        "People who say that they lost their key. The names are what they typed, and prove nothing.", "items.", [], R(keys::list_key_requests);
    approve_key_request POST "/api/v1/key-requests/{request_id}/approve", "admin", High, yes, "key.request_approved",
        "Let the person who asked replace the secret of a key. Whoever asked gets that key, so the code must come from its owner, in person or on a number that was known before.", "The request.",
        [REQUEST, b("key_id", Text, "The key they lost").need(),
         b("code", Text, "The six digits on their screen. Ask the owner of the key for them; never guess").need()], W(keys::approve_key_request);
    dismiss_key_request DELETE "/api/v1/key-requests/{request_id}", "admin", Low, yes, "key.request_dismissed",
        "Refuse a request for a new key.", "The request.", [REQUEST], W(keys::dismiss_key_request);
    register_device POST "/api/v1/devices", "any, with a key secret, handoff code or deploy link", Low, no, "device.registered",
        "Add a device to the calling key.", "The device and its token.",
        [b("kind", OneOf(&["sync", "browser"]), "What it is").need(),
         b("name", Text, "Its name").need(),
         b("shared", Flag, "Whether several people use this computer; default false"),
         b("platform", Text, "Operating system"),
         b("app_version", Text, "Version of the client"),
         b("replaces", Text, "The token that this computer had before. If it belongs to the same key, that device is cut off"),
         b("code", Text, "With a key that asks for codes: the six digits from the phone, or a recovery code"),
         b("known_browser", Text, "What this browser got when it last gave a code, so that it is not asked again")], W(keys::register_device);
    list_devices GET "/api/v1/devices", "any", Read, yes, API,
        "Devices with their state, lag and issues. Your own, or all with audit.read.", "items.",
        [q("key_id", Text, "Only devices of this key"), q("folder_id", Text, "Only devices that sync this folder")], R(keys::list_devices);
    get_device GET "/api/v1/devices/{device_id}", "any", Read, yes, API,
        "One device: when it was last seen, its state and issues per folder, and devices added through it.", "The device.",
        [DEVICE], R(keys::get_device);
    update_device PATCH "/api/v1/devices/{device_id}", "any", Low, yes, "device.updated",
        "Rename a device.", "The device.", [DEVICE, b("name", Text, "The new name").need()], W(keys::update_device);
    revoke_device DELETE "/api/v1/devices/{device_id}", "any", High, yes, "device.revoked",
        "Cut one device off from the server, and devices added through it. Files already on it stay there.", "The IDs of the devices cut off.",
        [DEVICE, q("keep_added", Flag, "Leave devices that were added through this one; default false")], W(keys::revoke_device);
    reset_chip DELETE "/api/v1/devices/{device_id}/chip", "admin", High, yes, "device.chip",
        "Forget the security chip of a computer, after a repair for example. It connects by itself with the chip it has now. Until then its token alone is enough, so cut the computer off instead if it may have been stolen or copied.", "The device.",
        [DEVICE], W(chip::reset_chip);
    create_handoff POST "/api/v1/handoff", "any", Low, no, API,
        "Make a one-time link that adds a browser or a computer to your key.", "link, code and expires_at.",
        [b("kind", OneOf(&["browser", "sync"]), "What the link is for").need()], W(keys::create_handoff);

    // Folders and access
    list_folders GET "/api/v1/folders", "any", Read, yes, API,
        "Folders you have a role on, or all of them with audit.read.", "items.", [], R(folders::list_folders);
    get_folder GET "/api/v1/folders/{folder_id}", "viewer or audit.read", Read, yes, API,
        "One folder: size, file count, health, and how far behind each device is.", "The folder.", [FOLDER], R(folders::get_folder);
    list_directories GET "/api/v1/library", "admin", Read, yes, API,
        "Directories in the server's library that are not synced yet and could be adopted.", "items.", [], R(folders::list_directories);
    create_folder POST "/api/v1/folders", "folders.create", Low, yes, "folder.created, access.set",
        "Create a folder, which you then own. With directory, start syncing an existing directory in place; that needs admin.", "The folder.",
        [b("name", Text, "Its name").need(),
         b("directory", Text, "An existing directory from list_directories. Nothing in it is copied or moved"),
         b("owner", Text, "The key that owns it instead of you; needs admin")], W(folders::create_folder);
    update_folder PATCH "/api/v1/folders/{folder_id}", "owner or admin", Low, yes, "folder.updated",
        "Rename a folder. The directory on disk keeps its name.", "The folder.",
        [FOLDER, b("name", Text, "The new name").need()], W(folders::update_folder);
    remove_folder DELETE "/api/v1/folders/{folder_id}", "owner or admin", High, yes, "folder.removed",
        "Stop syncing a folder. All files stay where they are, on the server and on every device.", "The folder.",
        [FOLDER], W(folders::remove_folder);
    list_holds GET "/api/v1/holds", "any", Read, yes, API,
        "Mass changes by a computer that look like an accident or an attack and wait for an answer. Your own computers', and those in folders you own; all of them for an admin.",
        "items, each with kind: damaged (files became unreadable, as ransomware does it), changed or deleted.", [], R(guard::list_holds);
    answer_hold POST "/api/v1/holds/{hold_id}/answer", "any", High, yes, "folder.answered",
        "Say what becomes of a held mass change. allow lets it through. undo puts the files back, also on that computer. Whoever used the computer has to say which it is; never guess.",
        "files, how many it is about.",
        [p("hold_id", "The held change"), b("answer", OneOf(&["allow", "undo"]), "allow or undo").need()], W(guard::answer_hold);
    preview_rewind GET "/api/v1/folders/{folder_id}/rewind", "editor", Read, yes, API,
        "What rewind_folder would do for a given time.",
        "Numbers of files: changed, deleted and moved since then, which would go back; added since then; older, for which only a version from before that time is left; and not_recoverable.",
        [FOLDER, q("at", Time, "The time to go back to").need(), q("entry_id", Text, "Only this directory; default is the whole folder")],
        R(rewind::preview_rewind);
    rewind_folder POST "/api/v1/folders/{folder_id}/rewind", "editor", High, yes, "folder.rewound",
        "Put a whole folder, or one directory, back to how it was at a time. What is replaced stays available as an older version.",
        "The same as preview_rewind, and undo_at, the time to go back to if this was a mistake.",
        [FOLDER, b("at", Time, "The time to go back to").need(), b("entry_id", Text, "Only this directory; default is the whole folder"),
         b("remove_added", Flag, "Also move files that were added since then to the trash; default false")],
        W(rewind::rewind_folder);
    list_access GET "/api/v1/folders/{folder_id}/access", "owner or audit.read", Read, yes, API,
        "Which keys have which role on a folder.", "items.", [FOLDER], R(folders::list_access);
    set_access PUT "/api/v1/folders/{folder_id}/access/{key_id}", "owner or admin", High, yes, "access.set",
        "Give a key a role on a folder, or change it.", "The role.",
        [FOLDER, KEY, b("role", OneOf(crate::auth::ROLES), "viewer reads, editor also changes files, owner also controls access").need(),
         b("download", Flag, "Whether files may be downloaded; default true. Without it the folder cannot be synced, only opened in a browser")],
        W(folders::set_access);
    remove_access DELETE "/api/v1/folders/{folder_id}/access/{key_id}", "owner or admin", High, yes, "access.removed",
        "Take away a key's role on a folder.", "Nothing.", [FOLDER, KEY], W(folders::remove_access);
    list_people GET "/api/v1/people", "any", Read, yes, API,
        "Everyone else with a key, by name, to share something with.", "items.", [], R(shares::list_people);
    list_shared GET "/api/v1/shared", "any", Read, yes, API,
        "Single files and directories that others shared with you. Each has a folder_id starting with shr_ that the file operations accept; paths start at the shared item.",
        "items.", [], R(shares::list_shared);
    list_shares GET "/api/v1/folders/{folder_id}/shares", "owner or audit.read", Read, yes, API,
        "Files and directories in a folder that are shared one by one, and with whom.", "items.",
        [FOLDER, q("entry_id", Text, "Only shares of this one and of the directories it is in")], R(shares::list_shares);
    set_share PUT "/api/v1/folders/{folder_id}/entries/{entry_id}/shares/{key_id}", "owner or admin", High, yes, "share.set",
        "Share one file or directory with a key, or change how.", "The share.",
        [FOLDER, ENTRY, KEY, b("role", OneOf(crate::auth::ROLES), "viewer reads, editor also changes files, owner also shares it with others").need(),
         b("download", Flag, "Whether files may be downloaded; default true. Someone who can open a file can always copy what they see")],
        W(shares::set_share);
    remove_share DELETE "/api/v1/folders/{folder_id}/entries/{entry_id}/shares/{key_id}", "owner or admin", High, yes, "share.removed",
        "Stop sharing one file or directory with a key.", "Nothing.", [FOLDER, ENTRY, KEY], W(shares::remove_share);

    // Files
    list_entries GET "/api/v1/folders/{folder_id}/entries", "viewer", Read, yes, API,
        "List a directory, search by name, or list the trash.", "items, and next when there are more.",
        [FOLDER, q("parent_id", Text, "The directory; default is the top level"), q("path", Text, "The directory by path, such as /Taxes"),
         q("recursive", Flag, "Include everything below"), q("deleted", Flag, "List the trash instead"),
         q("q", Text, "Only names containing this"),
         q("changes", Flag, "Also say who changed each one last"), LIMIT, PAGE], R(files::list_entries);
    find_files GET "/api/v1/files", "admin", Read, yes, API,
        "Find files and directories in the folders of all users.", "items, each with folder_name, changed_at and changed_by, and next when there are more.",
        [q("q", Text, "Only names containing this"), q("folder_id", Text, "Only this folder"),
         q("owner", Texts, "Only folders that belong to these keys; nobody for those without an owner"), q("changed_by", Text, "Only what this key changed last"),
         q("kind", OneOf(&["picture", "film", "sound", "document", "archive"]), "Only files of this kind"),
         q("min_size", Whole(0, i64::MAX), "Only files of at least so many bytes"),
         q("since", Time, "Only what was changed since then"),
         q("sort", OneOf(&["changed", "name", "size"]), "Default changed, the latest first"), LIMIT, PAGE], R(files::find_files);
    get_entry GET "/api/v1/folders/{folder_id}/entries/{entry_id}", "viewer", Read, yes, API,
        "One file or directory.", "The entry with its path.",
        [FOLDER, ENTRY, q("totals", Flag, "For a directory: also how many files are in it, and their size")], R(files::get_entry);
    list_versions GET "/api/v1/folders/{folder_id}/entries/{entry_id}/versions", "viewer", Read, yes, API,
        "The versions of a file, with their numbers: the current one, and the old ones that can be restored.", "current, and items, newest first.", [FOLDER, ENTRY], R(files::list_versions);
    create_content_link POST "/api/v1/folders/{folder_id}/entries/{entry_id}/link", "viewer", Read, yes, API,
        "Make an address that opens this one file in a browser for 1 hour, without a key. For a directory, or several entries together, it gives a zip.", "url and expires_at.",
        [FOLDER, ENTRY, b("version_id", Text, "An old version instead of the current one"),
         b("also", Texts, "More entry_ids of the same folder, to get all of them as one zip"),
         b("inline", Flag, "Open it in the browser instead of saving it, where that is safe")], R(files::create_content_link);
    open_link GET "/c/{code}/{name}", "public, with a link code", Read, no, "file.downloaded",
        "What a content link opens.", "The bytes.", [p("code", "The link's code"), p("name", "Its name, for the browser")],
        Raw(transfer::open_link);
    download_file GET "/api/v1/folders/{folder_id}/entries/{entry_id}/content", "viewer", Read, yes, "file.downloaded",
        "Get a file's bytes. As a tool it returns text files up to 256 KB.", "The bytes. Range is supported.",
        [FOLDER, ENTRY, q("version_id", Text, "An old version instead of the current one")], Raw(transfer::download_file);
    create_directory POST "/api/v1/folders/{folder_id}/entries", "editor", Low, yes, "file.created",
        "Create a directory, and any missing directories above it.", "The entry.",
        [FOLDER, b("path", Text, "Where, such as /Taxes/2026").need()], W(files::create_directory);
    upload_file PUT "/api/v1/folders/{folder_id}/files", "editor", Low, yes, "file.created or file.modified",
        "Create or replace one file. Without base_content, or if the file has changed since, the old content is kept as a conflict copy.",
        "status and entry; see the protocol for the statuses.",
        [FOLDER, q("path", Text, "Where, such as /Notes/todo.txt").need(),
         q("base_content", ContentHash, "The content_hash of the file being replaced"),
         b("content", Text, "The file as text, up to 256 KB. Over HTTP, send the raw bytes as the body instead").need()],
        Raw(transfer::upload_file);
    move_entry PATCH "/api/v1/folders/{folder_id}/entries/{entry_id}", "editor", Low, yes, "file.moved or file.renamed",
        "Move or rename a file or directory.", "The entry.",
        [FOLDER, ENTRY, b("parent_id", Text, "The directory to move it to; null is the top level").or_null(), b("name", Text, "The new name")],
        W(files::move_entry);
    delete_entry DELETE "/api/v1/folders/{folder_id}/entries/{entry_id}", "editor", High, yes, "file.deleted",
        "Delete a file or directory everywhere. It can be restored until retention_days have passed.", "deleted (how many) and recoverable_until.",
        [FOLDER, ENTRY, q("recursive", Flag, "Needed for a directory that is not empty")], W(files::delete_entry);
    restore_entry POST "/api/v1/folders/{folder_id}/entries/{entry_id}/restore", "editor", Low, yes, "file.restored",
        "Bring back a deleted file, or a directory with everything deleted with it, or make an old version current.", "The entry.",
        [FOLDER, ENTRY, b("version_id", Text, "The old version to make current, from list_versions")], W(files::restore_entry);
    purge_entry DELETE "/api/v1/folders/{folder_id}/entries/{entry_id}/trash", "owner", High, yes, "file.purged",
        "Destroy a deleted file's content now, before retention ends. It cannot be undone.", "versions and bytes removed.",
        [FOLDER, ENTRY], W(files::purge_entry);

    // Sync
    stream_heads GET "/api/v1/stream", "any", Read, no, "none",
        "Server-sent events: head, wanted, access and bye.", "An endless stream.", [], Raw(stream::stream_heads);
    list_changes GET "/api/v1/folders/{folder_id}/changes", "viewer", Read, no, "sync.pulled",
        "Entries that changed after a cursor, in their current state.", "changes, cursor and has_more.",
        [FOLDER, q("since", Text, "The cursor; default 0, the beginning"), q("limit", Whole(1, 1000), "At most this many; default 1000")],
        R(transfer::list_changes);
    submit_ops POST "/api/v1/folders/{folder_id}/ops", "editor, with a device token", High, no, "sync.pushed, file.*",
        "Commit a batch of changes made on a device.", "batch, cursor and results.", [FOLDER], Raw(transfer::submit_ops);
    list_wanted_contents GET "/api/v1/folders/{folder_id}/wanted", "editor", Read, no, "none",
        "Contents that the server's disk damaged and wants a good copy of.", "contents.", [FOLDER], R(transfer::list_wanted_contents);
    report_status PUT "/api/v1/folders/{folder_id}/status", "viewer, with a device token", Low, no, "device.issue for new issues",
        "How far a device is, and what it cannot sync.", "Nothing.",
        [FOLDER, b("cursor", Text, "The last cursor it applied").need(),
         b("state", OneOf(&["ok", "syncing", "paused", "stopped"]), "What it is doing").need(),
         b("reason", Text, "Why it stopped"), b("synced_at", Time, "When it was last fully in step"),
         b("pending", Json(r#"{"type":"object","properties":{"count":{"type":"integer"},"bytes":{"type":"integer"}}}"#), "What is waiting"),
         b("issues", Json(r#"{"type":"array","items":{"type":"object","properties":{"issue":{"type":"string"},"path":{"type":"string"},"detail":{"type":"string"}}}}"#),
           "Items that cannot sync")], W(transfer::report_status);
    begin_uploads POST "/api/v1/folders/{folder_id}/uploads", "editor", Low, no, "none",
        "Announce contents, and learn which blocks the server lacks.", "uploads, each with needed ranges.",
        [FOLDER], Raw(transfer::begin_uploads);
    upload_blocks POST "/api/v1/folders/{folder_id}/blocks", "editor", Low, no, "none",
        "Send blocks as frames.", "Nothing.", [FOLDER], Raw(transfer::upload_blocks);
    get_content GET "/api/v1/folders/{folder_id}/contents/{content_hash}", "viewer", Read, no, "sync.pulled",
        "A content by its hash.", "The bytes. Range is supported.", [FOLDER, p("content_hash", "The content")], Raw(transfer::get_content);
    fetch_contents POST "/api/v1/folders/{folder_id}/contents/fetch", "viewer", Read, no, "sync.pulled",
        "Many small contents in one response.", "Frames.",
        [FOLDER, b("contents", Texts, "Up to 1,000 content hashes, each of one block at most").need()], Raw(transfer::fetch_contents);

    // Events
    list_events GET "/api/v1/events", "any", Read, yes, API,
        "The event log, newest first. Your own view, or everything with audit.read.", "items, and next_before for the next page.",
        [q("key_id", Text, "Who acted, or the key acted upon"), q("device_id", Text, "The device, acting or acted upon"),
         q("folder_id", Text, "Only this folder"), q("entry_id", Text, "Only this file or directory"),
         q("type", Texts, "An event type, or a group such as file.*"), q("result", Texts, "ok, denied, failed or superseded"),
         q("since", Time, "From this time"), q("until", Time, "Before this time"),
         q("q", Text, "Text within path or message"), LIMIT,
         q("before", Whole(1, i64::MAX), "Only events with a lower id, for paging")], R(events::list_events);
    export_events GET "/api/v1/events/export", "any", Read, no, API,
        "Every matching event as a file.", "A download.",
        [q("format", OneOf(&["ndjson", "csv"]), "Default ndjson"),
         q("key_id", Text, "Who acted, or the key acted upon"), q("device_id", Text, "The device, acting or acted upon"),
         q("folder_id", Text, "Only this folder"), q("entry_id", Text, "Only this file or directory"),
         q("type", Texts, "An event type, or a group such as file.*"), q("result", Texts, "ok, denied, failed or superseded"),
         q("since", Time, "From this time"), q("until", Time, "Before this time"),
         q("q", Text, "Text within path or message")], Raw(events::export_events);
}

pub fn find(name: &str) -> Option<&'static Operation> {
    OPERATIONS.iter().find(|o| o.name == name)
}

/// The operation at an address, and the parameters in its path. The error says whether the path exists.
pub fn route(
    method: &str,
    path: &str,
) -> std::result::Result<(&'static Operation, Map<String, Value>), bool> {
    let parts: Vec<&str> = path.split('/').collect();
    let mut exists = false;
    // Fixed words win over parameters, as in /contents/fetch.
    let mut best: Option<(usize, &'static Operation, Map<String, Value>)> = None;
    for o in OPERATIONS {
        let want: Vec<&str> = o.path.split('/').collect();
        if want.len() != parts.len() {
            continue;
        }
        let mut args = Map::new();
        let fits = want.iter().zip(&parts).all(|(w, p)| {
            match w.strip_prefix('{').and_then(|w| w.strip_suffix('}')) {
                Some(name) => match crate::http::percent_decode(p) {
                    Some(v) if !v.is_empty() => {
                        args.insert(name.into(), v.into());
                        true
                    }
                    _ => false,
                },
                None => w == p,
            }
        });
        if !fits {
            continue;
        }
        exists = true;
        if o.method == method && best.as_ref().is_none_or(|b| b.0 > args.len()) {
            best = Some((args.len(), o, args));
        }
    }
    best.map(|(_, o, a)| (o, a)).ok_or(exists)
}
