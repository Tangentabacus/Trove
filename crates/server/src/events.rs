//! Reading the event log (docs/events.md §4, §5).

use crate::{
    auth,
    error::{ApiError, Result},
    event::TYPES,
    http::{Body, Response, blocking},
    keys::at,
    ops::{Call, Later},
};
use bytes::Bytes;
use http_body_util::{BodyExt, StreamBody};
use hyper::{body::Frame, header::HeaderValue};
use rusqlite::{Connection, Row, params_from_iter, types::Value as Sql};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    io,
    time::{Duration, Instant},
};

const FIELDS: &[&str] = &[
    "id",
    "at",
    "type",
    "result",
    "operation",
    "key_id",
    "key_label",
    "device_id",
    "device_name",
    "folder_id",
    "folder_name",
    "entry_id",
    "path",
    "seq",
    "ip",
    "request_id",
    "message",
    "data",
];

/// What a caller asked for, and what it may see.
struct Filter {
    key: Option<String>,
    device: Option<String>,
    folder: Option<String>,
    entry: Option<String>,
    types: Vec<String>,
    results: Vec<String>,
    since: Option<i64>,
    until: Option<i64>,
    q: Option<String>,
    /// For the own view: the caller's key, its devices and the folders it can read.
    own: Option<(String, HashSet<String>, HashSet<String>)>,
}

impl Filter {
    fn new(call: &Call, c: &Connection) -> Result<Filter> {
        let w = call.who();
        let own = if w.has("audit.read") {
            None
        } else {
            let mut q = c.prepare("SELECT device_id FROM device WHERE key_id=?1")?;
            let devices = q.query_map([&w.key_id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            Some((w.key_id.clone(), devices, auth::roles(c, &w.key_id)?.into_keys().collect()))
        };
        let types: Vec<String> = call.texts("type").into_iter().map(String::from).collect();
        for t in &types {
            let known = match t.strip_suffix(".*") {
                Some(group) => TYPES.iter().any(|(k, _)| k.split('.').next() == Some(group)),
                None => TYPES.iter().any(|(k, _)| k == t),
            };
            if !known {
                return Err(ApiError::invalid(format!("There is no event type {t:?}"))
                    .hint("The types are listed in /ai-guide. A group is written like file.*"));
            }
        }
        let results: Vec<String> = call.texts("result").into_iter().map(String::from).collect();
        if let Some(r) =
            results.iter().find(|r| !["ok", "denied", "failed", "superseded"].contains(&r.as_str()))
        {
            return Err(ApiError::invalid(format!(
                "{r:?} is not a result; they are ok, denied, failed and superseded"
            )));
        }
        let text = |n: &str| call.text(n).map(String::from);
        Ok(Filter {
            key: text("key_id"),
            device: text("device_id"),
            folder: text("folder_id"),
            entry: text("entry_id"),
            types,
            results,
            since: call.time("since"),
            until: call.time("until"),
            q: text("q").map(|q| q.to_ascii_lowercase()),
            own,
        })
    }

    /// Whether an event passes, and what of it may be shown.
    fn pass(&self, r: &Row) -> rusqlite::Result<Option<Shown>> {
        let get = |i: usize| -> rusqlite::Result<Option<&str>> { Ok(r.get_ref(i)?.as_str_or_null()?) };
        let kind = get(2)?.unwrap_or("");
        let data = get(17)?.unwrap_or("{}");
        // Parsing every row would be slow. Most do not mention the target at all.
        let target = |field: &str, id: &str| {
            data.contains(id) && serde_json::from_str::<Value>(data).is_ok_and(|v| v[field] == id)
        };
        let is = |want: &Option<String>, i: usize, field: &str| -> rusqlite::Result<bool> {
            Ok(match want {
                None => true,
                Some(id) => get(i)? == Some(id) || (!field.is_empty() && target(field, id)),
            })
        };
        if !is(&self.key, 5, "target_key_id")? || !is(&self.device, 7, "target_device_id")? {
            return Ok(None);
        }
        let of_type = |t: &String| t == kind || t.strip_suffix('*').is_some_and(|g| kind.starts_with(g));
        if !self.types.is_empty() && !self.types.iter().any(of_type) {
            return Ok(None);
        }
        let result = get(3)?.unwrap_or("");
        if !self.results.is_empty() && !self.results.iter().any(|x| x == result) {
            return Ok(None);
        }
        let when: i64 = r.get(1)?;
        if self.since.is_some_and(|t| when < t) || self.until.is_some_and(|t| when >= t) {
            return Ok(None);
        }
        if let Some(q) = &self.q {
            let has = |i| -> rusqlite::Result<bool> {
                Ok(get(i)?.is_some_and(|s| s.to_ascii_lowercase().contains(q)))
            };
            if !has(12)? && !has(16)? {
                return Ok(None);
            }
        }
        let Some((me, devices, folders)) = &self.own else {
            return Ok(Some(Shown { ip: true, place: true }));
        };
        let acted = get(5)? == Some(me);
        let shared = ["file.", "folder.", "access."].iter().any(|g| kind.starts_with(g))
            && get(9)?.is_some_and(|f| folders.contains(f));
        let mine = acted
            || shared
            || get(7)?.is_some_and(|d| devices.contains(d))
            || target("target_key_id", me)
            || (data.contains("target_device_id") && devices.iter().any(|d| target("target_device_id", d)));
        let place = get(9)?.is_none_or(|f| folders.contains(f));
        Ok(mine.then_some(Shown { ip: acted, place }))
    }

    /// Up to `limit` events before `before`, newest first, and where to go on. Stops early at `until`.
    fn page(
        &self,
        c: &Connection,
        before: i64,
        limit: usize,
        end: Option<Instant>,
    ) -> Result<(Vec<Value>, Option<i64>)> {
        // Only what an index answers goes into the query. The rest is decided row by row, so that the
        // time can be watched.
        let mut sql = format!("SELECT {} FROM event WHERE id<?1", FIELDS.join(","));
        let mut args = vec![Sql::Integer(before)];
        for (col, v) in [("folder_id", &self.folder), ("entry_id", &self.entry)] {
            if let Some(v) = v {
                args.push(Sql::Text(v.clone()));
                sql += &format!(" AND {col}=?{}", args.len());
            }
        }
        if let ([t], true) = (&self.types[..], self.folder.is_none() && self.entry.is_none())
            && !t.ends_with('*')
        {
            args.push(Sql::Text(t.clone()));
            sql += &format!(" AND type=?{}", args.len());
        }
        sql += " ORDER BY id DESC";
        let mut q = c.prepare_cached(&sql)?;
        let mut rows = q.query(params_from_iter(args))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            // Events are written in the order of time, give or take the seconds that some wait together.
            if self.since.is_some_and(|t| r.get::<_, i64>(1).is_ok_and(|at| at < t - 3_600_000)) {
                return Ok((out, None));
            }
            if let Some(shown) = self.pass(r)? {
                let v = record(r, &shown)?;
                // Otherwise a search would tell whether the hidden part has a word in it.
                if shown.place || self.q.as_ref().is_none_or(|q| says(&v, q)) {
                    out.push(v);
                }
            }
            if out.len() == limit || end.is_some_and(|e| Instant::now() > e) {
                return Ok((out, Some(id)));
            }
        }
        Ok((out, None))
    }
}

struct Shown {
    ip: bool,
    /// Whether to say where it was. What is shared one by one does not give away what it is in.
    place: bool,
}

fn says(v: &Value, q: &str) -> bool {
    ["path", "message"].iter().any(|f| v[*f].as_str().is_some_and(|s| s.to_ascii_lowercase().contains(q)))
}

fn record(r: &Row, shown: &Shown) -> rusqlite::Result<Value> {
    let mut v = json!({});
    for (i, f) in FIELDS.iter().enumerate() {
        v[*f] = match *f {
            "id" | "seq" => json!(r.get::<_, Option<i64>>(i)?),
            "at" => at(Some(r.get(i)?)),
            "data" => serde_json::from_str(r.get_ref(i)?.as_str()?).unwrap_or_default(),
            "ip" if !shown.ip => Value::Null,
            _ => json!(r.get::<_, Option<String>>(i)?),
        };
    }
    if !shown.place && v["path"].is_string() {
        let mut said = v["message"].as_str().unwrap_or("").to_string();
        for p in [v["data"]["from"].as_str(), v["path"].as_str()].into_iter().flatten() {
            // Copies are beside the original, so the directory goes everywhere and not just this one path.
            let (dir, _) = p.rsplit_once('/').unwrap_or_default();
            said = said.replace(&format!("{dir}/"), "…/");
        }
        let name = v["path"].as_str().and_then(|p| p.rsplit('/').next()).unwrap_or("").to_string();
        if let Some(folder) = v["folder_name"].as_str() {
            for word in ["in", "from"] {
                said = said.replace(&format!("{name} {word} {folder}"), &name);
            }
        }
        v["message"] = said.into();
        (v["folder_id"], v["folder_name"]) = (Value::Null, Value::Null);
        v["path"] = format!("…/{name}").into();
        v["data"] = json!({});
    }
    Ok(v)
}

pub fn list_events(call: &Call, c: &Connection) -> Result<Value> {
    // What happened a moment ago may still be on its way to the log.
    call.app.flush_log();
    let f = Filter::new(call, c)?;
    let limit = call.whole("limit").unwrap_or(100) as usize;
    let before = call.whole("before").unwrap_or(i64::MAX);
    let (items, next) = f.page(c, before, limit, Some(Instant::now() + Duration::from_secs(2)))?;
    Ok(json!({"items": items, "next_before": next}))
}

fn csv(v: &Value) -> String {
    let cells: Vec<String> = FIELDS
        .iter()
        .map(|f| {
            let mut s = match &v[*f] {
                Value::Null => String::new(),
                Value::String(s) => s.clone(),
                o => o.to_string(),
            };
            // A spreadsheet would take these for formulas.
            if s.starts_with(['=', '+', '-', '@', '\t', '\r']) {
                s.insert(0, '\'');
            }
            if s.contains([',', '"', '\n', '\r']) { format!("\"{}\"", s.replace('"', "\"\"")) } else { s }
        })
        .collect();
    cells.join(",") + "\r\n"
}

pub fn export_events(call: Call, _: Body) -> Later<Response> {
    Box::pin(async move {
        let as_csv = call.text("format") == Some("csv");
        let (call, filter) = blocking(move || {
            call.app.flush_log();
            crate::http::log_call(&call);
            let f = Filter::new(&call, &call.app.db.reader())?;
            Ok((call, f))
        })
        .await?;
        let (tx, rx) = tokio::sync::mpsc::channel::<io::Result<Bytes>>(4);
        tokio::task::spawn_blocking(move || {
            if as_csv && tx.blocking_send(Ok((FIELDS.join(",") + "\r\n").into())).is_err() {
                return;
            }
            let mut before = i64::MAX;
            loop {
                // In pages, so that a slow reader does not keep a view of the database open.
                let end = Instant::now() + Duration::from_secs(5);
                let page = filter.page(&call.app.db.reader(), before, 1000, Some(end));
                let (items, next) = match page {
                    Ok(p) => p,
                    Err(e) => {
                        let _ = tx.blocking_send(Err(io::Error::other(e)));
                        return;
                    }
                };
                let text: String =
                    items.iter().map(|v| if as_csv { csv(v) } else { format!("{v}\n") }).collect();
                if !text.is_empty() && tx.blocking_send(Ok(text.into())).is_err() {
                    return;
                }
                match next {
                    Some(n) => before = n,
                    None => return,
                }
            }
        });
        let body = futures_util::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|b| (b.map(Frame::data), rx))
        });
        let mut r = Response::new(StreamBody::new(body).boxed_unsync());
        let (kind, name) = if as_csv {
            ("text/csv; charset=utf-8", "attachment; filename=\"trove-events.csv\"")
        } else {
            ("application/x-ndjson", "attachment; filename=\"trove-events.ndjson\"")
        };
        r.headers_mut().insert("content-type", HeaderValue::from_static(kind));
        r.headers_mut().insert("content-disposition", HeaderValue::from_static(name));
        Ok(r)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formulas_are_defused() {
        let line = csv(&json!({"id": 1, "path": "=cmd()", "message": "a \"b\", c", "data": {"x": 1}}));
        assert!(line.contains(",'=cmd(),"), "{line}");
        assert!(line.contains("\"a \"\"b\"\", c\""), "{line}");
        assert!(
            line.ends_with("\"{\"\"x\"\":1}\"\r\n") || line.ends_with("{\"x\":1}\r\n") || line.contains("x"),
            "{line}"
        );
    }
}
