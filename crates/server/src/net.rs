//! Connections: accepting them, encrypting them and ending them.

use crate::{app::App, app::Hint, away, http};
use hyper::service::service_fn;
use hyper_util::{
    rt::{TokioExecutor, TokioIo, TokioTimer},
    server::{conn::auto::Builder, graceful::GracefulShutdown},
};
use std::{
    convert::Infallible,
    net::IpAddr,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpListener,
    sync::Semaphore,
};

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
    let graceful = GracefulShutdown::new();
    let room = Arc::new(Semaphore::new(if app.machine.memory < 1 << 30 { 256 } else { 4096 }));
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
        let (app, builder, watcher) = (app.clone(), builder.clone(), graceful.watcher());
        tokio::spawn(async move {
            let peer = match peer {
                Some(p) => p,
                None => match away::admit(&app, &mut tcp).await {
                    Some(p) => p,
                    None => return,
                },
            };
            match app.tls.as_ref().map(crate::tls::Tls::config) {
                Some(config) => {
                    let hello = tokio_rustls::TlsAcceptor::from(config).accept(tcp);
                    if let Ok(Ok(s)) = tokio::time::timeout(Duration::from_secs(10), hello).await {
                        serve(app, &builder, watcher, s, peer).await;
                    }
                }
                None => serve(app, &builder, watcher, tcp, peer).await,
            }
            drop(place);
        });
    }
    drop(listener);
    app.stopping.store(true, Ordering::Relaxed);
    let _ = app.hints.send(Hint::Shutdown);
    let _ = tokio::time::timeout(Duration::from_secs(8), graceful.shutdown()).await;
}

async fn serve(
    app: Arc<App>,
    builder: &Builder<TokioExecutor>,
    watcher: hyper_util::server::graceful::Watcher,
    io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    peer: IpAddr,
) {
    let service = service_fn(move |req| {
        let app = app.clone();
        async move { Ok::<_, Infallible>(http::serve(app, req, peer).await) }
    });
    let conn = builder.serve_connection(TokioIo::new(io), service);
    // Errors here are clients that went away.
    let _ = watcher.watch(conn).await;
}
