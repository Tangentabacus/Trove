//! Cloud storage that speaks the S3 protocol: Amazon, Backblaze, Cloudflare, Wasabi, MinIO and others.

use super::place::failed;
use ring::{digest, hmac};
use std::{
    io::{self, Read},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use trove_core::time::{format, now_ms};
use ureq::{
    Agent, Body,
    http::{Request, Response, Uri},
};

pub struct S3 {
    agent: Agent,
    /// `https://host:port`
    origin: String,
    host: String,
    region: String,
    /// `/bucket`
    bucket: String,
    /// Before every name, with a `/` at its end.
    prefix: String,
    access_key: String,
    secret: String,
}

/// What is sent or asked for at a time.
const PART: u64 = 8 << 20;
/// The most that can be copied within the storage in one request, with some room.
const COPY: u64 = 4 << 30;
const TRIES: u32 = 5;

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

fn encode(s: &str, slash: bool) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(b as char),
            b'/' if slash => out.push('/'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The text of the first element of that name.
fn element<'x>(xml: &'x str, name: &str) -> Option<&'x str> {
    let (_, rest) = xml.split_once(&format!("<{name}>"))?;
    Some(rest.split_once(&format!("</{name}>"))?.0)
}
fn elements<'x>(xml: &'x str, name: &str) -> impl Iterator<Item = &'x str> {
    let (open, close) = (format!("<{name}>"), format!("</{name}>"));
    let mut rest = xml;
    std::iter::from_fn(move || {
        let (_, r) = rest.split_once(&open)?;
        let (v, r) = r.split_once(&close)?;
        rest = r;
        Some(v)
    })
}
fn unescape(s: &str) -> String {
    s.replace("&quot;", "\"")
        .replace("&#34;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

struct Signer<'a> {
    region: &'a str,
    access_key: &'a str,
    secret: &'a str,
    /// `20261230T031903Z`
    time: &'a str,
}

impl Signer<'_> {
    /// The `Authorization` header. `headers` have lower-case names and are sorted.
    fn sign(
        &self,
        method: &str,
        path: &str,
        query: &str,
        headers: &[(String, String)],
        hash: &str,
    ) -> String {
        let names = headers.iter().map(|h| h.0.as_str()).collect::<Vec<_>>().join(";");
        let lines: String = headers.iter().map(|(k, v)| format!("{k}:{}\n", v.trim())).collect();
        let request = format!("{method}\n{path}\n{query}\n{lines}\n{names}\n{hash}");
        let day = &self.time[..8];
        let scope = format!("{day}/{}/s3/aws4_request", self.region);
        let digest = hex(digest::digest(&digest::SHA256, request.as_bytes()).as_ref());
        let text = format!("AWS4-HMAC-SHA256\n{}\n{scope}\n{digest}", self.time);
        let mut key = format!("AWS4{}", self.secret).into_bytes();
        for part in [day, self.region, "s3", "aws4_request", &text] {
            key = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, &key), part.as_bytes()).as_ref().to_vec();
        }
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={names}, Signature={}",
            self.access_key,
            hex(&key)
        )
    }
}

/// The region that signatures name. Most providers have it in the address, such as s3.eu-central-1.wasabisys.com.
/// The others take the usual one.
fn region_of(host: &str) -> String {
    let mut parts = host.split('.');
    let named = parts.next() == Some("s3") && host.split('.').count() > 3;
    parts.next().filter(|r| named && r.contains('-')).unwrap_or("us-east-1").into()
}

/// Whether a host is on this machine or in its own network, as far as its name tells.
fn nearby(host: &str) -> bool {
    use std::net::IpAddr;
    match host.trim_matches(['[', ']']).parse() {
        Ok(IpAddr::V4(i)) => {
            // The last one is what private networks such as Tailscale use.
            let o = i.octets();
            i.is_private() || i.is_loopback() || i.is_link_local() || (o[0] == 100 && o[1] & 0xc0 == 64)
        }
        Ok(IpAddr::V6(i)) => i.is_loopback() || i.is_unique_local() || i.is_unicast_link_local(),
        Err(_) => {
            let h = host.to_ascii_lowercase();
            !h.contains('.')
                || [".local", ".lan", ".internal", ".home.arpa", ".home", ".ts.net"]
                    .iter()
                    .any(|e| h.ends_with(e))
        }
    }
}

impl S3 {
    pub fn new(
        endpoint: &str,
        region: &str,
        bucket: &str,
        prefix: &str,
        access_key: &str,
        secret: &str,
    ) -> io::Result<S3> {
        let bad = || failed("The address of the storage must look like https://s3.example.com");
        let endpoint = endpoint.trim().trim_end_matches('/');
        let full = if endpoint.contains("://") { endpoint.into() } else { format!("https://{endpoint}") };
        let uri: Uri = full.parse().map_err(|_| bad())?;
        let (Some(scheme), Some(host)) = (uri.scheme_str(), uri.authority()) else { return Err(bad()) };
        if !matches!(scheme, "https" | "http") || uri.path().len() > 1 || host.as_str().contains('@') {
            return Err(bad());
        }
        if scheme == "http" && !nearby(host.host()) {
            return Err(failed(
                "Without encryption, everybody on the way could read your files. Use an address that starts with https://",
            ));
        }
        if bucket.is_empty() || bucket.contains('/') {
            return Err(failed("The name of the bucket is missing, or is not only a name"));
        }
        let tls = ureq::tls::TlsConfig::builder()
            .unversioned_rustls_crypto_provider(Arc::new(crate::tls::algorithms()))
            .build();
        let agent = Agent::config_builder()
            .tls_config(tls)
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(20)))
            // For one piece, on a slow line. A connection that died must not hold things up for ever.
            .timeout_global(Some(Duration::from_secs(1200)))
            .max_redirects(0)
            .max_idle_connections_per_host(16)
            .build();
        let prefix = prefix.trim_matches('/');
        let top = super::place::TOP;
        Ok(S3 {
            agent: agent.into(),
            origin: format!("{scheme}://{host}"),
            host: host.to_string(),
            region: if region.trim().is_empty() { region_of(host.host()) } else { region.trim().into() },
            bucket: format!("/{}", encode(bucket.trim(), false)),
            prefix: if prefix.is_empty() { format!("{top}/") } else { format!("{prefix}/{top}/") },
            access_key: access_key.trim().into(),
            secret: secret.trim().into(),
        })
    }

    fn once(
        &self,
        method: &str,
        path: &str,
        query: &str,
        extra: &[(&str, String)],
        body: &[u8],
        hash: &str,
    ) -> Result<Response<Body>, ureq::Error> {
        let time: String =
            format(now_ms()).split('.').next().unwrap_or_default().replace(['-', ':'], "") + "Z";
        let mut headers: Vec<(String, String)> =
            extra.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
        headers.push(("host".into(), self.host.clone()));
        headers.push(("x-amz-content-sha256".into(), hash.into()));
        headers.push(("x-amz-date".into(), time.clone()));
        headers.sort();
        let signer =
            Signer { region: &self.region, access_key: &self.access_key, secret: &self.secret, time: &time };
        let auth = signer.sign(method, path, query, &headers, hash);
        let mark = if query.is_empty() { "" } else { "?" };
        let mut r = Request::builder()
            .method(method)
            .uri(format!("{}{path}{mark}{query}", self.origin))
            .header("authorization", auth);
        for (k, v) in headers.iter().filter(|h| h.0 != "host") {
            r = r.header(k, v);
        }
        if matches!(method, "PUT" | "POST") {
            self.agent.run(r.body(body)?)
        } else {
            self.agent.run(r.body(())?)
        }
    }

    /// One request, sent again when the storage is busy or the line breaks. `None` means not found.
    fn call(
        &self,
        method: &str,
        key: Option<&str>,
        query: &[(&str, &str)],
        extra: &[(&str, String)],
        body: &[u8],
    ) -> io::Result<Option<Response<Body>>> {
        let path = match key {
            Some(k) => format!("{}/{}", self.bucket, encode(&format!("{}{k}", self.prefix), true)),
            None => self.bucket.clone(),
        };
        let mut query: Vec<String> =
            query.iter().map(|(k, v)| format!("{}={}", encode(k, false), encode(v, false))).collect();
        query.sort();
        let query = query.join("&");
        let hash = hex(digest::digest(&digest::SHA256, body).as_ref());
        let mut n = 0;
        loop {
            n += 1;
            let why = match self.once(method, &path, &query, extra, body, &hash) {
                Ok(r) if r.status().is_success() => return Ok(Some(r)),
                Ok(mut r) => {
                    let text = r.body_mut().read_to_string().unwrap_or_default();
                    let code = element(&text, "Code").unwrap_or_default().to_string();
                    let status = r.status().as_u16();
                    if status == 404 && key.is_some() && matches!(code.as_str(), "NoSuchKey" | "") {
                        return Ok(None);
                    }
                    let e = refusal(status, &code, element(&text, "Message").unwrap_or_default());
                    if !matches!(status, 408 | 429 | 500..) || n == TRIES {
                        return Err(e);
                    }
                    e
                }
                Err(e) => failed(format!("The storage cannot be reached: {e}")),
            };
            if n >= TRIES {
                return Err(why);
            }
            std::thread::sleep(Duration::from_millis(400 << n));
        }
    }

    fn text(
        &self,
        method: &str,
        key: Option<&str>,
        query: &[(&str, &str)],
        extra: &[(&str, String)],
        body: &[u8],
    ) -> io::Result<Option<String>> {
        let Some(mut r) = self.call(method, key, query, extra, body)? else { return Ok(None) };
        let text = r.body_mut().read_to_string().map_err(io::Error::other)?;
        // Long work is answered with success before it is done, so the failure is in the text.
        match element(&text, "Error") {
            Some(e) => Err(refusal(
                200,
                element(e, "Code").unwrap_or_default(),
                element(e, "Message").unwrap_or_default(),
            )),
            None => Ok(Some(text)),
        }
    }

    pub fn put(&self, at: &str, size: u64, from: &mut dyn Read) -> io::Result<()> {
        // At most 10,000 parts are allowed.
        let part = PART.max(size.div_ceil(9000));
        let mut buf = Vec::with_capacity(size.min(part) as usize);
        (&mut *from).take(part).read_to_end(&mut buf)?;
        if (buf.len() as u64) < part {
            // A source that checks itself does so on its last read.
            from.read_to_end(&mut buf)?;
            self.call("PUT", Some(at), &[], &[], &buf)?;
            return Ok(());
        }
        self.parts(at, |id| {
            let mut tags = Vec::new();
            while !buf.is_empty() {
                let n = (tags.len() + 1).to_string();
                let r = self
                    .call("PUT", Some(at), &[("partNumber", &n), ("uploadId", id)], &[], &buf)?
                    .ok_or_else(|| failed("The storage forgot an upload"))?;
                let tag = r.headers().get("etag").and_then(|v| v.to_str().ok());
                tags.push(tag.ok_or_else(|| failed("The storage did not confirm a part"))?.to_string());
                buf.clear();
                (&mut *from).take(part).read_to_end(&mut buf)?;
            }
            Ok(tags)
        })
    }

    fn parts(&self, at: &str, send: impl FnOnce(&str) -> io::Result<Vec<String>>) -> io::Result<()> {
        let gone = || failed("The storage forgot an upload");
        let v = self.text("POST", Some(at), &[("uploads", "")], &[], &[])?.ok_or_else(gone)?;
        let id =
            unescape(element(&v, "UploadId").ok_or_else(|| failed("The storage did not start an upload"))?);
        let done = send(&id).and_then(|tags| {
            let list: String = tags
                .iter()
                .enumerate()
                .map(|(i, t)| format!("<Part><PartNumber>{}</PartNumber><ETag>{t}</ETag></Part>", i + 1))
                .collect();
            let body = format!("<CompleteMultipartUpload>{list}</CompleteMultipartUpload>");
            self.text("POST", Some(at), &[("uploadId", &id)], &[], body.as_bytes())?.ok_or_else(gone)
        });
        if done.is_err() {
            // Parts that are left behind would cost money.
            let _ = self.call("DELETE", Some(at), &[("uploadId", &id)], &[], &[]);
        }
        done.map(drop)
    }

    pub fn get(&self, at: &str) -> io::Result<Option<Box<dyn Read + Send + '_>>> {
        let mut r = Pieces { s3: self, at: at.into(), next: 0, size: u64::MAX, buf: vec![], pos: 0 };
        Ok(if r.more()? { Some(Box::new(r)) } else { None })
    }

    /// There is no renaming, so it is copied inside the storage and then removed.
    pub fn rename(&self, from: &str, to: &str, size: u64) -> io::Result<bool> {
        let source = format!("{}/{}", self.bucket, encode(&format!("{}{from}", self.prefix), true));
        if size <= COPY {
            if self.text("PUT", Some(to), &[], &[("x-amz-copy-source", source)], &[])?.is_none() {
                return Ok(false);
            }
        } else {
            self.parts(to, |id| {
                let mut tags = Vec::new();
                for start in (0..size).step_by(COPY as usize) {
                    let n = (tags.len() + 1).to_string();
                    let range = format!("bytes={start}-{}", (start + COPY).min(size) - 1);
                    let extra = [("x-amz-copy-source", source.clone()), ("x-amz-copy-source-range", range)];
                    let v = self
                        .text("PUT", Some(to), &[("partNumber", &n), ("uploadId", id)], &extra, &[])?
                        .ok_or_else(|| failed("A large file to be moved is gone"))?;
                    let tag =
                        element(&v, "ETag").ok_or_else(|| failed("The storage did not confirm a part"))?;
                    tags.push(unescape(tag));
                }
                Ok(tags)
            })?;
        }
        self.remove(from)?;
        Ok(true)
    }

    pub fn remove(&self, at: &str) -> io::Result<()> {
        self.call("DELETE", Some(at), &[], &[], &[]).map(drop)
    }

    fn pages(
        &self,
        under: &str,
        delimiter: &str,
        f: &mut dyn FnMut(&str) -> io::Result<()>,
    ) -> io::Result<()> {
        let prefix = format!("{}{under}", self.prefix);
        let mut token = String::new();
        loop {
            let mut q = vec![("list-type", "2"), ("prefix", prefix.as_str()), ("encoding-type", "url")];
            if !delimiter.is_empty() {
                q.push(("delimiter", delimiter));
            }
            if !token.is_empty() {
                q.push(("continuation-token", token.as_str()));
            }
            let v = self.text("GET", None, &q, &[], &[])?.unwrap_or_default();
            f(&v)?;
            if element(&v, "IsTruncated") != Some("true") {
                return Ok(());
            }
            token = unescape(element(&v, "NextContinuationToken").ok_or_else(|| failed("A list broke off"))?);
        }
    }

    fn name(&self, key: &str) -> Option<String> {
        let key = crate::http::percent_decode(&key.replace('+', "%20"))?;
        Some(key.strip_prefix(&self.prefix)?.to_string())
    }

    pub fn list(
        &self,
        under: &str,
        f: &mut dyn FnMut(Vec<(String, u64)>) -> io::Result<()>,
    ) -> io::Result<()> {
        self.pages(under, "", &mut |v| {
            f(elements(v, "Contents")
                .filter_map(|c| Some((self.name(element(c, "Key")?)?, element(c, "Size")?.parse().ok()?)))
                .collect())
        })
    }

    pub fn names(&self, dir: &str) -> io::Result<Vec<String>> {
        let mut out = Vec::new();
        let under = format!("{dir}/");
        self.pages(&under, "/", &mut |v| {
            out.extend(elements(v, "CommonPrefixes").filter_map(|c| {
                Some(
                    self.name(element(c, "Prefix")?)?.strip_prefix(&under)?.trim_end_matches('/').to_string(),
                )
            }));
            Ok(())
        })?;
        Ok(out)
    }

    pub fn remove_all(&self, dir: &str) -> io::Result<()> {
        self.list(&format!("{dir}/"), &mut |some| {
            let next = AtomicUsize::new(0);
            std::thread::scope(|s| {
                let work = || {
                    while let Some((at, _)) = some.get(next.fetch_add(1, Ordering::Relaxed)) {
                        self.remove(at)?;
                    }
                    Ok(())
                };
                let all: Vec<_> = (0..8).map(|_| s.spawn(work)).collect();
                all.into_iter().try_for_each(|t| t.join().unwrap_or_else(|_| Err(failed("A task failed"))))
            })
        })
    }
}

fn refusal(status: u16, code: &str, message: &str) -> io::Error {
    failed(match code {
        "InvalidAccessKeyId" | "SignatureDoesNotMatch" | "InvalidSecurity" => {
            "The storage does not accept the key. Check the key ID and the secret key.".into()
        }
        "NoSuchBucket" => "There is no bucket of that name at this address.".into(),
        "RequestTimeTooSkewed" => "The clock of this server is wrong, so the storage refuses it.".into(),
        "AuthorizationHeaderMalformed" | "PermanentRedirect" | "AuthorizationQueryParametersError" => {
            format!("The region is probably not the one of the bucket. The storage says: {message}")
        }
        "AccessDenied" => {
            "The key may not do this. It has to be allowed to list, read, write and delete in this bucket."
                .into()
        }
        "" => format!("The storage answered with error {status}."),
        _ => format!("The storage refused: {} ({code})", message.trim_end_matches('.')),
    })
}

/// Asks for a file in pieces, so that a broken line costs only one of them.
struct Pieces<'a> {
    s3: &'a S3,
    at: String,
    next: u64,
    size: u64,
    buf: Vec<u8>,
    pos: usize,
}

impl Pieces<'_> {
    fn more(&mut self) -> io::Result<bool> {
        let mut tries = 0;
        loop {
            tries += 1;
            let range = format!("bytes={}-{}", self.next, self.next + PART - 1);
            let r = match self.s3.call("GET", Some(&self.at), &[], &[("range", range)], &[]) {
                // Nothing of an empty file can be asked for.
                Err(e)
                    if self.next == 0
                        && ["InvalidRange", "error 416"].iter().any(|t| e.to_string().contains(t)) =>
                {
                    self.size = 0;
                    return Ok(true);
                }
                r => r?,
            };
            let Some(mut r) = r else { return Ok(false) };
            let total = r
                .headers()
                .get("content-range")
                .and_then(|v| v.to_str().ok()?.rsplit('/').next()?.parse().ok());
            let whole = r.status().as_u16() == 200;
            self.buf.clear();
            self.pos = 0;
            let limit = if whole { u64::MAX } else { PART + 1 };
            match r.body_mut().with_config().limit(limit).reader().read_to_end(&mut self.buf) {
                Ok(_) => {}
                Err(_) if tries < TRIES => continue,
                Err(e) => return Err(e),
            }
            if whole {
                // Without a range, it is the whole file.
                self.buf.drain(..(self.next as usize).min(self.buf.len()));
                self.size = self.next + self.buf.len() as u64;
            } else {
                self.size = total.ok_or_else(|| failed("The storage did not say how large a file is"))?;
            }
            self.next += self.buf.len() as u64;
            if self.buf.is_empty() && self.next < self.size {
                return Err(failed("The storage sent less than it has"));
            }
            return Ok(true);
        }
    }
}

impl Read for Pieces<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.pos == self.buf.len() {
            if self.next >= self.size {
                return Ok(0);
            }
            if !self.more()? {
                return Err(io::ErrorKind::NotFound.into());
            }
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn regions() {
        for (host, region) in [
            ("s3.us-west-004.backblazeb2.com", "us-west-004"),
            ("s3.eu-central-1.wasabisys.com", "eu-central-1"),
            ("s3.eu-north-1.amazonaws.com", "eu-north-1"),
            ("s3.amazonaws.com", "us-east-1"),
            ("0a1b.r2.cloudflarestorage.com", "us-east-1"),
            ("192.168.1.20", "us-east-1"),
            ("s3.my-nas.local", "us-east-1"),
        ] {
            assert_eq!(super::region_of(host), region, "{host}");
        }
    }

    use super::*;

    /// The examples in Amazon's documentation of Signature Version 4 for S3.
    #[test]
    fn signatures() {
        let s = Signer {
            region: "us-east-1",
            access_key: "AKIAIOSFODNN7EXAMPLE",
            secret: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            time: "20130524T000000Z",
        };
        let empty = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let head = |more: &[(&str, &str)]| {
            let mut h: Vec<(String, String)> = [
                ("host", "examplebucket.s3.amazonaws.com"),
                ("x-amz-content-sha256", empty),
                ("x-amz-date", "20130524T000000Z"),
            ]
            .iter()
            .chain(more)
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
            h.sort();
            h
        };
        let a = s.sign("GET", "/test.txt", "", &head(&[("range", "bytes=0-9")]), empty);
        assert!(a.ends_with("f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"), "{a}");
        let a = s.sign("GET", "/", "max-keys=2&prefix=J", &head(&[]), empty);
        assert!(a.ends_with("34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7"), "{a}");
    }

    #[test]
    fn answers() {
        let v = "<A><Key>x%20y</Key><Key>b</Key><IsTruncated>true</IsTruncated></A>";
        assert_eq!(elements(v, "Key").collect::<Vec<_>>(), ["x%20y", "b"]);
        assert_eq!((element(v, "IsTruncated"), element(v, "No")), (Some("true"), None));
        assert_eq!(encode("a b/ü+", true), "a%20b/%C3%BC%2B");
        for bad in
            ["ftp://x", "http://s3.example.com", "http://8.8.8.8:9000", "https://x/y", "https://a@b", ""]
        {
            assert!(S3::new(bad, "", "b", "", "k", "s").is_err(), "{bad}");
        }
        for good in [
            "s3.example.com",
            "http://minio:9000",
            "http://192.168.1.5:9000",
            "http://[::1]:9000",
            "http://nas.local",
        ] {
            assert!(S3::new(good, "", "b", "", "k", "s").is_ok(), "{good}");
        }
    }
}
