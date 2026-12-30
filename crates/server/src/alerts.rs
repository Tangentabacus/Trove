//! Telling people about problems while they are not looking (docs/alerts.md): by email, and on the phone
//! through ntfy.

use crate::{
    app::{App, lock},
    config::valid_host,
    db::{Tx, meta, set_meta},
    error::{ApiError, Code, Result},
    event::{Actor, Event},
    http::{Body, Response, blocking, json_reply},
    ops::{Call, Later},
    problems::{self, Problem},
};
use lettre::{
    Message, SmtpTransport, Transport,
    message::{Mailbox, header::ContentType},
    transport::smtp::{
        authentication::Credentials,
        client::{Certificate, Tls, TlsParameters},
    },
};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    net::{TcpStream, ToSocketAddrs},
    sync::{Arc, Mutex, atomic::Ordering},
    time::Duration,
};
use trove_core::time::{format as when, now_ms};

const MINUTE: i64 = 60_000;
/// How often people hear again about a serious problem that lasts.
const REMIND: i64 = 3 * crate::config::DAY;
/// How long a problem has to be gone before it counts as solved, so that one that comes and goes does not
/// send a message each time.
const SETTLED: i64 = 30 * MINUTE;
const PATIENCE: Duration = Duration::from_secs(20);
/// The kind of the problem that alerts themselves do not arrive.
pub const LOST: &str = "alerts_lost";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Email {
    pub to: String,
    pub from: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Push {
    pub url: String,
}

/// Where alerts go.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Ways {
    pub email: Option<Email>,
    pub push: Option<Push>,
}

impl Ways {
    /// The names of the ways in use, as people read them.
    fn names(&self) -> Vec<&'static str> {
        let all = [self.email.as_ref().map(|_| "email"), self.push.as_ref().map(|_| "phone")];
        all.into_iter().flatten().collect()
    }
}

/// A problem that was seen, and what people know of it.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Known {
    kind: String,
    serious: bool,
    wait: i64,
    title: String,
    text: String,
    since: i64,
    told: Option<i64>,
    gone: Option<i64>,
}

/// Kept in the database too, so that a restart does not repeat messages.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct State {
    known: BTreeMap<String, Known>,
    /// Ways that did not work the last time, and why.
    failed: BTreeMap<String, String>,
}

#[derive(Default)]
struct Inner {
    ways: Ways,
    state: State,
    /// Attempts in a row in which nothing arrived, and when to try again.
    vain: u32,
    again: i64,
}

/// In memory first: when the disk is full, the database cannot be written, and just then alerts matter.
#[derive(Default)]
pub struct Alerts(Mutex<Inner>);

impl Alerts {
    pub fn load(c: &Connection) -> Result<Alerts> {
        // What a newer version wrote is not worth refusing to start for.
        let read = |name| -> Result<Value> {
            Ok(meta(c, name)?.and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default())
        };
        let inner = Inner {
            ways: serde_json::from_value(read("alerts")?).unwrap_or_default(),
            state: serde_json::from_value(read("problems")?).unwrap_or_default(),
            ..Inner::default()
        };
        Ok(Alerts(Mutex::new(inner)))
    }
    pub fn failures(&self) -> BTreeMap<String, String> {
        lock(&self.0).state.failed.clone()
    }
    /// Since when a problem has been there.
    pub fn since(&self, id: &str) -> Option<i64> {
        lock(&self.0).state.known.get(id).map(|k| k.since)
    }
}

/// What there is to say now.
#[derive(Debug, Default, PartialEq)]
struct News {
    /// ID, title and text.
    wrong: Vec<(String, String, String)>,
    solved: Vec<(String, String, String)>,
    serious: bool,
}

impl State {
    /// Takes in what is wrong now. Returns whether anything changed.
    fn update(&mut self, now: i64, current: &[Problem]) -> bool {
        let before = serde_json::to_string(&self.known).unwrap_or_default();
        for k in self.known.values_mut() {
            k.gone = k.gone.or(Some(now));
        }
        for p in current {
            let k = self.known.entry(p.id()).or_insert_with(|| Known {
                kind: p.kind.into(),
                serious: p.serious,
                wait: p.wait,
                title: p.title.into(),
                text: String::new(),
                since: now,
                told: None,
                gone: None,
            });
            (k.gone, k.serious, k.wait) = (None, p.serious, p.wait);
            (k.title, k.text) = (p.title.into(), clip(&p.text));
        }
        // Nobody has to hear that something is solved which they never heard of.
        self.known.retain(|_, k| k.gone.is_none() || (k.told.is_some() && k.kind != LOST));
        serde_json::to_string(&self.known).unwrap_or_default() != before
    }

    fn news(&self, now: i64) -> News {
        let mut out = News::default();
        for (id, k) in &self.known {
            let line = || (id.clone(), k.title.clone(), k.text.clone());
            match (k.gone, k.told) {
                (Some(t), _) if now - t >= SETTLED => out.solved.push(line()),
                (Some(_), _) => {}
                (None, None) if now - k.since >= k.wait * MINUTE => out.wrong.push(line()),
                (None, Some(t)) if k.serious && now - t >= REMIND => out.wrong.push(line()),
                _ => continue,
            }
            out.serious |= k.serious && k.gone.is_none();
        }
        out
    }

    fn told(&mut self, now: i64, news: &News) {
        for (id, ..) in &news.wrong {
            if let Some(k) = self.known.get_mut(id) {
                k.told = Some(now);
            }
        }
        for (id, ..) in &news.solved {
            self.known.remove(id);
        }
    }
}

fn clip(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).take(400).collect()
}

impl News {
    /// Without what this way cannot be told, which is that it does not work itself.
    fn without(&self, way: &str) -> News {
        let own = format!("{LOST}:{way}");
        let wrong = self.wrong.iter().filter(|p| p.0 != own).cloned().collect();
        News { wrong, solved: self.solved.clone(), serious: self.serious }
    }
    fn is_empty(&self) -> bool {
        self.wrong.is_empty() && self.solved.is_empty()
    }
    fn subject(&self) -> String {
        let (list, first) =
            if self.wrong.is_empty() { (&self.solved, "Solved: ") } else { (&self.wrong, "") };
        let more = if list.len() > 1 { format!(" and {} more", list.len() - 1) } else { String::new() };
        format!("{first}{}{more}", list.first().map_or("", |p| &p.1))
    }
    /// At most about 3,000 characters. ntfy takes 4,096 bytes.
    fn body(&self) -> String {
        let solved = self.solved.iter().map(|p| format!("Solved: {}. It was: {}", p.1, p.2));
        let all: Vec<String> = self.wrong.iter().map(|p| p.2.clone()).chain(solved).collect();
        let (mut out, mut n) = (String::new(), 0);
        for t in &all {
            if !out.is_empty() && out.len() + t.len() > 3000 {
                break;
            }
            out += &format!("{}{t}", if n > 0 { "\n\n" } else { "" });
            n += 1;
        }
        if n < all.len() {
            out += &format!("\n\nAnd {} more. Open Trove to see all of them.", all.len() - n);
        }
        out
    }
}

/// Runs until the server stops.
pub fn run(app: &Arc<App>) {
    while !app.stopping.load(Ordering::Relaxed) {
        crate::library::nap(app, Duration::from_secs(60));
        if !app.stopping.load(Ordering::Relaxed) && !app.open_setup() {
            tick(app, now_ms());
        }
    }
}

/// Looks once, and tells people if there is news.
pub fn tick(app: &App, now: i64) {
    let found = app.db.read(|c| problems::current(app, c, now));
    let (mut dirty, ways, news) = {
        let mut a = lock(&app.alerts.0);
        let dirty = match found {
            Ok(list) => a.state.update(now, &list),
            // The rest is unknown then, which is not the same as solved.
            Err(e) => {
                eprintln!("error: cannot look for problems: {}", e.message);
                false
            }
        };
        let news = a.state.news(now);
        if a.ways.names().is_empty() {
            // Without anybody to tell, what is over can go.
            for (id, ..) in &news.solved {
                a.state.known.remove(id);
            }
        }
        (dirty, a.ways.clone(), if now < a.again { News::default() } else { news })
    };
    let tries: Vec<_> = ways
        .names()
        .into_iter()
        .map(|w| (w, news.without(w)))
        .filter(|(_, n)| !n.is_empty())
        .map(|(w, n)| (w, deliver(&ways, w, &message(app, &n))))
        .collect();
    if !tries.is_empty() {
        dirty = true;
        settle(app, now, &news, &tries);
    }
    if dirty {
        keep(app);
    }
}

/// Remembers what arrived.
fn settle(app: &App, now: i64, news: &News, tries: &[(&'static str, Result<()>)]) {
    let ok: Vec<&str> = tries.iter().filter(|t| t.1.is_ok()).map(|t| t.0).collect();
    let titles: Vec<&str> = news.wrong.iter().chain(&news.solved).map(|p| p.1.as_str()).collect();
    let data = |ways: &[&str]| json!({"ways": ways, "titles": titles});
    if !ok.is_empty() {
        let msg = format!("Alert sent by {}: {}", ok.join(" and "), news.subject());
        app.log_event(&Actor::none(), Event::new("server.alert", msg).data(data(&ok)));
    }
    let mut a = lock(&app.alerts.0);
    if ok.is_empty() {
        a.vain += 1;
        // 2, 4, 8 minutes and so on, up to an hour.
        a.again = now + (MINUTE << a.vain.min(6)).min(60 * MINUTE);
    } else {
        (a.vain, a.again) = (0, 0);
        a.state.told(now, news);
    }
    for (way, r) in tries {
        note(app, &mut a.state, way, r, data(&[*way]));
    }
}

/// Writes down whether a way works. The log hears of it once and not at every attempt.
fn note(app: &App, state: &mut State, way: &str, r: &Result<()>, data: Value) {
    match r {
        Ok(()) => drop(state.failed.remove(way)),
        Err(e) => {
            if state.failed.insert(way.into(), clip(&e.message)).is_none() {
                let msg = format!("An alert by {way} could not be sent: {}", e.message);
                app.log_event(&Actor::none(), Event::new("server.alert", msg).result("failed").data(data));
            }
        }
    }
}

fn keep(app: &App) {
    let state = serde_json::to_string(&lock(&app.alerts.0).state).unwrap_or_default();
    // Not logged as an event: a full disk is the usual reason, and the alert is on its way.
    if let Err(e) = app.db.write(Actor::none(), |tx| set_meta(tx.c, "problems", &state)) {
        eprintln!("error: cannot write down which alerts were sent: {}", e.message);
    }
}

// Sending ---------------------------------------------------------------------------

struct Letter {
    subject: String,
    body: String,
    /// Where to go. Not sent through the push service, because it tells where the server is.
    link: String,
    serious: bool,
}

fn message(app: &App, news: &News) -> Letter {
    Letter {
        subject: format!("{}: {}", app.config().server_name, news.subject()),
        body: news.body(),
        link: app.origin(),
        serious: news.serious,
    }
}

fn deliver(ways: &Ways, way: &str, l: &Letter) -> Result<()> {
    match (way, &ways.email, &ways.push) {
        ("email", Some(e), _) => send_email(e, l, None),
        ("phone", _, Some(p)) => send_push(p, l),
        _ => Ok(()),
    }
}

fn unsent(message: impl Into<String>) -> ApiError {
    ApiError::new(Code::Internal, message)
}

fn send_email(e: &Email, l: &Letter, trust: Option<Certificate>) -> Result<()> {
    let address = |s: &str| s.parse().map_err(|_| ApiError::invalid(format!("{s} is not an email address")));
    let mail = Message::builder()
        .from(Mailbox::new(Some("Trove".into()), address(&e.from)?))
        .to(Mailbox::new(None, address(&e.to)?))
        .subject(&l.subject)
        .header(ContentType::TEXT_PLAIN)
        .body(format!("{}\n\nOpen Trove: {}\n", l.body, l.link))
        .map_err(|x| unsent(format!("The email could not be written: {x}")))?;
    let mut tls = TlsParameters::builder(e.host.clone());
    if let Some(c) = trust {
        tls = tls.add_root_certificate(c);
    }
    let tls = tls.build_rustls().map_err(|x| unsent(x.to_string()))?;
    // A password never goes over the wire in the clear.
    let tls = if e.port == 465 { Tls::Wrapper(tls) } else { Tls::Required(tls) };
    let mut t = SmtpTransport::builder_dangerous(&e.host).port(e.port).tls(tls).timeout(Some(PATIENCE));
    if !e.password.is_empty() {
        t = t.credentials(Credentials::new(e.user.clone(), e.password.clone()));
    }
    match t.build().send(&mail) {
        Ok(_) => Ok(()),
        Err(x) if x.status().is_some_and(|c| matches!(c.to_string().as_str(), "530" | "534" | "535")) => {
            Err(unsent(format!("{} did not accept the user name and password", e.host)).hint(
                "Gmail, iCloud and Yahoo want an app password here, which you make in the settings of that account.",
            ))
        }
        Err(x) => Err(unsent(format!("{} did not take the email: {}", e.host, whole(&x)))),
    }
}

/// An error with its causes.
fn whole(e: &dyn std::error::Error) -> String {
    let mut out = e.to_string();
    let mut e = e.source();
    while let Some(x) = e {
        let t = x.to_string();
        if !out.contains(&t) {
            out += &format!(": {t}");
        }
        e = x.source();
    }
    out
}

/// `https://ntfy.sh/topic` → whether it is encrypted, the host with its port, and the topic.
fn split_url(url: &str) -> Option<(bool, &str, &str)> {
    let (tls, rest) = match url.strip_prefix("https://") {
        Some(r) => (true, r),
        None => (false, url.strip_prefix("http://")?),
    };
    let (host, topic) = rest.split_once('/')?;
    crate::config::split_address(host)?;
    let fine = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    ((1..=64).contains(&topic.len()) && topic.bytes().all(fine)).then_some((tls, host, topic))
}

// The same provider as everywhere else in Trove.
#[allow(deprecated)]
fn send_push(p: &Push, l: &Letter) -> Result<()> {
    let bad = || ApiError::invalid("The address must look like https://ntfy.sh/a-long-secret-name");
    let (tls, host, topic) = split_url(&p.url).ok_or_else(bad)?;
    let (name, port) = crate::config::split_address(host).ok_or_else(bad)?;
    let port = port.unwrap_or(if tls { 443 } else { 80 });
    let body = json!({
        "topic": topic, "title": l.subject, "message": l.body, "priority": if l.serious { 4 } else { 3 }
    })
    .to_string();
    let head = format!(
        "POST / HTTP/1.1\r\nhost: {host}\r\nuser-agent: Trove\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    let lost = |e: std::io::Error| unsent(format!("{name} cannot be reached: {e}"));
    let answer = (|| {
        let tcp = connect(name, port)?;
        if !tls {
            return exchange(tcp, &head, &body);
        }
        let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(std::io::Error::other)?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let to = name.to_string().try_into().map_err(std::io::Error::other)?;
        let c = rustls::ClientConnection::new(Arc::new(config), to).map_err(std::io::Error::other)?;
        exchange(rustls::StreamOwned::new(c, tcp), &head, &body)
    })()
    .map_err(lost)?;
    let status = answer.split(' ').nth(1).unwrap_or("nothing");
    if status.starts_with('2') {
        return Ok(());
    }
    let why = answer.split_once("\r\n\r\n").and_then(|(_, b)| {
        let v: Value = serde_json::from_str(b.get(b.find('{')?..=b.rfind('}')?)?).ok()?;
        Some(format!(": {}", clip(v["error"].as_str()?)))
    });
    Err(unsent(format!("{name} answered {}{}", clip(status), why.unwrap_or_default())))
}

fn connect(name: &str, port: u16) -> std::io::Result<TcpStream> {
    let mut last = std::io::Error::other("it has no address");
    for a in (name, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&a, PATIENCE / 2) {
            Ok(s) => {
                s.set_read_timeout(Some(PATIENCE))?;
                s.set_write_timeout(Some(PATIENCE))?;
                return Ok(s);
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn exchange(mut s: impl Read + Write, head: &str, body: &str) -> std::io::Result<String> {
    s.write_all(head.as_bytes())?;
    s.write_all(body.as_bytes())?;
    s.flush()?;
    let mut out = Vec::new();
    // Some servers hang up without saying goodbye. What came before that counts.
    match s.take(16 << 10).read_to_end(&mut out) {
        Err(e) if out.is_empty() => Err(e),
        _ => Ok(String::from_utf8_lossy(&out).into_owned()),
    }
}

// Operations ------------------------------------------------------------------------

/// The settings without the password.
fn shown(w: &Ways) -> Value {
    json!({
        "email": w.email.as_ref().map(|e| json!({
            "to": e.to, "from": e.from, "host": e.host, "port": e.port, "user": e.user,
            "password_set": !e.password.is_empty()
        })),
        "push": w.push.as_ref().map(|p| json!({"url": p.url})),
    })
}

pub fn get_alerts(call: &Call, _: &Connection) -> Result<Value> {
    let a = lock(&call.app.alerts.0);
    let mut v = shown(&a.ways);
    v["failed"] = json!(a.state.failed);
    Ok(v)
}

pub fn update_alerts(call: &Call, tx: &mut Tx) -> Result<Value> {
    let old: Ways = meta(tx.c, "alerts")?.and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default();
    let mut new = old.clone();
    if let Some(v) = call.args.get("email") {
        new.email = if v.is_null() { None } else { Some(email(v, old.email.as_ref())?) };
    }
    if let Some(v) = call.args.get("push") {
        new.push = if v.is_null() { None } else { Some(push(v)?) };
    }
    if new != old {
        set_meta(tx.c, "alerts", &serde_json::to_string(&new)?)?;
        // The log is for more eyes than the settings, so it does not get the addresses.
        let names = new.names();
        let msg = match &names[..] {
            [] => format!("{} turned alerts off", tx.who.label()),
            n => format!("{} changed alerts. They go by {}", tx.who.label(), n.join(" and ")),
        };
        let data = json!({"before": {"alerts": old.names()}, "after": {"alerts": names}});
        tx.event(Event::new("config.updated", msg).data(data))?;
        tx.fx.alerts = true;
    }
    Ok(shown(&new))
}

fn email(v: &Value, old: Option<&Email>) -> Result<Email> {
    let text = |n: &str| v[n].as_str().map(str::trim).unwrap_or_default().to_string();
    let is_address = |s: &str| s.parse::<lettre::Address>().is_ok();
    let to = text("to");
    if !is_address(&to) {
        return Err(ApiError::invalid("email.to must be an email address"));
    }
    let host = text("host");
    if !valid_host(&host) {
        return Err(ApiError::invalid(
            "email.host must be the name of a mail server, such as smtp.example.com",
        ));
    }
    let port = match &v["port"] {
        Value::Null => Some(465),
        p => p.as_u64().and_then(|p| u16::try_from(p).ok()).filter(|p| *p > 0),
    };
    let port = port.ok_or_else(|| ApiError::invalid("email.port must be a whole number from 1 to 65535"))?;
    let user = Some(text("user")).filter(|u| !u.is_empty()).unwrap_or_else(|| to.clone());
    let from = Some(text("from")).filter(|f| !f.is_empty());
    let from = from.unwrap_or_else(|| if is_address(&user) { user.clone() } else { to.clone() });
    if !is_address(&from) {
        return Err(ApiError::invalid("email.from must be an email address"));
    }
    let password = match (v["password"].as_str(), old) {
        (Some(p), _) => p.into(),
        // Otherwise somebody could have the saved password sent to a server of their own.
        (None, Some(o)) if (&o.host, o.port, &o.user) == (&host, port, &user) => o.password.clone(),
        (None, Some(o)) if !o.password.is_empty() => {
            return Err(ApiError::invalid(
                "Enter the password again, because the mail server or user changed",
            ));
        }
        _ => String::new(),
    };
    // Google shows app passwords in groups of four.
    let password = if host.ends_with("gmail.com") { password.replace(' ', "") } else { password };
    Ok(Email { to, from, host, port, user, password })
}

fn push(v: &Value) -> Result<Push> {
    let url = v["url"].as_str().unwrap_or_default().trim().trim_end_matches('/');
    match split_url(url) {
        Some(_) => Ok(Push { url: url.into() }),
        None => Err(ApiError::invalid("push.url must look like https://ntfy.sh/a-long-secret-name")
            .hint("The name can have letters, digits, - and _, and up to 64 of them.")),
    }
}

/// Takes over new settings after they are stored.
pub fn reload(app: &App) {
    let Ok(fresh) = app.db.read(Alerts::load) else { return };
    let ways = fresh.0.into_inner().unwrap_or_else(|e| e.into_inner()).ways;
    let mut a = lock(&app.alerts.0);
    if a.ways.email != ways.email {
        a.state.failed.remove("email");
    }
    if a.ways.push != ways.push {
        a.state.failed.remove("phone");
    }
    a.ways = ways;
    (a.vain, a.again) = (0, 0);
}

/// Sends a message by every way at once and says how it went.
pub fn test_alerts(call: Call, _: Body) -> Later<Response> {
    Box::pin(async move {
        let v = blocking(move || {
            let app = &call.app;
            let ways = lock(&app.alerts.0).ways.clone();
            let l = Letter {
                subject: format!("{}: Alerts work", app.config().server_name),
                body: "This is a test. Trove will write to you here when something is wrong.".into(),
                link: app.origin(),
                serious: false,
            };
            let mut out = json!({});
            for way in ways.names() {
                let r = deliver(&ways, way, &l);
                note(
                    app,
                    &mut lock(&app.alerts.0).state,
                    way,
                    &r,
                    json!({"ways": [way], "titles": ["Test"]}),
                );
                out[way] = match &r {
                    Ok(()) => json!({"sent": true}),
                    Err(e) => json!({"sent": false, "error": e.message, "hint": e.hint}),
                };
            }
            keep(app);
            let names: Vec<&str> = ways.names();
            let msg = format!("{} tested alerts", call.actor.label());
            app.log_event(
                &call.actor,
                Event::new("server.alert", msg).data(json!({"ways": names, "titles": ["Test"]})),
            );
            out["at"] = when(now_ms()).into();
            Ok(out)
        })
        .await?;
        Ok(json_reply(200, &v))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader},
        net::TcpListener,
    };

    fn problem(kind: &'static str, serious: bool, wait: i64) -> Problem {
        Problem {
            kind,
            about: "x".into(),
            serious,
            wait,
            title: kind,
            text: format!("{kind}!"),
            detail: None,
        }
    }
    fn titles(list: &[(String, String, String)]) -> Vec<&str> {
        list.iter().map(|p| p.1.as_str()).collect()
    }

    #[test]
    fn one_problem_from_start_to_end() {
        let mut s = State::default();
        let disk = || [problem("disk", true, 10)];
        assert!(s.update(0, &disk()));
        assert!(!s.update(MINUTE, &disk()));
        assert!(s.news(9 * MINUTE).is_empty(), "too early");
        let n = s.news(10 * MINUTE);
        assert_eq!((titles(&n.wrong), n.serious), (vec!["disk"], true));
        // Not told yet, so it stays news.
        assert_eq!(s.news(11 * MINUTE), n);
        s.told(11 * MINUTE, &n);
        assert!(s.news(12 * MINUTE).is_empty());
        assert_eq!(titles(&s.news(11 * MINUTE + REMIND).wrong), ["disk"]);
        // Gone for a moment, and back.
        s.update(20 * MINUTE, &[]);
        assert!(s.news(20 * MINUTE + SETTLED - 1).is_empty());
        s.update(25 * MINUTE, &disk());
        assert!(s.news(70 * MINUTE).is_empty());
        // Gone for good.
        s.update(80 * MINUTE, &[]);
        let n = s.news(80 * MINUTE + SETTLED);
        assert_eq!((titles(&n.solved), n.wrong.len(), n.serious), (vec!["disk"], 0, false));
        s.told(120 * MINUTE, &n);
        assert!(s.known.is_empty());
    }

    #[test]
    fn what_nobody_heard_of_ends_quietly() {
        let mut s = State::default();
        s.update(0, &[problem("disk", true, 10)]);
        s.update(5 * MINUTE, &[]);
        assert!(s.known.is_empty());
    }

    #[test]
    fn lesser_problems_are_told_once() {
        let mut s = State::default();
        s.update(0, &[problem("silent", false, 0)]);
        let n = s.news(0);
        s.told(0, &n);
        assert!(s.news(100 * REMIND).is_empty());
    }

    #[test]
    fn messages_stay_small() {
        let line = |i: usize| (i.to_string(), "Disk nearly full".to_string(), "ü".repeat(400));
        let n = News { wrong: (0..50).map(line).collect(), ..News::default() };
        assert_eq!(n.subject(), "Disk nearly full and 49 more");
        assert!(n.body().len() < 4000 && n.body().contains("And 47 more"), "{}", n.body().len());
    }

    #[test]
    fn addresses_of_topics() {
        assert_eq!(split_url("https://ntfy.sh/ab-c_1"), Some((true, "ntfy.sh", "ab-c_1")));
        assert_eq!(split_url("http://nas.local:90/x"), Some((false, "nas.local:90", "x")));
        for bad in [
            "ntfy.sh/x",
            "https://ntfy.sh",
            "https://ntfy.sh/",
            "https://ntfy.sh/a/b",
            "https://a b/x",
            "https://h\r\n/x",
        ] {
            assert_eq!(split_url(bad), None, "{bad}");
        }
    }

    /// A mail server for one connection. Returns what it was told.
    fn mail_server(wrapped: bool, accept: bool) -> (u16, Certificate, std::thread::JoinHandle<String>) {
        let made = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let cert = Certificate::from_pem(made.cert.pem().as_bytes()).unwrap();
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(made.signing_key.serialize_der());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![made.cert.der().clone()], key.into())
            .unwrap();
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let run = std::thread::spawn(move || {
            let (mut tcp, _) = l.accept().unwrap();
            let mut said = String::new();
            if !wrapped {
                let mut lines = BufReader::new(tcp.try_clone().unwrap());
                tcp.write_all(b"220 hi\r\n").unwrap();
                for answer in ["250-localhost\r\n250 STARTTLS\r\n", "220 go\r\n"] {
                    lines.read_line(&mut said).unwrap();
                    tcp.write_all(answer.as_bytes()).unwrap();
                }
            }
            let c = rustls::ServerConnection::new(Arc::new(config)).unwrap();
            let mut s = BufReader::new(rustls::StreamOwned::new(c, tcp));
            if wrapped {
                s.get_mut().write_all(b"220 hi\r\n").unwrap();
            }
            let mut data = false;
            loop {
                let mut line = String::new();
                if s.read_line(&mut line).unwrap_or(0) == 0 {
                    return said;
                }
                said += &line;
                let answer = match line.trim_end() {
                    "." => "250 taken\r\n",
                    _ if data => continue,
                    x if x.starts_with("EHLO") => "250-localhost\r\n250 AUTH PLAIN\r\n",
                    x if x.starts_with("AUTH") && !accept => "535 5.7.8 no\r\n",
                    x if x.starts_with("AUTH") => "235 fine\r\n",
                    "DATA" => "354 go on\r\n",
                    _ => "250 fine\r\n",
                };
                data = answer.starts_with("354") || (data && line.trim_end() != ".");
                s.get_mut().write_all(answer.as_bytes()).unwrap();
            }
        });
        (port, cert, run)
    }

    fn letter() -> Letter {
        Letter {
            subject: "Zoës server: Disk nearly full".into(),
            body: "It is full.\n.\nReally".into(),
            link: "https://nas".into(),
            serious: true,
        }
    }
    fn to(port: u16) -> Email {
        let me = "sam@example.com".to_string();
        Email {
            to: me.clone(),
            from: me.clone(),
            host: "localhost".into(),
            port,
            user: me,
            password: "secret".into(),
        }
    }

    #[test]
    fn emails_arrive_encrypted() {
        let (port, cert, run) = mail_server(false, true);
        send_email(&to(port), &letter(), Some(cert)).unwrap();
        let said = run.join().unwrap();
        let place = |s: &str| said.find(s).unwrap_or_else(|| panic!("{s} is not in {said}"));
        assert!(place("STARTTLS") < place("AUTH PLAIN"), "{said}");
        assert!(place("MAIL FROM:<sam@example.com>") < place("RCPT TO:<sam@example.com>"));
        assert!(said.contains("Subject: =?utf-8?b?"), "{said}");
        // A line with one dot would end the message.
        assert!(said.contains("\r\n..\r\nReally") && said.contains("Open Trove: https://nas"), "{said}");
    }

    #[test]
    fn a_wrong_password_is_explained() {
        let (port, cert, _run) = mail_server(false, false);
        let e = send_email(&to(port), &letter(), Some(cert)).unwrap_err();
        assert!(e.message.contains("did not accept") && e.hint.unwrap().contains("app password"));
    }

    #[test]
    fn a_stranger_gets_no_password() {
        let (port, _, _run) = mail_server(false, true);
        let e = send_email(&to(port), &letter(), None).unwrap_err();
        assert!(e.message.contains("certificate"), "{}", e.message);
    }
}
