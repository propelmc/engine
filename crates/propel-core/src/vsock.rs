//! The host end of the two guest channels, over Firecracker's hybrid vsock (`<instance>/v.sock`):
//! STEP on port 53 (spec §4.4) and the NDJSON control channel on port 52 (§4.5).
//!
//! Connecting is `CONNECT <port>\n` → `OK <host_port>\n`. Firecracker closes the connection when
//! no guest listener exists yet, so [`connect`] retries every 2 ms until its deadline (the guest
//! may still be booting, or faulting its pages back in after a restore).

use crate::console::strip_ansi;
use crate::error::{duration_ms, is_timeout};
use crate::{PropelError, Result};
use propel_proto::api::{ClockFrom, EXEC_FIRST_LINE_MS};
use propel_proto::control::{
    ConsoleResult, ControlError, ControlErrorCode, Event, ExecResult, GuestFrame, HelloResult, LogLine,
    LogsResult, MAX_LINE_BYTES, MdsSetResult, Op, PROTOCOL, RenewRandomResult, Reply, Request,
};
use propel_proto::line::{Line, read_line};
use propel_proto::step::{StepReady, StepRequest, StepResponse};
use propel_proto::vsock::{
    CONTROL_PORT, STEP_PORT, decode_connect_reply, encode_connect, read_handshake_line,
};
use std::io::{self, BufReader, Read, Write};
/// A guest channel's connection: Firecracker's hybrid vsock (a Unix socket) or, on gVisor, TCP.
/// Every caller only reads, writes, sets timeouts and shuts down, which are the same socket
/// calls on either. (On Windows, which runs no guest, only the TCP kind exists.)
#[cfg(unix)]
pub type Stream = std::os::unix::net::UnixStream;
/// See the Unix variant.
#[cfg(not(unix))]
pub type Stream = std::net::TcpStream;
use std::path::Path;
use std::time::{Duration, Instant};

/// Spec §4.4: connect is retried every 2 ms for up to 10 s.
pub const CONNECT_RETRY: Duration = Duration::from_millis(2);
pub const STEP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Two-phase correction threshold (§4.4): a second STEP if the guest is off by more.
pub const STEP_TOLERANCE_NS: i64 = 50_000_000;

/// What a gVisor instance's `v.sock` holds: a regular file, `tcp <addr>\n`, naming its guest's
/// control listener on the sandbox's own netstack (a Unix socket can't be checkpointed there).
const TCP_ENDPOINT: &str = "tcp ";

/// Writes a gVisor instance's `v.sock`: control (port 52 only) is TCP to `addr`.
pub fn write_tcp_endpoint(path: &Path, addr: std::net::SocketAddr) -> Result<()> {
    crate::fsx::write_atomic(path, format!("{TCP_ENDPOINT}{addr}\n").as_bytes(), 0o600)
}

/// The control address a `v.sock` that is a regular file names (`None`: a Unix socket, or
/// nothing yet).
pub fn tcp_endpoint(path: &Path) -> io::Result<Option<std::net::SocketAddr>> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => {}
        Ok(_) => return Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    }
    let text = std::fs::read_to_string(path)?;
    text.trim_end()
        .strip_prefix(TCP_ENDPOINT)
        .and_then(|a| a.parse().ok())
        .map(Some)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: {text:?} is no endpoint", path.display()),
            )
        })
}

/// A TCP connection to a gVisor guest's control listener, as a [`Stream`]. Only the control port exists there (no STEP: a sandbox's clock is the host's).
fn tcp_connect(addr: std::net::SocketAddr, port: u32, io_timeout: Duration) -> io::Result<Stream> {
    if port != CONTROL_PORT {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("a gVisor guest serves only the control port {CONTROL_PORT}, not {port}"),
        ));
    }
    let s = std::net::TcpStream::connect_timeout(&addr, io_timeout)?;
    s.set_nodelay(true)?;
    #[cfg(unix)]
    return Ok(Stream::from(std::os::fd::OwnedFd::from(s)));
    #[cfg(not(unix))]
    Ok(s)
}

/// A connection to Firecracker's hybrid vsock socket (none on Windows, which runs no guest).
#[cfg(unix)]
fn hybrid(uds: &Path) -> io::Result<Stream> {
    Stream::connect(uds)
}

/// See the Unix variant.
#[cfg(not(unix))]
fn hybrid(uds: &Path) -> io::Result<Stream> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!("{}: hybrid vsock needs a Unix socket", uds.display()),
    ))
}

/// A connection whose reads wait until `until`, or until `abort`, asked every [`POLL`], fails.
struct Patient<'a> {
    s: &'a Stream,
    until: Instant,
    abort: &'a dyn Fn() -> Result<()>,
}

impl Read for Patient<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let left = self.until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "no answer in time"));
            }
            // Best effort, as for a [`DeadlineStream`].
            let _ = self
                .s
                .set_read_timeout(Some(left.clamp(Duration::from_millis(1), POLL)));
            match (&mut self.s).read(buf) {
                Err(e) if is_timeout(&e) => (self.abort)().map_err(io::Error::other)?,
                r => return r,
            }
        }
    }
}

/// One attempt: connect and complete the handshake, or say why not.
fn try_connect(
    uds: &Path,
    port: u32,
    io_timeout: Duration,
    abort: &dyn Fn() -> Result<()>,
) -> io::Result<Stream> {
    if let Some(addr) = tcp_endpoint(uds)? {
        return tcp_connect(addr, port, io_timeout);
    }
    let mut s = hybrid(uds)?;
    s.set_write_timeout(Some(io_timeout))?;
    s.write_all(encode_connect(port).as_bytes())?;
    let answer = &mut Patient {
        s: &s,
        until: Instant::now() + io_timeout,
        abort,
    };
    let line = read_handshake_line(answer)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::ConnectionAborted, "no guest listener yet"))?;
    decode_connect_reply(&line).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    s.set_read_timeout(None)?;
    s.set_write_timeout(None)?;
    Ok(s)
}

/// Opens a stream to guest `port`, retrying every `retry` until `timeout`. `abort` runs between
/// attempts, and while one waits for its answer; an error from it ends the wait (a dead VM, a stop
/// request).
pub fn connect_with(
    uds: &Path,
    port: u32,
    timeout: Duration,
    retry: Duration,
    abort: impl Fn() -> Result<()>,
) -> Result<Stream> {
    let t0 = Instant::now();
    loop {
        let left = timeout.saturating_sub(t0.elapsed());
        let why = match try_connect(
            uds,
            port,
            left.clamp(Duration::from_millis(50), Duration::from_secs(2)),
            &abort,
        ) {
            Ok(s) => return Ok(s),
            // A port the guest can't serve (STEP on gVisor) never appears: no retrying.
            Err(e) if e.kind() == io::ErrorKind::Unsupported => {
                return Err(PropelError::EnvUnsupported {
                    message: e.to_string(),
                    remedy: None,
                });
            }
            Err(e) => e,
        };
        abort()?;
        if t0.elapsed() >= timeout {
            return Err(PropelError::timeout(
                format!("guest vsock port {port} via {} ({why})", uds.display()),
                timeout,
            ));
        }
        std::thread::sleep(retry);
    }
}

/// Opens a stream to guest `port`, retrying every [`CONNECT_RETRY`] until `timeout`.
pub fn connect(uds: &Path, port: u32, timeout: Duration) -> Result<Stream> {
    connect_with(uds, port, timeout, CONNECT_RETRY, || Ok(()))
}

// ---- STEP (port 53) --------------------------------------------------------------------------

/// Sends one STEP on `s` and reads the reply.
pub fn step_on(s: &mut Stream, req: &StepRequest, timeout: Duration) -> Result<StepReady> {
    let fail = |m: String| PropelError::StepFailed { message: m };
    s.set_read_timeout(Some(timeout))
        .map_err(|e| fail(e.to_string()))?;
    s.write_all(req.encode().as_bytes())
        .map_err(|e| fail(format!("send: {e}")))?;
    let mut line = Vec::new();
    read_line(
        &mut BufReader::new(&mut *s),
        propel_proto::step::MAX_LINE_BYTES,
        &mut line,
    )
    .map_err(|e| fail(format!("read reply: {e}")))?;
    match StepResponse::decode(&String::from_utf8_lossy(&line)) {
        Ok(StepResponse::Ready(r)) if r.rc == 0 => Ok(r),
        Ok(StepResponse::Ready(r)) => Err(fail(format!("clock_settime failed with errno {}", r.rc))),
        Ok(StepResponse::Err(e)) => Err(fail(format!("guest answered ERR {e}"))),
        Err(e) => Err(fail(format!("{e} in {:?}", String::from_utf8_lossy(&line)))),
    }
}

/// What a restored guest's wall clock is to show ([`step_clock`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestClock {
    /// The host's time plus this offset.
    Host { offset_ns: i64 },
    /// The snapshot's own time, going on from where it was taken.
    Snapshot,
}

impl GuestClock {
    /// What a spawn asked for.
    pub fn new(from: ClockFrom, offset_ms: i64) -> GuestClock {
        match from {
            ClockFrom::Host => GuestClock::Host {
                offset_ns: offset_ms.saturating_mul(1_000_000),
            },
            ClockFrom::Snapshot => GuestClock::Snapshot,
        }
    }
}

/// The outcome of a (possibly two-phase) clock step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClockStep {
    pub steps: u32,
    pub target_ns: i64,
    /// The guest's wall clock minus the host's: the offset asked for, or how far behind the
    /// snapshot's own time is.
    pub offset_ns: i64,
    /// Guest `CLOCK_REALTIME` after the first step minus the host's target at its reply: what
    /// decided the second step.
    pub first_delta_ns: i64,
    /// Guest `CLOCK_REALTIME` after the last step minus the host's wall clock + offset then.
    pub guest_wall_delta_ns: i64,
    pub rng_injected: u32,
    pub first: StepReady,
    pub last: StepReady,
}

/// Whether the guest needs a second step: off by more than the tolerance at `host_now`.
pub fn needs_second_step(r: &StepReady, host_target_now: i64) -> bool {
    (host_target_now - r.rt_after).abs() > STEP_TOLERANCE_NS
}

fn realtime_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i64)
}

/// 32 bytes of host entropy for the guest's pool.
fn host_entropy() -> io::Result<Vec<u8>> {
    let mut b = vec![0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(b)
}

/// Steps the guest's wall clock to the host's plus an offset (§4.4 host policy): 32 bytes of
/// host entropy with the first step when `inject`, and a second step if the first landed more
/// than 50 ms off. With [`GuestClock::Snapshot`] the one request leaves the clock alone.
pub fn step_clock(uds: &Path, clock: GuestClock, inject: bool, timeout: Duration) -> Result<ClockStep> {
    let mut s = connect(uds, STEP_PORT, timeout.min(STEP_CONNECT_TIMEOUT))?;
    let seed = if inject {
        Some(host_entropy().map_err(|e| PropelError::StepFailed {
            message: format!("host entropy: {e}"),
        })?)
    } else {
        None
    };
    let injected = seed.as_ref().map_or(0, |s| s.len() as u32);
    let rng_injected = |first: &StepReady| match first.inject_err {
        0 => first.inject.min(injected),
        _ => 0,
    };
    let offset_ns = match clock {
        GuestClock::Host { offset_ns } => offset_ns,
        GuestClock::Snapshot => {
            let request = StepRequest {
                target_unix_ns: None,
                seed,
            };
            let only = step_on(&mut s, &request, timeout)?;
            return Ok(ClockStep {
                steps: 1,
                target_ns: only.rt_after,
                offset_ns: only.rt_after - realtime_ns(),
                first_delta_ns: 0,
                guest_wall_delta_ns: 0,
                rng_injected: rng_injected(&only),
                first: only,
                last: only,
            });
        }
    };
    let target_now = || realtime_ns() + offset_ns;
    let mut target_ns = target_now();
    let first = step_on(
        &mut s,
        &StepRequest {
            target_unix_ns: Some(target_ns),
            seed,
        },
        timeout,
    )?;
    let mut last = first;
    let mut steps = 1;
    let now = target_now();
    let first_delta_ns = first.rt_after - now;
    if needs_second_step(&first, now) {
        target_ns = now;
        last = step_on(
            &mut s,
            &StepRequest {
                target_unix_ns: Some(target_ns),
                seed: None,
            },
            timeout,
        )?;
        steps = 2;
    }
    Ok(ClockStep {
        steps,
        target_ns,
        offset_ns,
        first_delta_ns,
        guest_wall_delta_ns: last.rt_after - target_now(),
        rng_injected: rng_injected(&first),
        first,
        last,
    })
}

// ---- control (port 52) -----------------------------------------------------------------------

/// A control-channel failure as a [`PropelError`].
pub fn control_error(e: ControlError) -> PropelError {
    match e.code {
        ControlErrorCode::Timeout => PropelError::Timeout {
            what: format!("the guest ({})", e.message),
            after_ms: 0,
        },
        ControlErrorCode::BadRequest => PropelError::InvalidArgument(e.message),
        ControlErrorCode::ExecDisabled => PropelError::EnvUnsupported {
            message: e.message,
            remedy: Some("rebuild the snapshot with `debug_exec = true`".into()),
        },
        ControlErrorCode::JavaNotRunning => PropelError::GuestCrashed {
            message: e.message,
            log_tail: vec![],
        },
        ControlErrorCode::ProtocolMismatch => PropelError::VersionMismatch {
            client: format!("control protocol {PROTOCOL}"),
            daemon: e.message,
            remedy: None,
        },
        ControlErrorCode::FlushFailed => PropelError::FlushFailed { message: e.message },
        ControlErrorCode::Unsupported | ControlErrorCode::NoRoom | ControlErrorCode::Internal => {
            PropelError::Internal(format!("guest: {e}"))
        }
    }
}

/// The message of a closed control channel (a dead guest), so callers can tell it apart.
pub const CHANNEL_CLOSED: &str = "guest closed the control channel";

fn too_many_stale(request: &str) -> PropelError {
    PropelError::Internal(format!(
        "guest sent {MAX_STALE_FRAMES} frames that don't answer {request}"
    ))
}

fn io_err(e: io::Error) -> PropelError {
    if is_timeout(&e) {
        PropelError::timeout("the guest control channel", Duration::ZERO)
    } else {
        PropelError::Internal(format!("guest control channel: {e}"))
    }
}

/// The most frames [`Control::call`] skips (replies to abandoned requests, a follow's
/// leftovers) before it gives up on the reply: a guest that floods stale frames fails the call
/// early instead of keeping it busy until its deadline.
pub const MAX_STALE_FRAMES: usize = 256;
/// How often [`Control::call_unless`] asks whether to stop.
const STOP_POLL: Duration = Duration::from_millis(100);

/// How often a long exchange asks whether it is to go on ([`Control::next_for`]).
const POLL: Duration = Duration::from_millis(100);

/// A socket whose every `read` waits only until one shared deadline: a guest that trickles a
/// byte at a time can't stretch a call past it (a per-read timeout restarts with each byte).
#[derive(Debug)]
struct DeadlineStream {
    s: Stream,
    deadline: Option<Instant>,
}

impl Read for DeadlineStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(d) = self.deadline {
            let left = d.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "deadline passed"));
            }
            // Best effort: macOS refuses timeouts on a socket whose peer is gone, and the read
            // then reports the hang-up anyway.
            let _ = self.s.set_read_timeout(Some(left.max(Duration::from_millis(1))));
        }
        self.s.read(buf)
    }
}

/// A connection to the control channel. Requests are answered in order.
#[derive(Debug)]
pub struct Control {
    r: BufReader<DeadlineStream>,
    w: Stream,
    next_id: u64,
    /// A frame cut short by a read timeout: the rest arrives with the next read.
    pending: Vec<u8>,
}

impl Control {
    pub fn on(stream: Stream) -> Result<Control> {
        let w = stream.try_clone().map_err(io_err)?;
        Ok(Control {
            r: BufReader::new(DeadlineStream {
                s: stream,
                deadline: None,
            }),
            w,
            next_id: 1,
            pending: Vec::new(),
        })
    }

    /// Checks the protocol version.
    pub fn hello(&mut self, timeout: Duration) -> Result<HelloResult> {
        self.call(Op::Hello { protocol: PROTOCOL }, timeout)
    }

    /// Connects and checks the protocol version (`hello`).
    pub fn connect(uds: &Path, timeout: Duration) -> Result<(Control, HelloResult)> {
        Control::connect_unless(uds, timeout, &|| false)
    }

    /// [`Control::connect`] that also ends, soon after `stop` says so, with [`crate::boot::stopped`].
    pub fn connect_unless(
        uds: &Path,
        timeout: Duration,
        stop: &dyn Fn() -> bool,
    ) -> Result<(Control, HelloResult)> {
        let stream = connect_with(uds, CONTROL_PORT, timeout, CONNECT_RETRY, || match stop() {
            true => Err(crate::boot::stopped("while the guest was called")),
            false => Ok(()),
        })?;
        let mut c = Control::on(stream)?;
        let hello = c.call_unless(Op::Hello { protocol: PROTOCOL }, timeout, Some(stop))?;
        Ok((c, hello))
    }

    fn send(&mut self, op: Op) -> Result<u64> {
        let id = self.next_id;
        self.next_id += 1;
        self.w
            .write_all(Request { id, op }.encode().as_bytes())
            .map_err(|e| match e.kind() {
                io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset => {
                    PropelError::Internal(CHANNEL_CLOSED.into())
                }
                _ => io_err(e),
            })?;
        Ok(id)
    }

    fn frame(&mut self) -> Result<GuestFrame> {
        let read = read_line(&mut self.r, MAX_LINE_BYTES, &mut self.pending);
        let result = match read.map_err(io_err)? {
            Line::Complete => GuestFrame::decode(&String::from_utf8_lossy(&self.pending))
                .map_err(|e| PropelError::Internal(format!("guest sent {e}"))),
            Line::Eof => Err(PropelError::Internal(CHANNEL_CLOSED.into())),
            Line::TooLong => Err(PropelError::Internal(format!(
                "guest sent a frame over {MAX_LINE_BYTES} bytes"
            ))),
        };
        self.pending.clear();
        result
    }

    /// One request → its typed result. `timeout` bounds the whole wait for the reply: one
    /// deadline from the start, however the guest paces its bytes or how many stale frames
    /// (at most [`MAX_STALE_FRAMES`]) come first.
    pub fn call<T: serde::de::DeserializeOwned>(&mut self, op: Op, timeout: Duration) -> Result<T> {
        self.call_unless(op, timeout, None)
    }

    /// [`Control::call`] that also ends, soon after `stop` says so, with [`crate::boot::stopped`].
    pub fn call_unless<T: serde::de::DeserializeOwned>(
        &mut self,
        op: Op,
        timeout: Duration,
        stop: Option<&dyn Fn() -> bool>,
    ) -> Result<T> {
        let timeout = timeout.max(Duration::from_millis(1));
        let deadline = Instant::now() + timeout;
        // A guest that never reads can't wedge the send either.
        let _ = self.w.set_write_timeout(Some(timeout));
        let name = op.name();
        let id = self.send(op)?;
        let mut stale = 0;
        loop {
            self.r.get_mut().deadline = Some(match stop {
                Some(_) => deadline.min(Instant::now() + STOP_POLL),
                None => deadline,
            });
            let f = match self.frame() {
                Err(PropelError::Timeout { .. }) if stop.is_some_and(|stop| stop()) => {
                    return Err(crate::boot::stopped(&format!("during the guest's `{name}`")));
                }
                Err(PropelError::Timeout { .. }) if Instant::now() < deadline => continue,
                Err(PropelError::Timeout { .. }) => {
                    return Err(PropelError::timeout(
                        format!("the guest's reply to `{name}`"),
                        timeout,
                    ));
                }
                f => f?,
            };
            match f {
                GuestFrame::Reply(r) if r.id() == id => return r.into_result().map_err(control_error),
                GuestFrame::Reply(Reply::Err { id: 0, error }) => return Err(control_error(error)),
                // A stale frame from an abandoned request.
                _ if stale < MAX_STALE_FRAMES => stale += 1,
                _ => return Err(too_many_stale(&format!("`{name}`"))),
            }
        }
    }

    /// Sends a request whose reply takes more than one frame ([`Control::next_for`]); its id.
    pub(crate) fn request(&mut self, op: Op, timeout: Duration) -> Result<u64> {
        let _ = self
            .w
            .set_write_timeout(Some(timeout.max(Duration::from_millis(1))));
        self.send(op)
    }

    /// The next frame for request `id`: an event, or the reply, after at most [`MAX_STALE_FRAMES`]
    /// others. `abort` is asked every [`POLL`]; `None` at the deadline.
    pub(crate) fn next_for(
        &mut self,
        id: u64,
        deadline: Instant,
        abort: &dyn Fn() -> Result<()>,
    ) -> Result<Option<GuestFrame>> {
        let mut stale = 0;
        loop {
            abort()?;
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            self.r.get_mut().deadline = Some(deadline.min(now + POLL));
            match self.frame() {
                Ok(GuestFrame::Reply(r)) if r.id() == 0 || r.id() == id => {
                    return Ok(Some(GuestFrame::Reply(r)));
                }
                Ok(GuestFrame::Event { id: of, event }) if of == id => {
                    return Ok(Some(GuestFrame::Event { id, event }));
                }
                Ok(_) if stale == MAX_STALE_FRAMES => return Err(too_many_stale("the request")),
                Ok(_) => stale += 1,
                Err(PropelError::Timeout { .. }) => {}
                Err(e) => return Err(e),
            }
        }
    }

    /// Writes `bytes` as they are. `abort` is asked every [`POLL`]; `false` at the deadline.
    pub(crate) fn send_raw(
        &mut self,
        mut bytes: &[u8],
        deadline: Instant,
        abort: &dyn Fn() -> Result<()>,
    ) -> Result<bool> {
        let _ = self.w.set_write_timeout(Some(POLL));
        while !bytes.is_empty() {
            abort()?;
            if Instant::now() >= deadline {
                return Ok(false);
            }
            match self.w.write(bytes) {
                Ok(0) => return Err(PropelError::Internal(CHANNEL_CLOSED.into())),
                Ok(n) => bytes = &bytes[n..],
                Err(e) if is_timeout(&e) || e.kind() == io::ErrorKind::Interrupted => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                    ) =>
                {
                    return Err(PropelError::Internal(CHANNEL_CLOSED.into()));
                }
                Err(e) => return Err(io_err(e)),
            }
        }
        Ok(true)
    }

    pub fn logs(&mut self, from: u64, max_bytes: u64, timeout: Duration) -> Result<LogsResult> {
        self.call(Op::Logs { from, max_bytes }, timeout)
    }

    /// Pages through the log from `from` until it is drained, handing every line to `on_line`;
    /// returns where the next read continues.
    pub fn drain_logs(
        &mut self,
        mut from: u64,
        timeout: Duration,
        mut on_line: impl FnMut(LogLine) -> Result<()>,
    ) -> Result<u64> {
        loop {
            let r = self.logs(from, propel_proto::control::LOGS_MAX_BYTES, timeout)?;
            let more = r.next > from && !r.lines.is_empty();
            for l in r.lines {
                on_line(l)?;
            }
            from = r.next;
            if !more {
                return Ok(from);
            }
        }
    }

    /// Streams log lines from `from` (§4.5 `logs.follow`) to `on_line` (each with the offset
    /// one past it) until it returns `false`, the stream ends (`Ok(true)`), or nothing arrives
    /// for `wait` (`Ok(false)`). The connection is unusable for requests afterwards unless the
    /// stream ended.
    pub fn follow(
        &mut self,
        from: u64,
        wait: impl Fn() -> Option<Duration>,
        mut on_line: impl FnMut(LogLine, u64) -> bool,
    ) -> Result<bool> {
        let id = self.send(Op::LogsFollow { from })?;
        loop {
            let Some(w) = wait() else { return Ok(false) };
            self.r.get_mut().deadline = Some(Instant::now() + w.max(Duration::from_millis(1)));
            let f = match self.frame() {
                Ok(f) => f,
                Err(PropelError::Timeout { .. }) => continue,
                Err(e) => return Err(e),
            };
            match f {
                GuestFrame::Event {
                    id: eid,
                    event: Event::Log { offset, next, text },
                } if eid == id => {
                    if !on_line(LogLine { offset, text }, next) {
                        return Ok(false);
                    }
                }
                GuestFrame::Event {
                    id: eid,
                    event: Event::End,
                } if eid == id => return Ok(true),
                GuestFrame::Reply(r) if r.id() == id || r.id() == 0 => {
                    return Err(match r {
                        Reply::Err { error, .. } => control_error(error),
                        Reply::Ok { .. } => PropelError::Internal("logs.follow answered with a reply".into()),
                    });
                }
                _ => continue,
            }
        }
    }
}

/// What a console `exec` saw (spec §5.2 exec response).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ConsoleExec {
    pub matched: bool,
    /// ANSI-stripped.
    pub lines: Vec<String>,
    pub offset_from: u64,
    /// One past the last returned line.
    pub offset_to: u64,
}

/// Sends a console line and collects the log lines it produced: until `expect` matches (an
/// ANSI-stripped line), or — without `expect` — until `idle` passes with no new line, or until
/// `timeout`. An unmatched `expect` is `expect_not_matched`.
///
/// Without `expect`, the first line gets [`EXEC_FIRST_LINE_MS`] (or `idle`, if longer): a server
/// just restored runs the command, but not always within `idle`.
pub fn console_exec(
    uds: &Path,
    line: &str,
    expect: Option<&regex::Regex>,
    idle: Duration,
    timeout: Duration,
) -> Result<ConsoleExec> {
    let t0 = Instant::now();
    let (mut ctl, _) = Control::connect(uds, timeout)?;
    let c: ConsoleResult = ctl.call(
        Op::Console {
            line: line.to_owned(),
        },
        timeout,
    )?;
    let mut lines = Vec::new();
    let mut matched = false;
    let last_activity = std::cell::Cell::new(Instant::now());
    let quiet = std::cell::Cell::new(idle.max(Duration::from_millis(EXEC_FIRST_LINE_MS)));
    let wait = || {
        let left = timeout.checked_sub(t0.elapsed())?;
        if expect.is_some() {
            return Some(left);
        }
        let idle_left = quiet.get().checked_sub(last_activity.get().elapsed())?;
        Some(left.min(idle_left))
    };
    let mut offset_to = c.log_offset;
    ctl.follow(c.log_offset, wait, |l, next| {
        last_activity.set(Instant::now());
        quiet.set(idle);
        offset_to = next;
        let text = strip_ansi(&l.text);
        let hit = expect.is_some_and(|re| re.is_match(&text));
        lines.push(text);
        matched |= hit;
        !hit
    })?;
    if let (Some(re), false) = (expect, matched) {
        return Err(PropelError::ExpectNotMatched {
            expect: re.as_str().to_owned(),
            lines,
        });
    }
    Ok(ConsoleExec {
        matched,
        lines,
        offset_from: c.log_offset,
        offset_to,
    })
}

/// Sends every line to the console over one control connection without waiting for its
/// output: each line's own result, so one refused line doesn't stop the rest. The connect, the
/// hello and every line share one `deadline`: past it (or after a line timed out — a wedged
/// guest would make every later one wait too) the remaining lines fail without being sent.
pub fn console_lines(uds: &Path, lines: &[String], deadline: Instant) -> Result<Vec<Result<()>>> {
    let budget = deadline.saturating_duration_since(Instant::now());
    let left = || deadline.saturating_duration_since(Instant::now());
    let mut ctl = Control::on(connect(uds, CONTROL_PORT, left())?)?;
    ctl.hello(left())?;
    let mut late = false;
    Ok(lines
        .iter()
        .map(|line| {
            let t = left();
            if late || t.is_zero() {
                late = true;
                return Err(PropelError::timeout("the console lines", budget));
            }
            let r = ctl
                .call::<ConsoleResult>(Op::Console { line: line.clone() }, t)
                .map(|_| ());
            late = matches!(r, Err(PropelError::Timeout { .. }));
            r
        })
        .collect())
}

/// One request on a connection of its own: the connect, the hello and the call share one deadline.
/// `abort` is asked while the connect is retried and once it succeeded: another VM may listen on
/// the same socket by then.
fn call_once<T: serde::de::DeserializeOwned>(
    uds: &Path,
    op: Op,
    timeout: Duration,
    abort: impl Fn() -> Result<()>,
) -> Result<T> {
    let deadline = Instant::now() + timeout;
    let left = || deadline.saturating_duration_since(Instant::now());
    let name = op.name();
    let stream = connect_with(uds, CONTROL_PORT, left(), CONNECT_RETRY, &abort)?;
    abort()?;
    let mut ctl = Control::on(stream)?;
    ctl.hello(left())?;
    ctl.call(op, left()).map_err(|e| match e {
        PropelError::Timeout { .. } => {
            PropelError::timeout(format!("the guest's reply to `{name}`"), timeout)
        }
        e => e,
    })
}

/// The guest's metadata service state ([`Op::MdsSet`]): who it is and the client's metadata at
/// `version`. Returns the version the guest now serves. An error from `abort` ends the wait for
/// the guest to listen.
pub fn mds_set(
    uds: &Path,
    version: u64,
    instance: propel_proto::mds::MdsInstance,
    metadata: serde_json::Value,
    timeout: Duration,
    abort: impl Fn() -> Result<()>,
) -> Result<u64> {
    let op = Op::MdsSet {
        version,
        instance,
        metadata,
    };
    call_once::<MdsSetResult>(uds, op, timeout, abort).map(|r| r.version)
}

/// New random numbers for the guest's JVM ([`Op::RenewRandom`]); `abort` as for [`mds_set`].
pub fn renew_random(
    uds: &Path,
    timeout: Duration,
    abort: impl Fn() -> Result<()>,
) -> Result<RenewRandomResult> {
    call_once(uds, Op::RenewRandom, timeout, abort)
}

/// A debug guest command (`exec --shell`).
pub fn shell_exec(uds: &Path, argv: &[String], timeout: Duration) -> Result<ExecResult> {
    let (mut ctl, _) = Control::connect(uds, timeout)?;
    ctl.call(
        Op::Exec {
            argv: argv.to_vec(),
            timeout_ms: duration_ms(timeout),
        },
        // The guest's own deadline plus its drain grace and the reply's trip.
        timeout + Duration::from_secs(5),
    )
}

#[cfg(all(test, unix))]
mod tests;
