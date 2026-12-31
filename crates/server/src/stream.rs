//! Hints to devices and open pages, as server-sent events (docs/protocol.md §2).

use crate::{
    app::Hint,
    auth,
    http::{Body, Response, blocking},
    ops::{Call, Later},
    shares,
};
use bytes::Bytes;
use http_body_util::{BodyExt, StreamBody};
use hyper::{body::Frame, header::HeaderValue};
use serde_json::{Value, json};
use std::{collections::BTreeMap, io, time::Duration};
use tokio::sync::{broadcast::error::RecvError, mpsc};
use trove_core::time::now_ms;

/// The folders that a device reads, and for pages what is shared one by one. Apps know nothing of shares.
type View = (BTreeMap<String, String>, shares::Held);

/// What a change in a folder is called for this view.
fn heads(v: &View, folder: &str) -> Vec<Bytes> {
    let shared = v.1.iter().filter(|(_, s)| s.0 == folder).map(|(id, _)| id.as_str());
    let own = v.0.contains_key(folder).then_some(folder);
    own.into_iter().chain(shared).map(|f| event("head", &json!({"folder_id": f}))).collect()
}

fn event(name: &str, data: &Value) -> Bytes {
    format!("event: {name}\ndata: {data}\n\n").into()
}

pub fn stream_heads(call: Call, _: Body) -> Later<Response> {
    Box::pin(async move {
        // Listening starts before the folders are read, so that nothing falls between.
        let mut hints = call.app.hints.subscribe();
        let who = call.who().clone();
        let app = call.app.clone();
        // `None` once the device may not connect any more.
        let mine = (who.kind == "sync").then(|| who.key_id.clone());
        let look = move || {
            let (app, who) = (app.clone(), who.clone());
            blocking(move || {
                app.db.read(|c| {
                    let alive = auth::alive(c, &who.device_id, now_ms())?;
                    if !alive {
                        return Ok(None);
                    }
                    let shared = if who.kind == "browser" {
                        shares::held(c, &who.key_id)?
                    } else {
                        Default::default()
                    };
                    Ok(Some((auth::readable(c, &who.device_id)?, shared)))
                })
            })
        };
        let mut view: View = look().await?.unwrap_or_default();
        let (tx, rx) = mpsc::channel::<Bytes>(64);
        tokio::spawn(async move {
            for f in view.0.keys() {
                if tx.send(event("head", &json!({"folder_id": f}))).await.is_err() {
                    return;
                }
            }
            let mut beat = tokio::time::interval(Duration::from_secs(25));
            loop {
                let out: Vec<Bytes> = tokio::select! {
                    _ = beat.tick() => vec![Bytes::from_static(b": here\n\n")],
                    () = tx.closed() => return,
                    h = hints.recv() => match h {
                        Ok(Hint::Head(f)) => heads(&view, &f),
                        Ok(Hint::Wanted(f)) if view.0.contains_key(&f) => vec![event("wanted", &json!({"folder_id": f}))],
                        Ok(Hint::Wanted(_)) => vec![],
                        // Too many at once. Hints are all alike, so one for each folder makes up for it.
                        Err(RecvError::Lagged(_)) => {
                            view.0.keys().chain(view.1.keys()).map(|f| event("head", &json!({"folder_id": f}))).collect()
                        }
                        Ok(Hint::Settings(k)) if mine.as_ref() == Some(&k) => vec![event("access", &json!({}))],
                        Ok(Hint::Settings(_)) => vec![],
                        Ok(Hint::Away) => vec![event("access", &json!({}))],
                        Ok(Hint::Access) => match look().await {
                            Ok(Some(new)) if new != view => {
                                view = new;
                                vec![event("access", &json!({}))]
                            }
                            Ok(Some(_)) => vec![],
                            Ok(None) => {
                                let _ = tx.send(event("bye", &json!({"reason": "revoked"}))).await;
                                return;
                            }
                            Err(_) => return,
                        },
                        Ok(Hint::Shutdown) | Err(RecvError::Closed) => {
                            let _ = tx.send(event("bye", &json!({"reason": "shutdown"}))).await;
                            return;
                        }
                    },
                };
                for b in out {
                    // A device that does not read is not worth waiting for. It connects again and catches up.
                    match tokio::time::timeout(Duration::from_secs(60), tx.send(b)).await {
                        Ok(Ok(())) => {}
                        _ => return,
                    }
                }
            }
        });
        let body = futures_util::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|b| (Ok::<_, io::Error>(Frame::data(b)), rx))
        });
        let mut r = Response::new(StreamBody::new(body).boxed_unsync());
        r.headers_mut().insert("content-type", HeaderValue::from_static("text/event-stream"));
        r.headers_mut().insert("cache-control", HeaderValue::from_static("no-store"));
        // Some proxies hold back what they pass on.
        r.headers_mut().insert("x-accel-buffering", HeaderValue::from_static("no"));
        Ok(r)
    })
}
