//! The browser app: a few files inside the program (docs/platforms.md §3).

use crate::http::{Response, full, reply};
use hyper::{HeaderMap, StatusCode, header::HeaderValue};

struct File {
    path: &'static str,
    kind: &'static str,
    data: &'static [u8],
}

const FILES: &[File] = &[
    File { path: "/", kind: "text/html; charset=utf-8", data: include_bytes!("../web/index.html") },
    File { path: "/app.js", kind: "text/javascript; charset=utf-8", data: include_bytes!("../web/app.js") },
    File { path: "/lib.js", kind: "text/javascript; charset=utf-8", data: include_bytes!("../web/lib.js") },
    File {
        path: "/files.js",
        kind: "text/javascript; charset=utf-8",
        data: include_bytes!("../web/files.js"),
    },
    File {
        path: "/share.js",
        kind: "text/javascript; charset=utf-8",
        data: include_bytes!("../web/share.js"),
    },
    File {
        path: "/explore.js",
        kind: "text/javascript; charset=utf-8",
        data: include_bytes!("../web/explore.js"),
    },
    File {
        path: "/preview.js",
        kind: "text/javascript; charset=utf-8",
        data: include_bytes!("../web/preview.js"),
    },
    File {
        path: "/upload.js",
        kind: "text/javascript; charset=utf-8",
        data: include_bytes!("../web/upload.js"),
    },
    File {
        path: "/rewind.js",
        kind: "text/javascript; charset=utf-8",
        data: include_bytes!("../web/rewind.js"),
    },
    File {
        path: "/hasher.js",
        kind: "text/javascript; charset=utf-8",
        data: include_bytes!("../web/hasher.js"),
    },
    File {
        path: "/admin.js",
        kind: "text/javascript; charset=utf-8",
        data: include_bytes!("../web/admin.js"),
    },
    File { path: "/live.js", kind: "text/javascript; charset=utf-8", data: include_bytes!("../web/live.js") },
    File {
        path: "/backup.js",
        kind: "text/javascript; charset=utf-8",
        data: include_bytes!("../web/backup.js"),
    },
    File {
        path: "/setup.js",
        kind: "text/javascript; charset=utf-8",
        data: include_bytes!("../web/setup.js"),
    },
    File {
        path: "/users.js",
        kind: "text/javascript; charset=utf-8",
        data: include_bytes!("../web/users.js"),
    },
    File { path: "/code.js", kind: "text/javascript; charset=utf-8", data: include_bytes!("../web/code.js") },
    File { path: "/style.css", kind: "text/css; charset=utf-8", data: include_bytes!("../web/style.css") },
    File { path: "/icon.svg", kind: "image/svg+xml", data: include_bytes!("../web/icon.svg") },
    File {
        path: "/trove.wasm",
        kind: "application/wasm",
        data: include_bytes!(concat!(env!("OUT_DIR"), "/trove.wasm")),
    },
];

const POLICY: &str = "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; worker-src 'self'; style-src 'self'; \
    img-src 'self' blob: data:; connect-src 'self'; media-src 'self'; frame-src 'self'; form-action 'none'; base-uri 'none'; \
    frame-ancestors 'none'";

pub fn file(path: &str, headers: &HeaderMap) -> Option<Response> {
    let path = if path == "/index.html" { "/" } else { path };
    let f = FILES.iter().find(|f| f.path == path)?;
    let tag = format!("\"{}\"", &blake3::hash(f.data).to_hex()[..16]);
    let fresh = headers.get("if-none-match").and_then(|v| v.to_str().ok()) == Some(&tag);
    let mut r = if fresh {
        let mut r = Response::new(full(""));
        *r.status_mut() = StatusCode::NOT_MODIFIED;
        r
    } else {
        reply(200, f.kind, f.data)
    };
    let h = r.headers_mut();
    h.insert("content-security-policy", HeaderValue::from_static(POLICY));
    // Always asked for again, so that an updated server never meets an old page.
    h.insert("cache-control", HeaderValue::from_static("no-cache"));
    h.insert("cross-origin-opener-policy", HeaderValue::from_static("same-origin"));
    if let Ok(v) = HeaderValue::from_str(&tag) {
        h.insert("etag", v);
    }
    Some(r)
}
