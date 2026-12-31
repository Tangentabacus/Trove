//! Reaching the server from anywhere, through its own Tailscale (docs/away.md).

use crate::{
    app::{App, Hint, lock},
    db::{Tx, meta, set_meta},
    error::{ApiError, Code, Result},
    event::Actor,
    http::{Body, Response, blocking, json_reply},
    keys::at,
    ops::{Call, Later},
    status::config_event,
};
use rusqlite::Connection;
use serde_json::{Map, Value, json};
use std::{
    net::{IpAddr, SocketAddr, TcpListener},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::io::AsyncReadExt;
use trove_core::secret;
use trove_engine::away::{self, Helper, Start, State};

/// Whether the owner wants it, and the last address the server had there.
const ON: &str = "away";
const ADDRESS: &str = "away_address";

pub struct Away {
    helper: Mutex<Option<Helper>>,
    /// Turning it on or off takes a while, and happens once at a time.
    changing: Mutex<()>,
    /// Where the helper hands over connections, with this secret in front.
    door: Mutex<Option<SocketAddr>>,
    secret: String,
}

impl Default for Away {
    fn default() -> Away {
        Away {
            helper: Mutex::default(),
            changing: Mutex::default(),
            door: Mutex::default(),
            secret: secret::new(""),
        }
    }
}

/// Opens the way in for the helper, and starts it if it was on.
pub fn begin(app: &Arc<App>) -> Result<TcpListener> {
    let door = TcpListener::bind("127.0.0.1:0")?;
    door.set_nonblocking(true)?;
    *lock(&app.away.door) = Some(door.local_addr()?);
    if app.db.read(wanted)? && why_not(app).is_none() {
        start(app)?;
    }
    Ok(door)
}

/// Ends the helper. It keeps its place in the private network.
pub fn end(app: &App) {
    lock(&app.away.helper).take();
}

fn wanted(c: &Connection) -> Result<bool> {
    Ok(meta(c, ON)?.as_deref() == Some("on"))
}

/// Why this server cannot do it, if it cannot.
fn why_not(app: &App) -> Option<&'static str> {
    if app.tls.is_none() {
        return Some("This server is behind a proxy, which decides from where it can be reached.");
    }
    away::program().is_none().then_some(
        "The program trove-away is missing. It is part of the Docker image. Without Docker, download it from the same release and put it next to trove-server.",
    )
}

fn start(app: &Arc<App>) -> Result<()> {
    let program = away::program().ok_or_else(|| ApiError::invalid("The program trove-away is missing."))?;
    crate::db::private_dir(&app.data.join("away"))?;
    let door = lock(&app.away.door).ok_or_else(|| ApiError::new(Code::Internal, "The server is not up"))?;
    let mut ports = vec![app.port, 443];
    ports.dedup();
    let start = Start {
        dir: app.data.join("away"),
        hostname: away::hostname(&app.config().server_name),
        control: away::control(),
        secret: app.away.secret.clone(),
        forward: door.to_string(),
        ports,
    };
    let weak = Arc::downgrade(app);
    let helper = Helper::start(&program, start, move |s| {
        let Some(app) = weak.upgrade() else { return };
        if let Err(e) = heard(&app, s) {
            app.internal(&Actor::none(), &e);
        }
    })?;
    *lock(&app.away.helper) = Some(helper);
    Ok(())
}

/// Remembers the address, so that computers are told about it also while the helper starts.
fn heard(app: &App, s: &State) -> Result<()> {
    if !s.on() || s.ip.is_empty() {
        return Ok(());
    }
    let ip: IpAddr = s.ip.parse().map_err(|_| ApiError::new(Code::Internal, "trove-away gave no address"))?;
    let address = SocketAddr::new(ip, app.port).to_string();
    if app.db.read(|c| meta(c, ADDRESS))?.as_ref() == Some(&address) {
        return Ok(());
    }
    app.db.write(
        Actor::none(),
        |tx| {
            if wanted(tx.c)? { set_meta(tx.c, ADDRESS, &address) } else { Ok(()) }
        },
    )?;
    let _ = app.hints.send(Hint::Away);
    Ok(())
}

/// The address for computers that are away from home, as every key may know it.
pub fn address(c: &Connection) -> Result<Value> {
    let a = if wanted(c)? { meta(c, ADDRESS)? } else { None };
    Ok(a.map_or(Value::Null, |a| json!({"address": a})))
}

/// The state, and when the sign-in ends.
pub fn standing(app: &App, c: &Connection) -> Result<(String, Option<i64>)> {
    let on = wanted(c)?;
    let s = lock(&app.away.helper).as_ref().map(Helper::state);
    let state = match &s {
        _ if !on => "off",
        Some(s) => s.state.as_str(),
        None => "unavailable",
    };
    let expires = s.as_ref().map(|s| s.expires).filter(|t| *t > 0);
    Ok((state.into(), expires))
}

/// How it goes, for those who run the server. Signing in is not part of it, because whoever does that
/// takes the server into their own network.
pub fn summary(app: &App, c: &Connection) -> Result<Value> {
    let (state, expires) = standing(app, c)?;
    Ok(json!({"state": state, "expires_at": at(expires)}))
}

fn describe(app: &App, c: &Connection) -> Result<Value> {
    let (mut v, address) = (summary(app, c)?, address(c)?);
    let s = lock(&app.away.helper).as_ref().map(Helper::state).unwrap_or_default();
    let text = |s: &str| if s.is_empty() { Value::Null } else { s.into() };
    v["on"] = (v["state"] != "off").into();
    v["why_not"] = why_not(app).into();
    v["address"] = address["address"].clone();
    v["name"] = text(&s.name);
    v["account"] = text(&s.account);
    v["sign_in_url"] = s.sign_in().into();
    v["trouble"] = text(&s.trouble);
    Ok(v)
}

pub fn get_away(call: &Call, c: &Connection) -> Result<Value> {
    let mut v = describe(&call.app, c)?;
    // Whoever opens it takes the server into their own network.
    if !crate::superadmin::may(c, call.who())? {
        v["sign_in_url"] = Value::Null;
    }
    Ok(v)
}

pub fn update_away(call: Call, mut body: Body) -> Later<Response> {
    Box::pin(async move {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Want {
            on: Option<bool>,
            #[serde(default)]
            sign_in: bool,
        }
        let want: Want = body.json(1 << 16).await?;
        let v = blocking(move || {
            let app = &call.app;
            let _one = lock(&app.away.changing);
            match want.on {
                Some(true) => turn_on(app, &call)?,
                Some(false) => turn_off(app, &call)?,
                None => {}
            }
            if want.sign_in {
                match &*lock(&app.away.helper) {
                    Some(h) => h.sign_in(),
                    None => return Err(ApiError::invalid("Turn it on first.")),
                }
            }
            app.db.read(|c| describe(app, c))
        })
        .await?;
        Ok(json_reply(200, &v))
    })
}

fn note(tx: &mut Tx, on: bool) -> Result<()> {
    let one = |on: bool| Map::from_iter([("away".to_string(), Value::Bool(on))]);
    config_event(tx, one(!on), one(on))
}

fn turn_on(app: &Arc<App>, call: &Call) -> Result<()> {
    if let Some(why) = why_not(app) {
        return Err(ApiError::invalid(why));
    }
    if !app.db.read(wanted)? {
        let ((), fx) = app.db.write(call.actor.clone(), |tx| {
            set_meta(tx.c, ON, "on")?;
            note(tx, true)
        })?;
        app.after(fx);
    }
    if lock(&app.away.helper).is_none() {
        start(app)?;
    }
    Ok(())
}

fn turn_off(app: &Arc<App>, call: &Call) -> Result<()> {
    if app.db.read(wanted)? {
        let ((), fx) = app.db.write(call.actor.clone(), |tx| {
            tx.c.execute("DELETE FROM meta WHERE name IN (?1, ?2)", [ON, ADDRESS])?;
            note(tx, false)
        })?;
        app.after(fx);
        let _ = app.hints.send(Hint::Away);
    }
    let helper = lock(&app.away.helper).take();
    if let Some(h) = helper {
        h.log_out();
    }
    Ok(())
}

/// Reads where a connection from the helper comes from. Nobody else on this machine knows the secret.
pub async fn admit(app: &App, tcp: &mut tokio::net::TcpStream) -> Option<IpAddr> {
    let read = async {
        let mut line = Vec::new();
        // No more than the line, because what follows is TLS.
        while line.len() < 200 {
            match tcp.read_u8().await.ok()? {
                b'\n' => return Some(line),
                b => line.push(b),
            }
        }
        None
    };
    let line = tokio::time::timeout(Duration::from_secs(5), read).await.ok()??;
    let line = String::from_utf8(line).ok()?;
    let (given, ip) = line.split_once(' ')?;
    // Compared as hashes, so that the time it takes says nothing.
    if secret::stored(given) != secret::stored(&app.away.secret) {
        return None;
    }
    ip.parse().ok()
}
