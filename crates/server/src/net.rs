//! Connections: accepting them, encrypting them and ending them.

use crate::{
    app::{App, Hint, lock},
    away, http,
};
use hyper::{Request, body::Incoming, service::service_fn};
use hyper_util::{
    rt::{TokioExecutor, TokioIo, TokioTimer},
    server::conn::auto::Builder,
};
use std::{
    collections::HashMap,
    convert::Infallible,
    net::{IpAddr, Ipv6Addr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpListener,
    sync::{Semaphore, watch},
};

/// How long a connection may stay on which nobody has signed in, and how long its last requests may then take.
/// The page makes a new one whenever it needs it.
const STAY: Duration = Duration::from_secs(60);
const LEAVE: Duration = Duration::from_secs(30);

/// Connections on which nobody has signed in yet, by address. One address can have only some of the places, or
/// it could keep everybody else out without knowing any key.
#[derive(Default)]
struct Lobby(Mutex<HashMap<IpAddr, usize>>);

/// One of those connections.
pub struct Newcomer {
    lobby: Arc<Lobby>,
    from: IpAddr,
    known: AtomicBool,
}

/// What counts as one address. Whoever has one IPv6 address has all those beside it, too.
pub fn group(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(a) => IpAddr::V6(Ipv6Addr::from_bits(a.to_bits() >> 64 << 64)),
        a => a,
    }
}

impl Lobby {
    fn enter(self: &Arc<Lobby>, from: IpAddr, most: usize) -> Option<Arc<Newcomer>> {
        let from = group(from);
        let mut all = lock(&self.0);
        let n = all.entry(from).or_default();
        if *n >= most {
            return None;
        }
        *n += 1;
        Some(Arc::new(Newcomer { lobby: self.clone(), from, known: AtomicBool::new(false) }))
    }
}

impl Newcomer {
    /// Somebody has signed in on it.
    pub fn admit(&self) {
        if self.known.swap(true, Ordering::Relaxed) {
            return;
        }
        let mut all = lock(&self.lobby.0);
        if let Some(n) = all.get_mut(&self.from) {
            *n -= 1;
            if *n == 0 {
                all.remove(&self.from);
            }
        }
    }
}
impl Drop for Newcomer {
    fn drop(&mut self) {
        self.admit();
    }
}

fn builder(app: &App) -> Builder<TokioExecutor> {
    let small = app.machine.memory < 1 << 30;
    let mut b = Builder::new(TokioExecutor::new());
    b.http1().timer(TokioTimer::new()).header_read_timeout(Duration::from_secs(30)).max_buf_size(256 << 10);
    // The window is what one connection can have on its way. It has to be large for fast networks, and
    // every byte of it may end up in memory.
    b.http2()
        .timer(TokioTimer::new())
        .initial_stream_window_size(if small { 1 << 20 } else { 8 << 20 })
        .initial_connection_window_size(if small { 2 << 20 } else { 32 << 20 })
        .max_frame_size(if small { 64 << 10 } else { 256 << 10 })
        .max_send_buf_size(if small { 256 << 10 } else { 2 << 20 })
        .max_concurrent_streams(if small { 64 } else { 256 })
        .keep_alive_interval(Duration::from_secs(20))
        .keep_alive_timeout(Duration::from_secs(20));
    b
}

/// Serves until `stop` completes, also what `trove-away` brings to `door`, and then lets requests that are under way finish for a while.
pub async fn run(app: Arc<App>, listener: TcpListener, door: TcpListener, stop: impl Future<Output = ()>) {
    let builder = Arc::new(builder(&app));
    // Every connection holds a receiver until it has ended.
    let ending = watch::channel(()).0;
    let places = if app.machine.memory < 1 << 30 { 256 } else { 4096 };
    let (room, lobby) = (Arc::new(Semaphore::new(places)), Arc::new(Lobby::default()));
    let mut stop = std::pin::pin!(stop);
    loop {
        let accepted = tokio::select! {
            a = listener.accept() => a.map(|(s, from)| (s, Some(from.ip()))),
            a = door.accept() => a.map(|(s, _)| (s, None)),
            () = &mut stop => break,
        };
        let (mut tcp, peer) = match accepted {
            Ok(a) => a,
            Err(e) => {
                // Usually too many open files. Waiting lets some close.
                eprintln!("error: cannot accept a connection: {e}");
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        let Ok(place) = room.clone().try_acquire_owned() else {
            app.db.meter.refused();
            continue;
        };
        let _ = tcp.set_nodelay(true);
        let (app, builder, over, lobby) = (app.clone(), builder.clone(), ending.subscribe(), lobby.clone());
        tokio::spawn(async move {
            let peer = match peer {
                Some(p) => p,
                None => match away::admit(&app, &mut tcp).await {
                    Some(p) => p,
                    None => return,
                },
            };
            let Some(who) = lobby.enter(peer, places / 4) else {
                app.db.meter.refused();
                return;
            };
            match app.tls.as_ref().map(crate::tls::Tls::config) {
                Some(config) => {
                    let hello = tokio_rustls::TlsAcceptor::from(config).accept(tcp);
                    if let Ok(Ok(s)) = tokio::time::timeout(Duration::from_secs(10), hello).await {
                        serve(app, &builder, over, s, peer, who).await;
                    }
                }
                None => serve(app, &builder, over, tcp, peer, who).await,
            }
            drop(place);
        });
    }
    drop(listener);
    app.stopping.store(true, Ordering::Relaxed);
    let _ = app.hints.send(Hint::Shutdown);
    let _ = ending.send(());
    let _ = tokio::time::timeout(Duration::from_secs(8), ending.closed()).await;
}

async fn serve(
    app: Arc<App>,
    builder: &Builder<TokioExecutor>,
    mut stop: watch::Receiver<()>,
    io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    peer: IpAddr,
    who: Arc<Newcomer>,
) {
    let w = who.clone();
    let service = service_fn(move |mut req: Request<Incoming>| {
        let app = app.clone();
        req.extensions_mut().insert(w.clone());
        async move { Ok::<_, Infallible>(http::serve(app, req, peer).await) }
    });
    let mut conn = std::pin::pin!(builder.serve_connection(TokioIo::new(io), service));
    // Errors here are clients that went away.
    tokio::select! {
        _ = conn.as_mut() => return,
        _ = stop.changed() => {
            conn.as_mut().graceful_shutdown();
            let _ = conn.await;
            return;
        }
        () = stay(&who, STAY) => conn.as_mut().graceful_shutdown(),
    }
    tokio::select! {
        _ = conn.as_mut() => {}
        // Whatever is still on its way is not taken, or not read.
        () = stay(&who, LEAVE) => {}
    }
}

/// Ends after a time if nobody has signed in by then, and otherwise never.
async fn stay(who: &Newcomer, time: Duration) {
    tokio::time::sleep(time).await;
    if who.known.load(Ordering::Relaxed) {
        std::future::pending().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_counts_as_one_address() {
        let same = |a: &str, b: &str| group(a.parse().unwrap()) == group(b.parse().unwrap());
        assert!(same("2001:db8:1:2::3", "2001:db8:1:2:ffff::9") && same("::ffff:10.0.0.1", "10.0.0.1"));
        assert!(!same("2001:db8:1:2::3", "2001:db8:1:3::3") && !same("10.0.0.1", "10.0.0.2"));
    }

    #[test]
    fn places_for_strangers() {
        let lobby = Arc::new(Lobby::default());
        let enter = |a: &str| lobby.enter(a.parse().unwrap(), 2);
        let (a, b) = (enter("192.0.2.1").unwrap(), enter("::ffff:192.0.2.1").unwrap());
        assert!(enter("192.0.2.1").is_none());
        // Others are not affected, and neighbours in IPv6 count as one.
        let _c = (enter("192.0.2.2").unwrap(), enter("2001:db8::1").unwrap(), enter("2001:db8::2").unwrap());
        assert!(enter("2001:db8::3").is_none() && enter("2001:db8:0:1::1").is_some());
        // Whoever has signed in makes room, and only once.
        a.admit();
        a.admit();
        let d = enter("192.0.2.1").unwrap();
        drop(a);
        assert!(enter("192.0.2.1").is_none());
        drop((b, d));
        assert!(!lock(&lobby.0).contains_key(&"192.0.2.1".parse::<IpAddr>().unwrap()));
    }
}
