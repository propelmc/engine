//! A minimal HTTP/1.1 client for Firecracker's API socket. Firecracker answers every request on
//! the same connection with `Content-Length` framing (no chunking); errors carry
//! `{"fault_message": "…"}`. One connection per request keeps the client trivial; the API
//! calls on the boot path are a handful, each well under a millisecond.

use serde_json::Value;
use std::fmt;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Largest response accepted (instance info and errors are a few hundred bytes).
pub const MAX_RESPONSE: usize = 1 << 20;

/// How often a request waiting for its answer asks whether to give up.
const STOP_POLL: Duration = Duration::from_millis(200);

#[derive(Debug)]
pub enum FcError {
    Io {
        request: String,
        err: io::Error,
    },
    /// A response that isn't HTTP/1.1 as Firecracker speaks it.
    Malformed {
        request: String,
        why: String,
    },
    /// A non-2xx status, with Firecracker's `fault_message` when present.
    Status {
        request: String,
        status: u16,
        fault: String,
    },
}

impl fmt::Display for FcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FcError::Io { request, err } => write!(f, "firecracker {request}: {err}"),
            FcError::Malformed { request, why } => {
                write!(f, "firecracker {request}: malformed response: {why}")
            }
            FcError::Status {
                request,
                status,
                fault,
            } => write!(f, "firecracker {request}: {status} {fault}"),
        }
    }
}

impl std::error::Error for FcError {}

/// A parsed response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

/// Where the header block ends (`\r\n\r\n`), if it has.
fn header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

/// Parses a complete response; `Ok(None)` when `raw` is a valid prefix that needs more bytes.
pub fn parse(raw: &[u8]) -> Result<Option<Response>, String> {
    let Some(end) = header_end(raw) else {
        return if raw.len() > 64 << 10 {
            Err("header block too large".into())
        } else {
            Ok(None)
        };
    };
    let head = std::str::from_utf8(&raw[..end]).map_err(|_| "headers are not UTF-8".to_owned())?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    // Firecracker sends `HTTP/1.1 204 ` — a status code with an empty reason phrase.
    let mut parts = status_line.splitn(3, ' ');
    if parts.next() != Some("HTTP/1.1") {
        return Err(format!("status line {status_line:?}"));
    }
    let status: u16 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .filter(|s| (100..600).contains(s))
        .ok_or_else(|| format!("status line {status_line:?}"))?;
    let mut len = 0usize;
    for l in lines.filter(|l| !l.is_empty()) {
        let (k, v) = l.split_once(':').ok_or_else(|| format!("header {l:?}"))?;
        if k.eq_ignore_ascii_case("content-length") {
            len = v.trim().parse().map_err(|_| format!("Content-Length {v:?}"))?;
        } else if k.eq_ignore_ascii_case("transfer-encoding") {
            return Err("chunked responses are not expected from Firecracker".into());
        }
    }
    if len > MAX_RESPONSE {
        return Err(format!("Content-Length {len} exceeds {MAX_RESPONSE}"));
    }
    if raw.len() < end + len {
        return Ok(None);
    }
    Ok(Some(Response {
        status,
        body: raw[end..end + len].to_vec(),
    }))
}

/// `fault_message` of an error body, else the body as text.
pub fn fault_message(body: &[u8]) -> String {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v.get("fault_message").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| String::from_utf8_lossy(body).trim().to_owned())
}

/// The serialised request.
pub fn encode(method: &str, path: &str, body: Option<&Value>) -> Vec<u8> {
    let data = body
        .map(|b| serde_json::to_vec(b).expect("JSON serialises"))
        .unwrap_or_default();
    let mut out = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        data.len()
    )
    .into_bytes();
    out.extend(data);
    out
}

#[derive(Debug, Clone)]
pub struct FcApi {
    pub sock: PathBuf,
    /// Per-request read/write timeout.
    pub timeout: Duration,
}

impl FcApi {
    pub fn new(sock: &Path, timeout: Duration) -> FcApi {
        FcApi {
            sock: sock.to_path_buf(),
            timeout,
        }
    }

    pub fn request(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Response, FcError> {
        self.request_unless(method, path, body, &|| false)
    }

    /// [`FcApi::request`], given up as soon as `stop` says so (asked every [`STOP_POLL`]).
    fn request_unless(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        stop: &dyn Fn() -> bool,
    ) -> Result<Response, FcError> {
        let request = format!("{method} {path}");
        let io = |err| FcError::Io {
            request: request.clone(),
            err,
        };
        let mut s = UnixStream::connect(&self.sock).map_err(io)?;
        s.set_read_timeout(Some(self.timeout.min(STOP_POLL)))
            .map_err(io)?;
        s.set_write_timeout(Some(self.timeout)).map_err(io)?;
        s.write_all(&encode(method, path, body)).map_err(io)?;
        let deadline = Instant::now() + self.timeout;
        let mut raw = Vec::with_capacity(512);
        let mut buf = [0u8; 4096];
        loop {
            match parse(&raw) {
                Ok(Some(r)) => return Ok(r),
                Ok(None) => {}
                Err(why) => return Err(FcError::Malformed { request, why }),
            }
            let n = match s.read(&mut buf) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                    if stop() {
                        return Err(io(io::Error::new(io::ErrorKind::Interrupted, "stopped")));
                    }
                    if Instant::now() >= deadline {
                        return Err(io(e));
                    }
                    continue;
                }
                Err(e) => return Err(io(e)),
            };
            if n == 0 {
                return Err(FcError::Malformed {
                    request,
                    why: format!("connection closed after {} bytes", raw.len()),
                });
            }
            raw.extend_from_slice(&buf[..n]);
        }
    }

    fn checked(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        stop: &dyn Fn() -> bool,
    ) -> Result<Response, FcError> {
        let r = self.request_unless(method, path, body, stop)?;
        if (200..300).contains(&r.status) {
            Ok(r)
        } else {
            Err(FcError::Status {
                request: format!("{method} {path}"),
                status: r.status,
                fault: fault_message(&r.body),
            })
        }
    }

    pub fn put(&self, path: &str, body: &Value) -> Result<(), FcError> {
        self.put_unless(path, body, &|| false)
    }

    /// [`FcApi::put`], given up as soon as `stop` says so.
    pub fn put_unless(&self, path: &str, body: &Value, stop: &dyn Fn() -> bool) -> Result<(), FcError> {
        self.checked("PUT", path, Some(body), stop).map(drop)
    }

    /// `PATCH /vm {"state": "Paused"}`: the only state change this client can make. There is
    /// no call that moves a VM back to running. Given up as soon as `stop` says so.
    pub fn pause_unless(&self, stop: &dyn Fn() -> bool) -> Result<(), FcError> {
        let paused = serde_json::json!({ "state": "Paused" });
        self.checked("PATCH", "/vm", Some(&paused), stop).map(drop)
    }

    pub fn get(&self, path: &str) -> Result<Value, FcError> {
        let r = self.checked("GET", path, None, &|| false)?;
        serde_json::from_slice(&r.body).map_err(|e| FcError::Malformed {
            request: format!("GET {path}"),
            why: e.to_string(),
        })
    }

    /// Waits until the API socket accepts connections, or `alive` says the process is gone, or
    /// `timeout`. Only "not there yet" (`NotFound`, `ConnectionRefused`) is retried; any other
    /// connect error (an over-long path, permissions) can't resolve by waiting and returns at
    /// once. `Err` carries the reason.
    pub fn wait_listening(&self, timeout: Duration, alive: impl Fn() -> bool) -> Result<Duration, String> {
        let t0 = Instant::now();
        loop {
            match UnixStream::connect(&self.sock) {
                Ok(_) => return Ok(t0.elapsed()),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) => {}
                Err(e) => return Err(format!("connect {}: {e}", self.sock.display())),
            }
            if !alive() {
                return Err("firecracker exited before its API socket accepted connections".into());
            }
            if t0.elapsed() >= timeout {
                return Err(format!(
                    "{} did not accept connections within {} ms",
                    self.sock.display(),
                    timeout.as_millis()
                ));
            }
            std::thread::sleep(Duration::from_micros(500));
        }
    }
}

#[cfg(test)]
mod tests;
