//! Announces the server on the local network, so that clients can find it by themselves.

use crate::app::App;
use mdns_sd::{ServiceDaemon, ServiceInfo};
use std::sync::{Arc, atomic::Ordering};

pub const SERVICE: &str = "_trove._tcp.local.";

/// Announces now and after every change of the settings.
pub async fn run(app: Arc<App>) {
    let mut last = None;
    while !app.stopping.load(Ordering::Relaxed) {
        let config = app.config();
        // A server that only speaks to a proxy is not found by its own address.
        let want = (config.mdns && app.tls.is_some()).then(|| config.server_name.clone());
        if last.as_ref().is_none_or(|(w, _): &(Option<String>, Option<ServiceDaemon>)| *w != want) {
            if let Some((_, Some(d))) = last.take() {
                let _ = d.shutdown();
            }
            // Not being able to announce is no reason to fail.
            let daemon = want.as_deref().and_then(|name| announce(&app, name).ok());
            last = Some((want, daemon));
        }
        app.reconfigured.notified().await;
        if let Some(tls) = &app.tls {
            let (a, names) = (app.clone(), app.cert_names());
            let _ = tls;
            let renewed =
                crate::http::blocking(move || a.tls.as_ref().map_or(Ok(false), |t| t.renew(&a.db, &names)))
                    .await;
            if let Err(e) = renewed {
                app.internal(&crate::event::Actor::none(), &e);
            }
        }
    }
}

fn announce(app: &App, name: &str) -> Result<ServiceDaemon, mdns_sd::Error> {
    let d = ServiceDaemon::new()?;
    let host = crate::machine::hostname();
    let host = format!("{}.local.", host.trim_end_matches(".local"));
    let pin = app.tls.as_ref().map(crate::tls::Tls::pin).unwrap_or_default();
    let props = [("v", "1"), ("pin", pin.as_str())];
    let info = ServiceInfo::new(SERVICE, name, &host, "", app.port, &props[..])?.enable_addr_auto();
    d.register(info)?;
    Ok(d)
}
