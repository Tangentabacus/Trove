//! From connection to operation: routing, sign-in, parameters, answers, retries and logging.

use crate::{
    app::App,
    auth::{self, Caller, Via},
    chip, codes,
    error::{ApiError, Code, Result},
    event::{Actor, Event},
    net::Newcomer,
    ops::{self, Call, Operation, Run},
    shares, superadmin, web,
};
use bytes::{Bytes, BytesMut};
use http_body_util::{BodyExt, Full, Limited, combinators::UnsyncBoxBody};
use hyper::{
    HeaderMap, Request, StatusCode,
    body::Incoming,
    header::{self, HeaderValue},
};
use rusqlite::{OptionalExtension, params};
use serde_json::{Map, Value, json};
use std::{net::IpAddr, sync::Arc, time::Duration};
use tokio::sync::Semaphore;
use trove_core::{id, proto::NO_SUCH_ADDRESS, time::now_ms};

pub type Out = UnsyncBoxBody<Bytes, std::io::Error>;
pub type Response = hyper::Response<Out>;

/// The rest of a request, for operations that read it themselves.
pub struct Body {
    pub inner: Option<Incoming>,
    pub headers: HeaderMap,
    pub idem: Option<Idem>,
    /// Whether it is from somebody who has not signed in.
    pub stranger: bool,
}

/// `Idempotency-Key`, with what the request was.
#[derive(Clone)]
pub struct Idem {
    pub ulid: String,
    pub hash: blake3::Hasher,
}

const JSON_LIMIT: usize = 4 << 20;
/// The same for somebody who has not signed in. The longest such request is the one that ends the setup.
const STRANGER_LIMIT: usize = 64 << 10;
/// How many of those are read at once. Each holds memory until it is there or `STRANGER_PATIENCE` is over.
const STRANGERS: usize = 64;
const STRANGER_PATIENCE: Duration = Duration::from_secs(20);
/// Without a pause as long as this, a body may take as long as it needs.
const PAUSE: Duration = Duration::from_secs(60);

impl Body {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }
    pub async fn bytes(&mut self, limit: usize) -> Result<Bytes> {
        match self.inner.take() {
            None => Ok(Bytes::new()),
            Some(b) if self.stranger => read_stranger(b).await,
            Some(b) => read(b, limit).await,
        }
    }
    pub async fn json<T: serde::de::DeserializeOwned>(&mut self, limit: usize) -> Result<T> {
        let b = self.bytes(limit).await?;
        serde_json::from_slice(&b).map_err(|e| ApiError::invalid(format!("The body is malformed: {e}")))
    }
}

async fn read(b: Incoming, limit: usize) -> Result<Bytes> {
    let mut b = Limited::new(b, limit);
    let mut all = BytesMut::new();
    let late = |_| ApiError::invalid("The request was cut short: nothing came for a minute");
    let done = loop {
        match tokio::time::timeout(PAUSE, b.frame()).await.map_err(late)? {
            None => break Ok(()),
            Some(Ok(f)) => all.extend_from_slice(f.data_ref().unwrap_or(&Bytes::new())),
            Some(Err(e)) => break Err(e),
        }
    };
    match done {
        Ok(()) => Ok(all.freeze()),
        Err(e) if e.is::<http_body_util::LengthLimitError>() => {
            Err(ApiError::new(Code::TooLarge, format!("The body is larger than {limit} bytes.")))
        }
        Err(e) => Err(ApiError::invalid(format!("The request was cut short: {e}"))),
    }
}

/// Reads what somebody sent who has not signed in. Anybody can do that, so it must not cost much.
async fn read_stranger(b: Incoming) -> Result<Bytes> {
    static ROOM: Semaphore = Semaphore::const_new(STRANGERS);
    let busy =
        || ApiError::new(Code::RateLimited, "Too many requests at the same time. Try again in a minute.");
    let _place = ROOM.try_acquire().map_err(|_| busy())?;
    tokio::time::timeout(STRANGER_PATIENCE, read(b, STRANGER_LIMIT)).await.map_err(|_| busy())?
}

pub fn full(b: impl Into<Bytes>) -> Out {
    Full::new(b.into()).map_err(|e| match e {}).boxed_unsync()
}

pub fn reply(status: u16, kind: &'static str, body: impl Into<Bytes>) -> Response {
    let mut r = Response::new(full(body));
    *r.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
    r
}

pub fn json_reply(status: u16, v: &Value) -> Response {
    let mut r = reply(status, "application/json", serde_json::to_vec(v).unwrap_or_default());
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

pub fn error_json(e: &ApiError, request_id: &str) -> Value {
    let internal = e.code == Code::Internal;
    let message =
        if internal { "Something went wrong on the server. The log has the details." } else { &e.message };
    let mut v = json!({"error": {"code": e.code.as_str(), "message": message, "request_id": request_id}});
    if let Some(h) = &e.hint {
        v["error"]["hint"] = h.as_str().into();
    }
    v
}

pub fn percent_decode(s: &str) -> Option<String> {
    let mut out = Vec::with_capacity(s.len());
    let mut it = s.bytes();
    while let Some(b) = it.next() {
        if b == b'%' {
            let hex = |b: u8| (b as char).to_digit(16);
            out.push((hex(it.next()?)? * 16 + hex(it.next()?)?) as u8);
        } else {
            out.push(b);
        }
    }
    String::from_utf8(out).ok()
}

pub fn percent_encode(s: &str) -> String {
    s.bytes().fold(String::new(), |mut o, b| {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            o.push(b as char);
        } else {
            o += &format!("%{b:02X}");
        }
        o
    })
}

/// A query as an object. A name that repeats becomes a list.
fn query_args(q: &str) -> Result<Map<String, Value>> {
    let mut out: Map<String, Value> = Map::new();
    for pair in q.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let dec = |s: &str| {
            percent_decode(&s.replace('+', " "))
                .ok_or_else(|| ApiError::invalid("The query is not valid percent-encoded UTF-8"))
        };
        let (k, v) = (dec(k)?, Value::String(dec(v)?));
        match out.get_mut(&k) {
            Some(Value::Array(a)) => a.push(v),
            Some(first) => *first = json!([first.take(), v]),
            None => drop(out.insert(k, v)),
        }
    }
    Ok(out)
}

/// Whether an address belongs to a version of the API that this server does not have.
fn other_version(path: &str) -> bool {
    let v = path.strip_prefix("/api/v").and_then(|p| p.split('/').next()).unwrap_or("");
    v != "1" && !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit())
}

/// The version of the Trove app that sent a request.
fn app_version(h: &HeaderMap) -> Option<&str> {
    let v = h.get(header::USER_AGENT)?.to_str().ok()?.strip_prefix("Trove/")?;
    (v.len() <= 20 && v.bytes().all(|b| b.is_ascii_digit() || b == b'.')).then_some(v)
}

/// The address a request comes from. Forwarded headers count only from proxies the owner has named.
fn client_ip(app: &App, h: &HeaderMap, peer: IpAddr) -> IpAddr {
    let peer = peer.to_canonical();
    let trusted = &app.config().trusted_proxies;
    if !trusted.contains(&peer) {
        return peer;
    }
    let chain: Vec<IpAddr> = h
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|s| s.trim().parse::<IpAddr>().ok().map(|i| i.to_canonical()))
        .collect();
    chain.into_iter().rev().find(|i| !trusted.contains(i)).unwrap_or(peer)
}

pub async fn serve(app: Arc<App>, req: Request<Incoming>, peer: IpAddr) -> Response {
    app.db.meter.asked();
    let request_id = id::new("req_", now_ms());
    let ip = client_ip(&app, req.headers(), peer);
    let head = req.method() == hyper::Method::HEAD;
    let mut res = handle(&app, req, ip, &request_id).await.unwrap_or_else(|e| {
        let mut r = json_reply(e.code.status(), &error_json(&e, &request_id));
        if e.code == Code::RateLimited {
            r.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
        }
        r
    });
    if head {
        // The length stays, as it says what a GET would bring.
        *res.body_mut() = full("");
    }
    let h = res.headers_mut();
    if let Ok(v) = HeaderValue::from_str(&request_id) {
        h.insert("x-request-id", v);
    }
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    h.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    if app.tls.is_some() {
        h.insert("strict-transport-security", HeaderValue::from_static("max-age=31536000"));
    }
    res
}

/// Runs blocking work off the network threads.
pub async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    match tokio::task::spawn_blocking(f).await {
        Ok(r) => r,
        Err(e) => Err(ApiError::new(Code::Internal, format!("A task failed: {e}"))),
    }
}

async fn handle(app: &Arc<App>, req: Request<Incoming>, ip: IpAddr, request_id: &str) -> Result<Response> {
    let (head, body) = req.into_parts();
    let path = head.uri.path().to_string();
    let method = if head.method == hyper::Method::HEAD { "GET" } else { head.method.as_str() };
    let (op, path_args) = match ops::route(method, &path) {
        Ok(r) => r,
        Err(exists) => {
            if method == "GET"
                && let Some(r) = web::file(&path, &head.headers)
            {
                return Ok(r);
            }
            if exists {
                let mut r = json_reply(
                    405,
                    &error_json(&ApiError::invalid("This address does not take that method."), request_id),
                );
                *r.status_mut() = StatusCode::METHOD_NOT_ALLOWED;
                return Ok(r);
            }
            // An app of another version has to learn that this is the reason.
            if other_version(&path) {
                let v = env!("CARGO_PKG_VERSION");
                return Err(ApiError::new(
                    Code::UnsupportedVersion,
                    format!("This server runs Trove {v}, which only knows /api/v1."),
                )
                .hint("Update the server."));
            }
            return Err(
                ApiError::new(Code::NotFound, NO_SUCH_ADDRESS).hint("See /api/v1/openapi.json or /ai-guide.")
            );
        }
    };
    if app.open_setup()
        && !matches!(
            op.name,
            "get_health"
                | "check_setup"
                | "run_setup"
                | "check_restore"
                | "run_restore"
                | "get_openapi"
                | "get_ai_guide"
        )
    {
        return Err(ApiError::of(Code::SetupRequired).hint("Open the server's address in a browser."));
    }
    let now = now_ms();
    // The codes that these take are short. Whoever signs in gets past it, see `sign_in`.
    if op.who.public() && op.method != "GET" {
        unblocked(app, ip, now)?;
    }

    let mut args = path_args;
    let query = head.uri.query().unwrap_or("").to_string();
    for (k, v) in query_args(&query)? {
        if args.insert(k.clone(), v).is_some() {
            return Err(ApiError::invalid(format!("{k} is given twice")));
        }
    }

    let who = if op.who.public() {
        None
    } else {
        let token = head
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split_once(' '))
            .filter(|(kind, _)| kind.eq_ignore_ascii_case("bearer"))
            .map(|(_, t)| t.trim().to_string());
        Some(
            sign_in(
                app,
                token,
                (app_version(&head.headers), head.headers.contains_key("x-trove-used")),
                ip,
                request_id,
                op,
                now,
            )
            .await?,
        )
    };
    let actor = match &who {
        Some(w) => w.actor(ip, request_id, op.name),
        None => Actor {
            ip: Some(ip.to_string()),
            request_id: Some(request_id.into()),
            operation: Some(op.name),
            ..Actor::default()
        },
    };
    let known = head.extensions.get::<Arc<Newcomer>>().cloned();
    if let Some(k) = known.as_ref().filter(|_| who.is_some()) {
        k.admit();
    }
    let result = answer(app, op, who, actor.clone(), args, &query, &path, head.headers, body, now).await;
    match &result {
        Err(e) => note_failure(app, op, &actor, ip, e, now),
        // A download by a link can take hours.
        Ok(_) if op.name == "open_link" => known.iter().for_each(|k| k.admit()),
        Ok(_) => {}
    }
    result
}

/// Refuses an address from which too many attempts failed.
fn unblocked(app: &App, ip: IpAddr, now: i64) -> Result<()> {
    let Some(s) = app.limiter.blocked(ip, now) else { return Ok(()) };
    Err(ApiError::new(Code::RateLimited, format!("Too many failed attempts. Try again in {s} seconds.")))
}

/// Logs what a failed request means.
pub fn note_failure(app: &App, op: &'static Operation, actor: &Actor, ip: IpAddr, e: &ApiError, now: i64) {
    if e.code == Code::Internal {
        app.internal(actor, e);
    } else if let Some((reason, need)) = &e.denied {
        auth::log_denied(app, actor, ip, reason, need.as_deref(), now);
    } else if actor.key_id.is_some() && op.logged() {
        let msg = format!("{} called {}, which failed: {}", actor.label(), op.name, e.message);
        let data = json!({"status": e.code.status(), "code": e.code.as_str()});
        app.log_event(actor, Event::new("api.called", msg).result("failed").data(data));
    }
}

async fn sign_in(
    app: &Arc<App>,
    token: Option<String>,
    (version, used): (Option<&str>, bool),
    ip: IpAddr,
    request_id: &str,
    op: &'static Operation,
    now: i64,
) -> Result<Caller> {
    let Some(token) = token else {
        return Err(ApiError::of(Code::Unauthorized).hint("Send Authorization: Bearer <key>."));
    };
    let a = app.clone();
    let found = blocking(move || a.db.read(|c| auth::authenticate(&a, c, &token, now))).await?;
    let anonymous = Actor {
        ip: Some(ip.to_string()),
        request_id: Some(request_id.into()),
        operation: Some(op.name),
        ..Actor::default()
    };
    match found {
        Ok(w) if matches!(w.via, Via::Handoff | Via::Deploy) && op.name != "register_device" => {
            auth::log_denied(app, &anonymous, ip, "unknown", None, now);
            Err(ApiError::of(Code::Unauthorized))
        }
        Ok(w) => {
            let actor = w.actor(ip, request_id, op.name);
            if let Err(e) = chip::admit(app, &w, op.name) {
                if let Some((reason, _)) = &e.denied {
                    auth::log_denied(app, &actor, ip, reason, None, now);
                }
                return Err(e);
            }
            w.seen(app, &actor, version, used, now);
            Ok(w)
        }
        Err(auth::SESSION_OVER) => Err(ApiError::of(Code::SessionExpired)),
        Err(reason) => {
            // Only now: a whole office can share one address, and one computer in it that was cut off and goes on
            // trying must not shut out the others. Nobody can guess a valid credential in any case.
            unblocked(app, ip, now)?;
            auth::log_denied(app, &anonymous, ip, reason, None, now);
            Err(ApiError::of(Code::Unauthorized))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn answer(
    app: &Arc<App>,
    op: &'static Operation,
    who: Option<Caller>,
    actor: Actor,
    mut args: Map<String, Value>,
    query: &str,
    path: &str,
    headers: HeaderMap,
    body: Incoming,
    now: i64,
) -> Result<Response> {
    let mut idem = match headers.get("idempotency-key").filter(|_| op.repeatable() && who.is_some()) {
        None => None,
        Some(v) => {
            let ulid = v.to_str().unwrap_or("").to_uppercase();
            let made =
                id::ulid_time(&ulid).ok_or_else(|| ApiError::invalid("Idempotency-Key must be a ULID"))?;
            if now - made > 7 * crate::config::DAY {
                return Err(ApiError::of(Code::RequestExpired));
            }
            let mut hash = blake3::Hasher::new();
            for part in [op.method, path, query] {
                hash.update(&(part.len() as u64).to_le_bytes()).update(part.as_bytes());
            }
            Some(Idem { ulid, hash })
        }
    };
    if let Run::Raw(run) = op.run {
        let args = op.check(args)?;
        let mut call = Call { app: app.clone(), op, who, actor, args, now, scope: None, coded: false };
        let call = blocking(move || permit(&mut call).map(|()| call)).await?;
        let coded = call.coded.then(|| call.who().device_id.clone());
        let stranger = call.who.is_none();
        let done = run(call, Body { inner: Some(body), headers, idem, stranger }).await;
        if let (Some(d), Err(_)) = (coded, &done) {
            app.codes.give_back(&d, now);
        }
        return done;
    }
    let takes_body = op.params.iter().any(|p| p.at == ops::At::Body);
    let bytes = match who {
        _ if !takes_body => Bytes::new(),
        Some(_) => read(body, JSON_LIMIT).await?,
        None => read_stranger(body).await?,
    };
    if let Some(i) = &mut idem {
        i.hash.update(&bytes);
    }
    if !bytes.is_empty() {
        let v: Value = serde_json::from_slice(&bytes)
            .map_err(|e| ApiError::invalid(format!("The body is not JSON: {e}")))?;
        let Value::Object(m) = v else { return Err(ApiError::invalid("The body must be a JSON object")) };
        for (k, v) in m {
            match op.params.iter().find(|p| p.name == k) {
                Some(p) if p.at != ops::At::Body => {
                    return Err(ApiError::invalid(format!("{k} belongs in the address and not in the body")));
                }
                _ => drop(args.insert(k, v)),
            }
        }
    }
    let args = op.check(args)?;
    let mut call = Call { app: app.clone(), op, who, actor, args, now, scope: None, coded: false };
    let started = std::time::Instant::now();
    let v = blocking(move || {
        permit(&mut call)?;
        let done = run(&call, idem);
        if call.coded && done.is_err() {
            call.app.codes.give_back(&call.who().device_id, now);
        }
        done
    })
    .await;
    app.db.meter.answered(started.elapsed());
    Ok(json_reply(200, &v?))
}

/// Checks scope and role on current data. A share is replaced by the folder it is from and its limits.
pub fn permit(call: &mut Call) -> Result<()> {
    let Some(w) = &call.who else { return Ok(()) };
    let only = call.app.db.read(|c| {
        let only = superadmin::only(call, c, w)?;
        if only && !superadmin::may(c, w)? {
            return Err(superadmin::refused("do this"));
        }
        Ok(only)
    })?;
    let folder = call.text("folder_id").filter(|_| call.op.path.contains("{folder_id}"));
    if let Some(id) = folder.filter(|id| shares::is_share(id)) {
        let s = call.app.db.read(|c| {
            codes::ask(call, c, w, only)?;
            shares::enter(c, call.op, &w.key_id, id)
        })?;
        call.args.insert("folder_id".into(), s.folder.clone().into());
        call.scope = Some(s);
        return Ok(());
    }
    call.coded = call.app.db.read(|c| {
        call.op.who.check(c, w, folder)?;
        codes::ask(call, c, w, only)
    })?;
    Ok(())
}

/// Runs an operation that takes and returns JSON, and logs the call if nothing else does.
pub fn run(call: &Call, idem: Option<Idem>) -> Result<Value> {
    let (v, logged) = match call.op.run {
        Run::Read(f) => (f(call, &call.app.db.reader())?, false),
        Run::Write(f) => {
            let (v, logged) = write(call, idem, f)?;
            (v, logged)
        }
        Run::Raw(_) => return Err(ApiError::new(Code::Internal, "Raw operations have their own way")),
    };
    if !logged {
        log_call(call);
    }
    Ok(v)
}

pub fn log_call(call: &Call) {
    if call.who.is_some() && call.op.logged() {
        let mut shown = call.args.clone();
        shown.retain(|k, _| {
            !matches!(
                k.as_str(),
                "code"
                    | "key"
                    | "known_browser"
                    | "content"
                    | "email"
                    | "push"
                    | "token"
                    | "replaces"
                    | "password"
                    | "secret_key"
                    | "challenge"
                    | "signature"
            )
        });
        // What was asked for, because the caller can read this and may not know the folder.
        if let Some(s) = &call.scope {
            shown.insert("folder_id".into(), s.id.clone().into());
        }
        let msg = format!("{} called {}{}", call.actor.label(), call.op.name, call.actor.from());
        call.app.log_event(
            &call.actor,
            Event::new("api.called", msg).data(json!({"status": 200, "query": shown})),
        );
    }
}

/// Runs `f` in one transaction together with the record of the request, so that a repeat changes nothing.
pub fn write(
    call: &Call,
    idem: Option<Idem>,
    f: impl FnOnce(&Call, &mut crate::db::Tx) -> Result<Value>,
) -> Result<(Value, bool)> {
    let app = &call.app;
    let key = call.who.as_ref().map(|w| w.key_id.clone()).unwrap_or_default();
    let hash = idem.as_ref().map(|i| i.hash.finalize());
    let done = app.db.write_at(call.now, call.actor.clone(), |tx| {
        if let (Some(i), Some(h)) = (&idem, &hash) {
            let old: Option<(Vec<u8>, i64, Vec<u8>)> = tx
                .c
                .query_row(
                    "SELECT request_hash, status, response FROM request_done WHERE key_id=?1 AND request_ulid=?2",
                    [&key, &i.ulid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            if let Some((was, status, response)) = old {
                if was != h.as_bytes() {
                    return Err(ApiError::of(Code::RequestReused));
                }
                let v: Value = serde_json::from_slice(&response)?;
                tx.logged = true;
                return Ok((v, status, true));
            }
        }
        // An upload can take hours. The share may have been taken away since, or its file renamed or changed.
        let fresh = match &call.scope {
            Some(s) => Some(Call {
                scope: Some(shares::enter(tx.c, call.op, &key, &s.id)?),
                app: app.clone(),
                op: call.op,
                who: call.who.clone(),
                actor: call.actor.clone(),
                args: call.args.clone(),
                now: call.now,
                coded: call.coded,
            }),
            None => None,
        };
        let v = f(fresh.as_ref().unwrap_or(call), tx)?;
        if let (Some(i), Some(h)) = (&idem, &hash) {
            remember(tx.c, &key, i, h, 200, &v, call.now)?;
        }
        Ok((v, 200, tx.logged))
    });
    match done {
        Ok(((v, status, logged), fx)) => {
            app.after(fx);
            if status != 200 {
                return Err(revive(&v));
            }
            Ok((v, logged))
        }
        Err(e) => {
            // A refusal is an outcome too. Internal errors are worth trying again.
            if let (Some(i), Some(h)) = (&idem, &hash)
                && !matches!(e.code, Code::Internal | Code::RequestReused | Code::DiskFull)
            {
                let v = json!({"code": e.code.as_str(), "message": e.message, "hint": e.hint});
                app.db.write_at(call.now, Actor::none(), |tx| {
                    remember(tx.c, &key, i, h, e.code.status(), &v, call.now)
                })?;
            }
            Err(e)
        }
    }
}

fn revive(v: &Value) -> ApiError {
    let text = |n: &str| v[n].as_str().map(String::from);
    let mut e =
        ApiError::new(Code::named(v["code"].as_str().unwrap_or("")), text("message").unwrap_or_default());
    e.hint = text("hint");
    e
}

fn remember(
    c: &rusqlite::Connection,
    key: &str,
    i: &Idem,
    h: &blake3::Hash,
    status: u16,
    v: &Value,
    now: i64,
) -> Result<()> {
    let mut v = v.clone();
    if let Some(o) = v.as_object_mut().filter(|_| status == 200) {
        for secret in ["secret", "token", "pairing_link", "link", "recovery_codes", "known_browser"] {
            o.remove(secret);
        }
    }
    c.execute(
        "INSERT OR IGNORE INTO request_done VALUES (?1,?2,?3,?4,?5,?6)",
        params![key, i.ulid, h.as_bytes(), status, serde_json::to_vec(&v)?, now],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries() {
        let a = query_args("a=1&b=x+y%2F&b=z&c").unwrap();
        assert_eq!(Value::Object(a), json!({"a": "1", "b": ["x y/", "z"], "c": ""}));
        assert!(query_args("a=%zz").is_err());
        assert_eq!(percent_decode(&percent_encode("ü /?")).as_deref(), Some("ü /?"));
    }
}
