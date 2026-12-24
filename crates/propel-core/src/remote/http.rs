//! [`HttpStore`]: an S3-compatible store (or a plain URL) over HTTP/1.1 with ureq — keep-alive
//! with at most [`super::POOL`] idle connections per host, every request signed (SigV4) when the
//! config has credentials, anonymous otherwise, no redirects followed. A Range GET is bounded
//! by the fetch policy's timeout as a whole; other requests by a connect and a per-read
//! timeout (an upload of `mem.chunks` takes as long as the link needs).

use super::sigv4::{self, EMPTY_SHA256};
use super::{ObjectInfo, ObjectStore, RangeGet, RemoteConfig, SMALL_OBJECT_LIMIT, StoreError};
use crate::digest::Sha256Hex;
use std::io::{Read, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long a connect may take.
const CONNECT: Duration = Duration::from_secs(5);
/// How long any one read or write of a request may stall.
const IO: Duration = Duration::from_secs(30);
/// Error bodies kept for a message.
const ERROR_BODY: u64 = 4 << 10;
/// Each connection's two buffers. ureq's own are 128 KiB each, and it drops an idle connection only while it
/// answers a later request: the 18 a wake leaves behind would hold 4.7 MiB of the daemon's memory, with these
/// 0.7 (a full pool: 16.6 and 2.6).
const BUFFER: usize = 16 << 10;

/// An [`ObjectStore`] over HTTP.
#[derive(Clone)]
pub struct HttpStore {
    cfg: RemoteConfig,
    agent: ureq::Agent,
    /// `Host` as sent (and signed): the endpoint's authority without a default port.
    host: String,
    /// A Range GET's whole budget.
    range_timeout: Duration,
}

impl std::fmt::Debug for HttpStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpStore")
            .field("cfg", &self.cfg)
            .field("range_timeout", &self.range_timeout)
            .finish_non_exhaustive()
    }
}

/// The authority of `endpoint` as a `Host` header carries it (a default port dropped).
fn host_of(endpoint: &str) -> String {
    let (scheme, authority) = endpoint.split_once("://").unwrap_or(("https", endpoint));
    let default = if scheme == "http" { ":80" } else { ":443" };
    authority.strip_suffix(default).unwrap_or(authority).to_owned()
}

impl HttpStore {
    /// A store for `cfg`; Range GETs give up after `range_timeout`.
    pub fn new(cfg: RemoteConfig, range_timeout: Duration) -> HttpStore {
        use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
        // ring, as the asset downloads: it cross-compiles to static musl with zig alone.
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let tls = TlsConfig::builder()
            .provider(TlsProvider::Rustls)
            .root_certs(RootCerts::WebPki)
            .unversioned_rustls_crypto_provider(Arc::new(provider))
            .build();
        let agent = ureq::Agent::config_builder()
            .tls_config(tls)
            .http_status_as_error(false)
            .max_redirects(0)
            .max_idle_connections_per_host(super::POOL)
            .max_idle_connections(super::POOL * 4)
            .input_buffer_size(BUFFER)
            .output_buffer_size(BUFFER)
            .timeout_connect(Some(CONNECT))
            .timeout_per_read(Some(IO))
            .timeout_per_write(Some(IO))
            .user_agent(crate::assets::download::user_agent())
            .build()
            .new_agent();
        HttpStore {
            host: host_of(&cfg.endpoint),
            cfg,
            agent,
            range_timeout,
        }
    }

    pub fn config(&self) -> &RemoteConfig {
        &self.cfg
    }

    /// The encoded request path of `key` (`None`: the bucket root, for a listing).
    fn path(&self, key: Option<&str>) -> String {
        let mut p = String::new();
        if let Some(b) = &self.cfg.bucket {
            p.push('/');
            p.push_str(&sigv4::encode_path(b));
        }
        match key {
            Some(k) => {
                p.push('/');
                p.push_str(&sigv4::encode_path(k));
            }
            None if p.is_empty() => p.push('/'),
            None => {}
        }
        p
    }

    /// The URL and the headers (signed when there are credentials) of one request.
    fn prepare(
        &self,
        method: &str,
        key: Option<&str>,
        query: &[(String, String)],
        extra: &[(String, String)],
        payload_sha256: &str,
    ) -> (String, Vec<(String, String)>) {
        let path = self.path(key);
        let q = sigv4::canonical_query(query);
        let url = if q.is_empty() {
            format!("{}{path}", self.cfg.endpoint)
        } else {
            format!("{}{path}?{q}", self.cfg.endpoint)
        };
        let mut headers = extra.to_vec();
        if let Some(c) = &self.cfg.credentials {
            headers.extend(sigv4::sign(
                c,
                &self.cfg.region,
                "s3",
                &sigv4::amz_date(jiff::Timestamp::now()),
                &sigv4::Request {
                    method,
                    host: &self.host,
                    path: &path,
                    query,
                    headers: extra,
                    payload_sha256,
                },
            ));
        }
        (url, headers)
    }

    fn transport(key: &str, e: impl std::fmt::Display) -> StoreError {
        StoreError::Transport {
            key: key.to_owned(),
            message: e.to_string(),
        }
    }

    /// A non-2xx answer as an error: 404 is `NotFound`, the rest keep S3's `<Code>` and
    /// `<Message>` (or the body's start).
    fn status_error(key: &str, resp: &mut ureq::http::Response<ureq::Body>) -> StoreError {
        let status = resp.status().as_u16();
        if status == 404 {
            return StoreError::NotFound(key.to_owned());
        }
        let body = resp
            .body_mut()
            .with_config()
            .limit(ERROR_BODY)
            .read_to_vec()
            .unwrap_or_default();
        StoreError::Status {
            key: key.to_owned(),
            status,
            body: error_summary(&String::from_utf8_lossy(&body)),
        }
    }
}

/// `Code: Message` of an S3 error body, else its first line (bounded).
pub fn error_summary(body: &str) -> String {
    match (tag(body, "Code"), tag(body, "Message")) {
        (Some(c), Some(m)) => format!("{}: {}", unescape(c), unescape(m)),
        (Some(c), None) => unescape(c),
        _ => body.lines().next().unwrap_or("").chars().take(200).collect(),
    }
}

/// The text of the first `<name>…</name>` in `s`.
pub fn tag<'a>(s: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = s.find(&open)? + open.len();
    let end = s[start..].find(&close)? + start;
    Some(&s[start..end])
}

/// XML's five predefined entities and numeric character references.
pub fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(end) = rest.find(';') else {
            break;
        };
        let ent = &rest[1..end];
        let ch = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => ent
                .strip_prefix("#x")
                .and_then(|h| u32::from_str_radix(h, 16).ok())
                .or_else(|| ent.strip_prefix('#').and_then(|d| d.parse().ok()))
                .and_then(char::from_u32),
        };
        match ch {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// One `ListObjectsV2` page: its objects and the token of the next one.
pub fn parse_list(xml: &str) -> Result<(Vec<ObjectInfo>, Option<String>), String> {
    if !xml.contains("<ListBucketResult") {
        return Err(format!("not a ListBucketResult: {}", error_summary(xml)));
    }
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(i) = rest.find("<Contents>") {
        let block_end = rest[i..]
            .find("</Contents>")
            .ok_or("an unterminated <Contents>")?
            + i;
        let block = &rest[i..block_end];
        let key = tag(block, "Key").ok_or("a <Contents> without <Key>")?;
        let size = tag(block, "Size")
            .ok_or("a <Contents> without <Size>")?
            .parse::<u64>()
            .map_err(|e| format!("<Size>: {e}"))?;
        out.push(ObjectInfo {
            key: unescape(key),
            size,
            last_modified: tag(block, "LastModified").and_then(|t| t.parse().ok()),
        });
        rest = &rest[block_end..];
    }
    let next = match tag(xml, "IsTruncated") {
        Some("true") => Some(unescape(
            tag(xml, "NextContinuationToken").ok_or("<IsTruncated> without <NextContinuationToken>")?,
        )),
        _ => None,
    };
    Ok((out, next))
}

impl RangeGet for HttpStore {
    fn get_range(&self, key: &str, off: u64, len: u64) -> Result<Vec<u8>, StoreError> {
        self.get_range_timed(key, off, len).map(|(b, _)| b)
    }

    fn get_range_timed(&self, key: &str, off: u64, len: u64) -> Result<(Vec<u8>, Duration), StoreError> {
        if len == 0 {
            return Ok(Default::default());
        }
        let range = vec![("range".to_owned(), format!("bytes={off}-{}", off + len - 1))];
        let (url, headers) = self.prepare("GET", Some(key), &[], &range, EMPTY_SHA256);
        let mut req = self
            .agent
            .get(&url)
            .config()
            .timeout_global(Some(self.range_timeout))
            .build();
        for (k, v) in &headers {
            req = req.header(k, v);
        }
        let sent = Instant::now();
        let mut resp = req.call().map_err(|e| Self::transport(key, e))?;
        let begun = sent.elapsed();
        // A server that ignores Range sends the whole object: usable from 0 only, its first
        // `len` bytes. A 206 must carry exactly the range (one byte more is read to tell).
        let cap = match resp.status().as_u16() {
            206 => len + 1,
            200 if off == 0 => len,
            200 => return Err(Self::transport(key, "the server ignored the Range header")),
            _ => return Err(Self::status_error(key, &mut resp)),
        };
        let mut body = Vec::with_capacity(len as usize + 1);
        resp.body_mut()
            .as_reader()
            .take(cap)
            .read_to_end(&mut body)
            .map_err(|e| Self::transport(key, e))?;
        if body.len() as u64 != len {
            return Err(Self::transport(
                key,
                format!("{} bytes for the {len} asked for at {off}", body.len()),
            ));
        }
        Ok((body, begun))
    }
}

impl ObjectStore for HttpStore {
    fn get(&self, key: &str) -> Result<Vec<u8>, StoreError> {
        let mut out = Vec::new();
        self.get_limited(key, &mut out, SMALL_OBJECT_LIMIT)?;
        Ok(out)
    }

    fn get_to(&self, key: &str, dst: &mut dyn Write) -> Result<u64, StoreError> {
        self.get_limited(key, dst, u64::MAX)
    }

    fn put(&self, key: &str, body: &mut dyn Read, len: u64, sha256: &Sha256Hex) -> Result<(), StoreError> {
        let sha = sha256.to_string();
        let (url, headers) = self.prepare("PUT", Some(key), &[], &[], &sha);
        let mut req = self.agent.put(&url).header("content-length", len.to_string());
        for (k, v) in &headers {
            req = req.header(k, v);
        }
        let mut resp = req
            .send(ureq::SendBody::from_reader(&mut body.take(len)))
            .map_err(|e| Self::transport(key, e))?;
        if !resp.status().is_success() {
            return Err(Self::status_error(key, &mut resp));
        }
        Ok(())
    }

    fn head(&self, key: &str) -> Result<Option<u64>, StoreError> {
        let (url, headers) = self.prepare("HEAD", Some(key), &[], &[], EMPTY_SHA256);
        let mut req = self.agent.head(&url);
        for (k, v) in &headers {
            req = req.header(k, v);
        }
        let mut resp = req.call().map_err(|e| Self::transport(key, e))?;
        match resp.status().as_u16() {
            404 => Ok(None),
            // No (readable) length is no answer: a push must never take it for an empty object.
            s if (200..300).contains(&s) => resp
                .headers()
                .get("content-length")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse().ok())
                .map(Some)
                .ok_or_else(|| Self::transport(key, "a HEAD answer without a Content-Length")),
            _ => Err(Self::status_error(key, &mut resp)),
        }
    }

    fn delete(&self, key: &str) -> Result<(), StoreError> {
        let (url, headers) = self.prepare("DELETE", Some(key), &[], &[], EMPTY_SHA256);
        let mut req = self.agent.delete(&url);
        for (k, v) in &headers {
            req = req.header(k, v);
        }
        let mut resp = req.call().map_err(|e| Self::transport(key, e))?;
        match resp.status().as_u16() {
            404 => Ok(()),
            s if (200..300).contains(&s) => Ok(()),
            _ => Err(Self::status_error(key, &mut resp)),
        }
    }

    fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>, StoreError> {
        let mut out = Vec::new();
        let mut token: Option<String> = None;
        let mut seen = std::collections::HashSet::new();
        loop {
            let mut q = vec![
                ("list-type".to_owned(), "2".to_owned()),
                ("prefix".to_owned(), prefix.to_owned()),
            ];
            if let Some(t) = &token {
                q.push(("continuation-token".to_owned(), t.clone()));
            }
            let (url, headers) = self.prepare("GET", None, &q, &[], EMPTY_SHA256);
            let mut req = self.agent.get(&url);
            for (k, v) in &headers {
                req = req.header(k, v);
            }
            let mut resp = req.call().map_err(|e| Self::transport(prefix, e))?;
            if !resp.status().is_success() {
                return Err(Self::status_error(prefix, &mut resp));
            }
            let body = resp
                .body_mut()
                .with_config()
                .limit(SMALL_OBJECT_LIMIT)
                .read_to_vec()
                .map_err(|e| Self::transport(prefix, e))?;
            let (page, next) =
                parse_list(&String::from_utf8_lossy(&body)).map_err(|e| Self::transport(prefix, e))?;
            out.extend(page);
            match next {
                // A store that hands a token back again would page forever.
                Some(t) if !seen.insert(t.clone()) => {
                    return Err(Self::transport(
                        prefix,
                        format!("the listing repeats its continuation token {t:?}"),
                    ));
                }
                Some(t) => token = Some(t),
                None => break,
            }
        }
        out.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(out)
    }
}

impl HttpStore {
    fn get_limited(&self, key: &str, dst: &mut dyn Write, limit: u64) -> Result<u64, StoreError> {
        let (url, headers) = self.prepare("GET", Some(key), &[], &[], EMPTY_SHA256);
        let mut req = self.agent.get(&url);
        for (k, v) in &headers {
            req = req.header(k, v);
        }
        let mut resp = req.call().map_err(|e| Self::transport(key, e))?;
        if !resp.status().is_success() {
            return Err(Self::status_error(key, &mut resp));
        }
        let mut r = resp.body_mut().as_reader().take(limit.saturating_add(1));
        let n = std::io::copy(&mut r, dst).map_err(|e| Self::transport(key, e))?;
        if n > limit {
            return Err(Self::transport(key, format!("larger than {limit} bytes")));
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests;
