//! Hints to devices and open pages, as server-sent events (docs/protocol.md §2).

use crate::{
    app::Hint,
    auth,
    http::{Body, Response, blocking},
    ops::{Call, Later},
};
use bytes::Bytes;
use http_body_util::{BodyExt, StreamBody};
use hyper::{body::Frame, header::HeaderValue};
use serde_json::{Value, json};
use std::{collections::BTreeMap, io, time::Duration};
use tokio::sync::{broadcast::error::RecvError, mpsc};
use trove_core::time::now_ms;

type Roles = BTreeMap<String, String>;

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
        let look = move || {
            let (app, who) = (app.clone(), who.clone());
            blocking(move || {
                app.db.read(|c| {
                    let alive = auth::alive(c, &who.device_id, now_ms())?;
                    Ok(if alive { Some(auth::readable(c, &who.device_id)?) } else { None })
                })
            })
        };
        let mut roles: Roles = look().await?.unwrap_or_default();
        let (tx, rx) = mpsc::channel::<Bytes>(64);
        tokio::spawn(async move {
            for f in roles.keys() {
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
                        Ok(Hint::Head(f)) if roles.contains_key(&f) => vec![event("head", &json!({"folder_id": f}))],
                        Ok(Hint::Wanted(f)) if roles.contains_key(&f) => vec![event("wanted", &json!({"folder_id": f}))],
                        Ok(Hint::Head(_) | Hint::Wanted(_)) => vec![],
                        // Too many at once. Hints are all alike, so one for each folder makes up for it.
                        Err(RecvError::Lagged(_)) => {
                            roles.keys().map(|f| event("head", &json!({"folder_id": f}))).collect()
                        }
                        Ok(Hint::Access) => match look().await {
                            Ok(Some(new)) if new != roles => {
                                roles = new;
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
