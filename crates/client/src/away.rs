//! Reaching the server away from home, through Trove's own Tailscale (docs/away.md).

use crate::{Result, lock, system};
use hyper::Uri;
use hyper_util::{client::legacy::connect::HttpConnector, rt::TokioIo};
use std::{
    future::Future,
    io,
    net::{IpAddr, Ipv4Addr},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use trove_core::secret;
use trove_engine::away::{self, Helper, Start, State};

/// The port at which `trove-away` takes requests for connections, and the secret that it wants to hear.
/// Empty while it is not connected.
pub type Tunnel = Arc<Mutex<Option<(u16, String)>>>;

/// The address in the private network, if a host is one.
pub fn private(host: &str) -> Option<IpAddr> {
    host.trim_matches(['[', ']']).parse().ok().filter(|ip| away::is_private(*ip))
}
/// The same for a host with a port.
pub fn is_private(address: &str) -> bool {
    private(address.rsplit_once(':').map_or(address, |a| a.0)).is_some()
}

/// Makes connections: into the private network through `trove-away` if it runs, and all others in the
/// ordinary way. Without it, a Tailscale that is installed on the computer may know the way.
#[derive(Clone)]
pub struct Road {
    pub tcp: HttpConnector,
    pub tunnel: Tunnel,
}

type Going = Pin<Box<dyn Future<Output = Result<TokioIo<TcpStream>>> + Send>>;

impl tower_service::Service<Uri> for Road {
    type Response = TokioIo<TcpStream>;
    type Error = crate::Error;
    type Future = Going;

    fn poll_ready(&mut self, c: &mut Context<'_>) -> Poll<Result<()>> {
        self.tcp.poll_ready(c).map_err(Into::into)
    }
    fn call(&mut self, to: Uri) -> Going {
        let through = private(to.host().unwrap_or("")).zip(lock(&self.tunnel).clone());
        if let Some((ip, (port, secret))) = through {
            let to = std::net::SocketAddr::new(ip, to.port_u16().unwrap_or(443));
            return Box::pin(async move {
                let ask = through_tunnel(port, &secret, to);
                let s = tokio::time::timeout(Duration::from_secs(15), ask);
                Ok(TokioIo::new(s.await.map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??))
            });
        }
        let going = self.tcp.call(to);
        Box::pin(async move { Ok(going.await?) })
    }
}

async fn through_tunnel(port: u16, secret: &str, to: std::net::SocketAddr) -> io::Result<TcpStream> {
    let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
    s.set_nodelay(true)?;
    s.write_all(format!("{secret} {to}\n").as_bytes()).await?;
    let mut answer = Vec::new();
    // No more than the line, because the server's own words follow.
    while answer.len() < 1000 {
        match s.read_u8().await? {
            b'\n' => break,
            b => answer.push(b),
        }
    }
    if answer == b"ok" { Ok(s) } else { Err(io::Error::other(String::from_utf8_lossy(&answer).into_owned())) }
}

/// This computer's part of the private network.
pub struct Away {
    dir: PathBuf,
    helper: Mutex<Option<Helper>>,
    pub tunnel: Tunnel,
    /// It has just connected, so there may be a way to the server again.
    pub news: Arc<AtomicBool>,
}

impl Away {
    pub fn new(home: &Path) -> Away {
        Away {
            dir: home.join("away"),
            helper: Mutex::default(),
            tunnel: Arc::default(),
            news: Arc::default(),
        }
    }
    /// Whether this installation has what it takes.
    pub fn possible() -> bool {
        away::program().is_some()
    }

    /// Starts it if it does not run.
    pub fn start(&self) -> Result<()> {
        let mut h = lock(&self.helper);
        if h.is_some() {
            return Ok(());
        }
        let program = away::program().ok_or("This installation of Trove lacks the program trove-away")?;
        let secret = secret::new("");
        let start = Start {
            dir: self.dir.clone(),
            hostname: away::hostname(&system::computer_name()),
            control: away::control(),
            secret: secret.clone(),
            ..Start::default()
        };
        let (tunnel, news) = (self.tunnel.clone(), self.news.clone());
        *h = Some(Helper::start(&program, start, move |s| {
            let now = (s.on() && s.port > 0).then(|| (s.port, secret.clone()));
            let mut t = lock(&tunnel);
            if now.is_some() && *t != now {
                news.store(true, Ordering::Relaxed);
            }
            *t = now;
        })?);
        Ok(())
    }

    pub fn state(&self) -> Option<State> {
        lock(&self.helper).as_ref().map(Helper::state)
    }

    /// Finds out where to sign in, or that nobody has to. Takes some seconds.
    pub fn sign_in(&self) -> Result<Option<String>> {
        let mut asked = false;
        for _ in 0..200 {
            let Some(s) = self.state() else { return Ok(None) };
            if let Some(u) = s.sign_in() {
                return Ok(Some(u.into()));
            }
            if s.on() && !asked {
                asked = true;
                if s.expires == 0 {
                    return Ok(None);
                }
                if let Some(h) = &*lock(&self.helper) {
                    h.sign_in();
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Err("Tailscale does not answer. Check that this computer has a connection to the internet".into())
    }

    /// Ends it. It goes on later where it was.
    pub fn stop(&self) {
        lock(&self.helper).take();
        *lock(&self.tunnel) = None;
    }
    /// Leaves the private network and forgets it.
    pub fn log_out(&self) {
        let h = lock(&self.helper).take();
        *lock(&self.tunnel) = None;
        if let Some(h) = h {
            h.log_out();
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn addresses() {
        assert!(super::is_private("100.64.0.1:8443") && super::is_private("[fd7a:115c:a1e0::1]:8443"));
        assert!(!super::is_private("192.168.1.2:8443") && !super::is_private("nas.local:8443"));
    }
}
