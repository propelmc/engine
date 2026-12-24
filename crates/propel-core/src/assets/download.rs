//! Verified downloads: every byte is hashed on the way to disk, a mismatch is `download_failed`
//! (exit 10) and never retried, and HTTP 429/5xx, transport errors and bodies that break off are
//! retried with backoff (a Maven Central 429 killed the only AWS leg of Gate C-follow-up [CF]).
//!
//! The HTTP stack sits behind [`Transport`] so the retry and verification rules are tested with
//! scripted responses; [`UreqTransport`] is the real one (rustls on ring, webpki roots).

use crate::PropelError;
use crate::digest::{Sha256Hex, Sha512Hex};
use sha2::{Digest as _, Sha256, Sha512};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// A response: status, headers (names lowercased), and a streaming body.
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Box<dyn Read + Send>,
}

impl std::fmt::Debug for HttpResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpResponse")
            .field("status", &self.status)
            .field("headers", &self.headers)
            .finish_non_exhaustive()
    }
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// `GET url` with extra request headers. Redirects are followed by the transport; non-2xx
/// statuses are returned, not raised; only transport failures are `Err`.
pub trait Transport: Send + Sync {
    fn get(&self, url: &str, headers: &[(&str, &str)]) -> std::io::Result<HttpResponse>;
}

/// The real transport.
#[derive(Debug, Clone)]
pub struct UreqTransport {
    agent: ureq::Agent,
}

impl Default for UreqTransport {
    fn default() -> Self {
        use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
        // ring, not aws-lc-rs: it cross-compiles to static musl with `cargo zigbuild` alone.
        // rustls deprecates it for lacking post-quantum key exchange, which doesn't matter here:
        // every byte is verified against a pinned sha256, so TLS only guards availability.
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
            .max_redirects(10)
            .timeout_connect(Some(Duration::from_secs(30)))
            .timeout_recv_response(Some(Duration::from_secs(60)))
            // A stalled body fails (and is retried) instead of hanging setup forever.
            .timeout_per_read(Some(Duration::from_secs(60)))
            .user_agent(user_agent())
            .build()
            .new_agent();
        UreqTransport { agent }
    }
}

impl Transport for UreqTransport {
    fn get(&self, url: &str, headers: &[(&str, &str)]) -> std::io::Result<HttpResponse> {
        let mut req = self.agent.get(url);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let resp = req.call().map_err(std::io::Error::other)?;
        let status = resp.status().as_u16();
        let headers = resp
            .headers()
            .iter()
            .map(|(k, v)| {
                (
                    k.as_str().to_owned(),
                    String::from_utf8_lossy(v.as_bytes()).into_owned(),
                )
            })
            .collect();
        let body = Box::new(resp.into_body().into_reader());
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }
}

/// `propel-engine/<version> (+<repo>)`: Modrinth asks API clients for an identifying User-Agent.
pub fn user_agent() -> String {
    format!(
        "propel-engine/{} (+https://github.com/propelmc/propel)",
        crate::VERSION
    )
}

/// Retry schedule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Tries per URL.
    pub attempts: u32,
    pub base_delay: Duration,
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        RetryPolicy {
            attempts: 5,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(30),
        }
    }
}

impl RetryPolicy {
    /// The wait before try `n + 1` (n ≥ 1): exponential, or the server's `Retry-After` seconds,
    /// capped at `max_delay` either way.
    pub fn delay(&self, n: u32, retry_after: Option<&str>) -> Duration {
        let backoff = self.base_delay.saturating_mul(1 << (n - 1).min(16));
        let d = retry_after
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(Duration::from_secs)
            .unwrap_or(backoff);
        d.min(self.max_delay)
    }
}

pub fn retryable_status(status: u16) -> bool {
    status == 429 || (500..=599).contains(&status)
}

/// How long a pause between two tries lasts before it looks again whether its outcome is wanted.
const PAUSE_STEP: Duration = Duration::from_millis(100);

/// Retrying GETs over a [`Transport`].
pub struct Http {
    pub transport: Arc<dyn Transport>,
    pub policy: RetryPolicy,
    pub sleep: fn(Duration),
}

impl std::fmt::Debug for Http {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Http")
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

/// Why a single URL gave up.
#[derive(Debug)]
pub enum Fail {
    /// A status not worth retrying with the same request (e.g. 401 needs a token first).
    Status(HttpResponse),
    /// Retries ran out: statuses, transport errors, or bodies that broke off.
    Exhausted(String),
    /// The bytes arrived and are wrong, or the local write failed: never retried or tried
    /// elsewhere.
    Fatal(PropelError),
}

/// One attempt's outcome.
enum Step<T> {
    Done(T),
    Retry {
        why: String,
        retry_after: Option<String>,
    },
    Stop(Fail),
}

impl Http {
    pub fn new(transport: Arc<dyn Transport>) -> Http {
        Http {
            transport,
            policy: RetryPolicy::default(),
            sleep: std::thread::sleep,
        }
    }

    /// Waits `d` before another try; `false` as soon as `wanted` says that nobody needs it.
    fn pause(&self, d: Duration, wanted: Option<&dyn Fn() -> bool>) -> bool {
        let Some(wanted) = wanted else {
            (self.sleep)(d);
            return true;
        };
        let mut left = d;
        while wanted() {
            if left.is_zero() {
                return true;
            }
            let step = left.min(PAUSE_STEP);
            (self.sleep)(step);
            left -= step;
        }
        false
    }

    fn retrying<T>(
        &self,
        wanted: Option<&dyn Fn() -> bool>,
        mut attempt: impl FnMut() -> Step<T>,
    ) -> Result<T, Fail> {
        let mut last = String::new();
        for n in 1..=self.policy.attempts {
            match attempt() {
                Step::Done(t) => return Ok(t),
                Step::Stop(f) => return Err(f),
                Step::Retry { why, retry_after } => {
                    last = why;
                    if n < self.policy.attempts
                        && !self.pause(self.policy.delay(n, retry_after.as_deref()), wanted)
                    {
                        return Err(Fail::Exhausted(format!("{last}, and no longer needed")));
                    }
                }
            }
        }
        Err(Fail::Exhausted(format!(
            "{last} after {} attempts",
            self.policy.attempts
        )))
    }

    /// One GET: a 2xx response, or the step a failed one leads to.
    fn request<T>(&self, url: &str, headers: &[(&str, &str)]) -> Result<HttpResponse, Step<T>> {
        match self.transport.get(url, headers) {
            Ok(r) if (200..300).contains(&r.status) => Ok(r),
            Ok(r) if retryable_status(r.status) => Err(Step::Retry {
                why: format!("HTTP {}", r.status),
                retry_after: r.header("retry-after").map(str::to_owned),
            }),
            Ok(r) => Err(Step::Stop(Fail::Status(r))),
            Err(e) => Err(Step::Retry {
                why: e.to_string(),
                retry_after: None,
            }),
        }
    }

    /// GETs `url`, retrying 429/5xx and transport errors. Returns the first non-retryable
    /// response: 2xx as `Ok`, anything else as `Fail::Status`.
    pub fn get(&self, url: &str, headers: &[(&str, &str)]) -> Result<HttpResponse, Fail> {
        self.retrying(None, || match self.request(url, headers) {
            Ok(r) => Step::Done(r),
            Err(s) => s,
        })
    }

    /// GETs `url` into `dst` through [`write_verified`], retrying like [`Http::get`] and also
    /// when the body breaks off mid-stream. A verification failure is `Fail::Fatal`.
    pub fn download(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        want: &Expected,
        dst: &Path,
    ) -> Result<u64, Fail> {
        self.download_with(url, headers, |body| write_verified(body, dst, want))
    }

    /// GETs `url` and hands each 2xx body to `sink`, retrying like [`Http::get`] and also when
    /// `sink` reports that the body broke off ([`VerifyError::Read`]). A mismatch or a local
    /// failure is `Fail::Fatal`.
    pub fn download_with<T>(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        sink: impl FnMut(Box<dyn Read + Send>) -> Result<T, VerifyError>,
    ) -> Result<T, Fail> {
        self.download_while(url, headers, None, sink)
    }

    /// [`Http::download_with`] that gives up between two tries once `wanted` says `false`.
    pub fn download_while<T>(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        wanted: Option<&dyn Fn() -> bool>,
        mut sink: impl FnMut(Box<dyn Read + Send>) -> Result<T, VerifyError>,
    ) -> Result<T, Fail> {
        self.retrying(wanted, || {
            let r = match self.request(url, headers) {
                Ok(r) => r,
                Err(s) => return s,
            };
            match sink(r.body) {
                Ok(n) => Step::Done(n),
                Err(VerifyError::Read(e)) => Step::Retry {
                    why: format!("the body broke off: {e}"),
                    retry_after: None,
                },
                Err(VerifyError::Mismatch(m)) => Step::Stop(Fail::Fatal(download_failed(url, m))),
                Err(VerifyError::Local(e)) => Step::Stop(Fail::Fatal(e)),
            }
        })
    }
}

pub fn download_failed(url: &str, message: impl Into<String>) -> PropelError {
    PropelError::DownloadFailed {
        url: url.to_owned(),
        message: message.into(),
    }
}

/// What a verified write must produce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Expected {
    pub sha256: Sha256Hex,
    /// The exact length, when known: reading stops one byte past it, so a source can't fill the
    /// disk before the digest check.
    pub size: Option<u64>,
    /// Mode of the published file.
    pub mode: u32,
}

impl Expected {
    pub fn sha256(sha256: Sha256Hex) -> Expected {
        Expected {
            sha256,
            size: None,
            mode: 0o644,
        }
    }
}

/// Why [`write_verified`] failed.
#[derive(Debug)]
pub enum VerifyError {
    /// The source failed mid-stream (worth retrying).
    Read(std::io::Error),
    /// The bytes are not the expected ones (never worth retrying).
    Mismatch(String),
    /// Writing locally failed.
    Local(PropelError),
}

/// What a verified stream must be.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Check {
    pub sha256: Option<Sha256Hex>,
    pub sha512: Option<Sha512Hex>,
    /// The exact length: reading stops one byte past it, so a source can't fill the disk before
    /// the digest check.
    pub size: Option<u64>,
    /// A publisher's legacy digest (Mojang's sha1, Purpur's md5): a transport check only, never
    /// an identity — the sha256 is what a lock pins.
    pub sha1: Option<[u8; 20]>,
    pub md5: Option<[u8; 16]>,
}

/// A hex digest of `N` bytes, as a publisher prints it.
pub fn parse_hex<const N: usize>(s: &str) -> Option<[u8; N]> {
    let mut out = [0u8; N];
    hex::decode_to_slice(s.trim(), &mut out).ok()?;
    Some(out)
}

/// Copies `body` into `out`, hashing on the way (sha256 always, sha512 when expected), then
/// checks every expectation in `want`. Returns the sha256 and the byte count. `local` maps a
/// failed write to `out`.
pub fn copy_verified(
    body: impl Read,
    out: &mut impl Write,
    want: &Check,
    local: &dyn Fn(std::io::Error) -> VerifyError,
) -> Result<(Sha256Hex, u64), VerifyError> {
    let mut body = body.take(want.size.map_or(u64::MAX, |n| n.saturating_add(1)));
    let mut s256 = Sha256::new();
    let mut s512 = want.sha512.map(|_| Sha512::new());
    let mut s1 = want.sha1.map(|_| sha1::Sha1::new());
    let mut m5 = want.md5.map(|_| md5::Md5::new());
    let mut buf = vec![0u8; 1 << 20];
    let mut total = 0u64;
    loop {
        let n = match body.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(VerifyError::Read(e)),
        };
        s256.update(&buf[..n]);
        if let Some(h) = &mut s512 {
            h.update(&buf[..n]);
        }
        if let Some(h) = &mut s1 {
            h.update(&buf[..n]);
        }
        if let Some(h) = &mut m5 {
            h.update(&buf[..n]);
        }
        out.write_all(&buf[..n]).map_err(local)?;
        total += n as u64;
    }
    let discarded = "the file was discarded";
    if let Some(size) = want.size.filter(|s| *s != total) {
        let got = if total > size {
            "more".to_owned()
        } else {
            format!("only {total}")
        };
        return Err(VerifyError::Mismatch(format!(
            "expected {size} bytes, got {got}; {discarded}"
        )));
    }
    let sha256 = Sha256Hex(s256.finalize().into());
    if let Some(w) = want.sha256.filter(|w| *w != sha256) {
        return Err(VerifyError::Mismatch(format!(
            "sha256 mismatch: expected {w}, got {sha256} ({total} bytes); {discarded}"
        )));
    }
    if let (Some(w), Some(h)) = (want.sha1, s1) {
        let got: [u8; 20] = h.finalize().into();
        if got != w {
            return Err(VerifyError::Mismatch(format!(
                "sha1 mismatch: expected {}, got {}; {discarded}",
                hex::encode(w),
                hex::encode(got)
            )));
        }
    }
    if let (Some(w), Some(h)) = (want.md5, m5) {
        let got: [u8; 16] = h.finalize().into();
        if got != w {
            return Err(VerifyError::Mismatch(format!(
                "md5 mismatch: expected {}, got {}; {discarded}",
                hex::encode(w),
                hex::encode(got)
            )));
        }
    }
    if let (Some(w), Some(h)) = (want.sha512, s512) {
        let got = Sha512Hex(h.finalize().into());
        if got != w {
            return Err(VerifyError::Mismatch(format!(
                "sha512 mismatch: expected {w}, got {got}; {discarded}"
            )));
        }
    }
    Ok((sha256, total))
}

/// Streams `body` into `dst` via `dst.partial`, which is published ([`crate::fsx::publish`])
/// only once the bytes verify and is removed on every failure. Returns the byte count.
pub fn write_verified(body: impl Read, dst: &Path, want: &Expected) -> Result<u64, VerifyError> {
    let partial = dst.with_extension("partial");
    let local = |e: std::io::Error| VerifyError::Local(PropelError::io("write", &partial, e));
    if let Some(dir) = dst.parent() {
        std::fs::create_dir_all(dir).map_err(local)?;
    }
    let _ = std::fs::remove_file(&partial);
    let mut f = crate::fsx::create_new_with_mode(want.mode)
        .open(&partial)
        .map_err(local)?;
    let cleanup = crate::fsx::RemoveOnDrop::new(&partial);
    let check = Check {
        sha256: Some(want.sha256),
        size: want.size,
        ..Check::default()
    };
    let (_, total) = copy_verified(body, &mut f, &check, &local)?;
    drop(f);
    crate::fsx::publish(&partial, dst, want.mode).map_err(VerifyError::Local)?;
    cleanup.disarm();
    Ok(total)
}

impl Fail {
    /// The error a caller reports for `url`: any status left after retries is `download_failed`.
    pub fn into_error(self, url: &str) -> PropelError {
        match self {
            Fail::Status(r) => download_failed(url, format!("HTTP {}", r.status)),
            Fail::Exhausted(m) => download_failed(url, m),
            Fail::Fatal(e) => e,
        }
    }
}

/// Hashes a file.
pub fn sha256_file(path: &Path) -> std::io::Result<Sha256Hex> {
    sha256_rest(&mut std::fs::File::open(path)?)
}

/// The sha256 of what is left to read of `f`.
pub fn sha256_rest(f: &mut impl Read) -> std::io::Result<Sha256Hex> {
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        match f.read(&mut buf)? {
            0 => break,
            n => h.update(&buf[..n]),
        }
    }
    Ok(Sha256Hex(h.finalize().into()))
}

/// Whether `path` holds exactly `sha256`. Other bytes are left in place: every writer publishes
/// by renaming over the path, so a file only goes once a verified replacement is ready.
pub fn is_verified(path: &Path, sha256: &Sha256Hex) -> crate::Result<bool> {
    match sha256_file(path) {
        Ok(h) => Ok(h == *sha256),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(PropelError::io("read", path, e)),
    }
}

/// Downloads `url` into `dst`, verified. Any non-2xx left after retries is `download_failed`.
pub fn fetch_verified(
    http: &Http,
    url: &str,
    headers: &[(&str, &str)],
    want: &Expected,
    dst: &Path,
) -> crate::Result<u64> {
    http.download(url, headers, want, dst)
        .map_err(|f| f.into_error(url))
}

#[cfg(test)]
pub(crate) mod tests;
