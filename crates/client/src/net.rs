//! Talking to the server. Calls block the thread they are made on.

use crate::{
    Result,
    away::{Road, Tunnel, is_private, private},
    chip::Proofs,
    config, lock,
    trust::Judge,
};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{Request, body::Incoming};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::{TokioExecutor, TokioTimer},
};
use rustls::pki_types::ServerName;
use serde_json::Value;
use std::{
    fmt,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use trove_core::{id, proto::NO_SUCH_ADDRESS, secret, time::now_ms};

#[derive(Clone, Debug)]
pub enum Fail {
    /// Nobody answered, or the answer broke off.
    Offline(String),
    /// Somebody answered who is not the server that this computer was paired with.
    Stranger,
    /// The server said no.
    Refused { status: u16, code: String, message: String, wait: Option<u64> },
}

impl Fail {
    pub fn code(&self) -> &str {
        match self {
            Fail::Refused { code, .. } => code,
            Fail::Offline(_) => "offline",
            Fail::Stranger => "stranger",
        }
    }
    /// Whether it says something about the connection and nothing about what was asked.
    pub fn is_connection(&self) -> bool {
        match self {
            Fail::Offline(_) | Fail::Stranger => true,
            // Answers of a proxy, or of a server that is busy, not ready or too new.
            Fail::Refused { code, .. } => {
                matches!(
                    code.as_str(),
                    "" | "unauthorized"
                        | "session_expired"
                        | "chip_wrong"
                        | "chip_required"
                        | "rate_limited"
                        | "setup_required"
                        | "unsupported_version"
                )
            }
        }
    }
}

impl fmt::Display for Fail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Fail::Offline(why) => write!(f, "The server cannot be reached: {why}"),
            Fail::Stranger => f.write_str(
                "Another server answers at this address, or this server has lost its identity. Nothing was sent to it",
            ),
            Fail::Refused { message, status, .. } if message.is_empty() => {
                write!(f, "The server answered with error {status}")
            }
            Fail::Refused { message, .. } => f.write_str(message),
        }
    }
}
impl std::error::Error for Fail {}

type Http = Client<HttpsConnector<Road>, Full<Bytes>>;

pub struct Net {
    rt: Arc<tokio::runtime::Runtime>,
    http: Http,
    pub judge: Arc<Judge>,
    /// The one in front is used.
    addresses: Mutex<Vec<String>>,
    /// Whether the order of the addresses changed since it was asked for.
    moved: AtomicBool,
    token: String,
    proofs: Arc<Proofs>,
    /// One thread at a time proves which computer this is. The others learn how it went, and when.
    proving: Mutex<Option<(Instant, Fail)>>,
}

pub struct Answer {
    pub status: u16,
    body: Incoming,
}

const PATIENCE: Duration = Duration::from_secs(60);

pub fn runtime() -> Result<Arc<tokio::runtime::Runtime>> {
    Ok(Arc::new(tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?))
}

impl Net {
    pub fn new(
        rt: Arc<tokio::runtime::Runtime>,
        judge: Arc<Judge>,
        addresses: Vec<String>,
        token: &str,
        tunnel: Tunnel,
    ) -> Net {
        // A certificate for the server's name is as good on the way through the private network.
        let name =
            addresses.iter().find(|a| !is_private(a)).and_then(|a| Some(a.rsplit_once(':')?.0.to_string()));
        let named = move |uri: &hyper::Uri| {
            let host = uri.host().unwrap_or("");
            let host = name.as_deref().filter(|_| private(host).is_some()).unwrap_or(host);
            ServerName::try_from(host.trim_matches(['[', ']']).to_string())
        };
        let mut tcp = HttpConnector::new();
        tcp.enforce_http(false);
        tcp.set_nodelay(true);
        tcp.set_connect_timeout(Some(Duration::from_secs(10)));
        let tls = HttpsConnectorBuilder::new()
            .with_tls_config(judge.config())
            .https_only()
            .with_server_name_resolver(named)
            .enable_all_versions()
            .wrap_connector(Road { tcp, tunnel });
        let http = Client::builder(TokioExecutor::new())
            .pool_timer(TokioTimer::new())
            .timer(TokioTimer::new())
            .http2_initial_stream_window_size(8 << 20)
            .http2_initial_connection_window_size(64 << 20)
            .http2_max_frame_size(256 << 10)
            // Without this, a connection that died while the computer slept looks alive for minutes.
            .http2_keep_alive_interval(Duration::from_secs(20))
            .http2_keep_alive_timeout(Duration::from_secs(20))
            .http2_keep_alive_while_idle(true)
            .build(tls);
        Net {
            rt,
            http,
            judge,
            addresses: Mutex::new(addresses),
            moved: AtomicBool::new(false),
            token: token.into(),
            proofs: Arc::default(),
            proving: Mutex::default(),
        }
    }
    /// Shows the server with the computer's chip which computer this is, if it wants to know.
    pub fn proving(self, proofs: Arc<Proofs>) -> Net {
        Net { proofs, ..self }
    }
    pub fn of(rt: Arc<tokio::runtime::Runtime>, s: &config::Server) -> Net {
        Net::through(rt, s, Tunnel::default())
    }
    /// The same, also through the private network.
    pub fn through(rt: Arc<tokio::runtime::Runtime>, s: &config::Server, tunnel: Tunnel) -> Net {
        let mut all = s.addresses.clone();
        all.extend(s.away.iter().filter(|a| !s.addresses.contains(a)).cloned());
        Net::new(rt, Judge::new(s.trust.clone()), all, &s.token, tunnel)
    }
    /// Asks at this address and no other. The server's name stays the one that its certificate is for.
    pub fn only(self, address: String) -> Net {
        Net { addresses: Mutex::new(vec![address]), ..self }
    }
    pub fn runtime(&self) -> &Arc<tokio::runtime::Runtime> {
        &self.rt
    }
    pub fn address(&self) -> String {
        lock(&self.addresses).first().cloned().unwrap_or_default()
    }
    /// The addresses, if another one is in front now.
    pub fn moved(&self) -> Option<Vec<String>> {
        self.moved.swap(false, Ordering::Relaxed).then(|| lock(&self.addresses).clone())
    }
    /// Puts an address in front, because it is known to work.
    pub fn prefer(&self, address: &str) {
        let mut a = lock(&self.addresses);
        if a.first().is_some_and(|f| f != address) {
            a.retain(|a| a != address);
            a.insert(0, address.into());
            self.moved.store(true, Ordering::Relaxed);
        }
    }
    /// The server has another address in the private network, or none any more.
    pub fn set_away(&self, address: Option<&str>) {
        let mut a = lock(&self.addresses);
        // A computer that was connected through it may know no other.
        if a.iter().any(|a| !is_private(a)) {
            a.retain(|a| !is_private(a));
        }
        if let Some(n) = address.filter(|n| !a.iter().any(|a| a == n)) {
            a.push(n.into());
        }
    }
    fn try_next(&self, failed: &str) {
        let mut a = lock(&self.addresses);
        // Another call may have moved on already.
        if a.len() > 1 && a[0] == failed {
            a.rotate_left(1);
            self.moved.store(true, Ordering::Relaxed);
        }
    }

    async fn start(
        &self,
        pass: &str,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Bytes,
    ) -> std::result::Result<Answer, Fail> {
        let address = self.address();
        // On a slow line, sending takes its time.
        let patience = PATIENCE + Duration::from_secs(body.len() as u64 / 16_000);
        let mut r = Request::builder()
            .method(method)
            .uri(format!("https://{address}{path}"))
            .header("authorization", format!("Bearer {pass}"))
            .header("user-agent", concat!("Trove/", env!("CARGO_PKG_VERSION")));
        for (k, v) in headers {
            r = r.header(*k, *v);
        }
        let r = r.body(Full::new(body)).map_err(|e| Fail::Offline(e.to_string()))?;
        match tokio::time::timeout(patience, self.http.request(r)).await {
            Ok(Ok(r)) => Ok(Answer { status: r.status().as_u16(), body: r.into_body() }),
            Ok(Err(e)) => {
                let stranger = e.is_connect() && self.judge.stranger().is_some();
                self.try_next(&address);
                Err(if stranger { Fail::Stranger } else { Fail::Offline(reason(&e)) })
            }
            Err(_) => {
                self.try_next(&address);
                Err(Fail::Offline("it does not answer".into()))
            }
        }
    }

    /// One request, with its whole answer.
    pub fn send(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Bytes,
    ) -> std::result::Result<Bytes, Fail> {
        let mut all = Vec::new();
        self.read(method, path, headers, body, |b| {
            all.extend_from_slice(&b);
            Ok(())
        })
        .map_err(Broken::fail)?;
        Ok(all.into())
    }

    /// What to send as the credential: the token, or what the server gave for a proof.
    fn pass(&self) -> std::result::Result<String, Fail> {
        if let Some(p) = self.proofs.get(&self.token) {
            return Ok(p);
        }
        let since = Instant::now();
        let mut last = lock(&self.proving);
        if let Some(p) = self.proofs.get(&self.token) {
            return Ok(p);
        }
        // Whoever waited here for a server that does not answer need not find out for themselves.
        if let Some((_, f)) = last.as_ref().filter(|(at, _)| *at > since) {
            return Err(f.clone());
        }
        let done = self.proofs.prove(&self.token, |method, path, body| {
            let json: &[(&str, &str)] = &[("content-type", "application/json")];
            let (headers, body) =
                if body.is_null() { (&[][..], Bytes::new()) } else { (json, body.to_string().into()) };
            let mut all = Vec::new();
            self.once(&self.token, method, path, headers, body, &mut |b| {
                all.extend_from_slice(&b);
                Ok(())
            })
            .map_err(Broken::fail)?;
            serde_json::from_slice(&all)
                .map_err(|_| Fail::Offline("something else than Trove answers there".into()))
        });
        *last = done.as_ref().err().map(|f| (Instant::now(), f.clone()));
        done
    }

    /// One request, with its answer in pieces as it arrives.
    pub fn read(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Bytes,
        mut each: impl FnMut(Bytes) -> Result<()>,
    ) -> std::result::Result<(), Broken> {
        // Keys and one-time codes are no computers, and everybody may ask whether the server is up.
        if !self.proofs.able() || !self.token.starts_with(secret::DEVICE) || path == "/api/v1/health" {
            return self.once(&self.token, method, path, headers, body, &mut each);
        }
        let pass = self.pass()?;
        match self.once(&pass, method, path, headers, body.clone(), &mut each) {
            // The server has forgotten the proof, or wants one now. Nothing was done yet.
            Err(Broken::Net(f))
                if f.code() == "session_expired"
                    || pass == self.token && matches!(f.code(), "unauthorized" | "chip_required") =>
            {
                self.proofs.drop_pass(&self.token, &pass);
                self.once(&self.pass()?, method, path, headers, body, &mut each)
            }
            done => done,
        }
    }

    fn once(
        &self,
        pass: &str,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Bytes,
        each: &mut dyn FnMut(Bytes) -> Result<()>,
    ) -> std::result::Result<(), Broken> {
        // Only the waiting happens in the runtime. `each` may block, so it stays on this thread.
        let mut a = self.rt.block_on(self.start(pass, method, path, headers, body))?;
        if !(200..300).contains(&a.status) {
            let b = self.rt.block_on(async { tokio::time::timeout(PATIENCE, a.body.collect()).await });
            let b = b.ok().and_then(|r| r.ok()).map(|b| b.to_bytes()).unwrap_or_default();
            let v: Value = serde_json::from_slice(&b).unwrap_or_default();
            let text = |n: &str| v["error"][n].as_str().unwrap_or("").to_string();
            let wait = v["error"]["retry_after"].as_u64();
            let (mut code, mut message) = (text("code"), text("message"));
            // Not to be taken for a folder or file that is gone.
            if a.status == 405 && !code.is_empty() || message == NO_SUCH_ADDRESS {
                code = "server_too_old".into();
                message =
                    "Your server runs an older Trove, which cannot do this yet. Update the server".into();
            }
            return Err(Fail::Refused { status: a.status, code, message, wait }.into());
        }
        loop {
            let next = self.rt.block_on(async { tokio::time::timeout(PATIENCE, a.body.frame()).await });
            match next {
                Ok(None) => return Ok(()),
                Ok(Some(Ok(f))) => {
                    if let Ok(d) = f.into_data() {
                        each(d).map_err(Broken::Local)?;
                    }
                }
                Ok(Some(Err(e))) => return Err(Fail::Offline(reason(&e)).into()),
                Err(_) => return Err(Fail::Offline("nothing arrived for a minute".into()).into()),
            }
        }
    }

    pub fn call(&self, method: &str, path: &str, body: &Value) -> std::result::Result<Value, Fail> {
        let mut headers = vec![];
        // Makes it safe to send again when the answer got lost.
        let once = id::new("", now_ms());
        let mut b = Bytes::new();
        if method != "GET" {
            headers.push(("idempotency-key", once.as_str()));
        }
        if !body.is_null() {
            headers.push(("content-type", "application/json"));
            b = body.to_string().into();
        }
        for tries in 0.. {
            match self.send(method, path, &headers, b.clone()) {
                Ok(a) if a.is_empty() => return Ok(Value::Null),
                Ok(a) => {
                    return serde_json::from_slice(&a)
                        .map_err(|_| Fail::Offline("something else than Trove answers there".into()));
                }
                Err(Fail::Offline(_)) if tries < 2 => std::thread::sleep(Duration::from_millis(300)),
                Err(e) => return Err(e),
            }
        }
        unreachable!("the loop ends by returning")
    }
}

/// Why an answer was not read to its end.
#[derive(Debug)]
pub enum Broken {
    Net(Fail),
    /// This computer could not take it.
    Local(crate::Error),
}
impl Broken {
    fn fail(self) -> Fail {
        match self {
            Broken::Net(f) => f,
            Broken::Local(e) => Fail::Offline(e.to_string()),
        }
    }
}
impl From<Fail> for Broken {
    fn from(f: Fail) -> Broken {
        Broken::Net(f)
    }
}

/// The innermost cause, which is the one that says something.
pub(crate) fn reason(e: &dyn std::error::Error) -> String {
    let mut e = e;
    while let Some(s) = e.source() {
        e = s;
    }
    e.to_string()
}
