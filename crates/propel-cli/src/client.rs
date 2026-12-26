//! The daemon client (spec §5.2): HTTP/1.1 over the daemon's Unix socket (the default) or its
//! token-authenticated TCP listener (`--host http://ADDR` / `PROPEL_HOST`).
//!
//! One connection per request (`Connection: close`), blocking: the CLI makes a handful of
//! requests per command. Error bodies come back as the daemon's own error (code, message and
//! details intact), so exit codes are the same as if the command ran in-process.

use crate::cli::Host;
use crate::ctx::{Ctx, Platform};
use crate::handshake::Policy;
use crate::service::Service;
#[cfg(unix)]
use propel_core::store::{OLD_LOG, SESSION_LOG};
use propel_core::{PropelError, Result};
use propel_proto::api::{API_HEADER, NDJSON, SHA256_HEADER};
use propel_proto::error::ErrorBody;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long the CLI waits for an auto-started session daemon's socket.
#[cfg(unix)]
const AUTOSTART_WAIT: Duration = Duration::from_secs(15);
/// How long a daemon that ends may take: it saves the worlds of running volumes first.
pub const STOP_WAIT: Duration = Duration::from_secs(propel_core::setup::STOP_TIMEOUT_SECS);
/// How long a TCP connect may take.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a plain request may wait on the daemon (each read and each write): longer than any
/// operation the daemon answers in one piece, unless the request names a longer budget
/// ([`Client::patient`]). A wedged daemon fails the command instead of hanging it.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(600);
/// How long an NDJSON stream may stay silent: the daemon sends a keepalive at least every 10 s
/// (a build's progress every 2 s, a followed log's empty line every 10 s).
pub const STREAM_IDLE: Duration = Duration::from_secs(60);
/// What [`Client::patient`] adds to a request's own budget.
const PATIENCE_MARGIN: Duration = Duration::from_secs(60);
/// A session daemon exits this long after its last instance and request.
#[cfg(unix)]
pub const SESSION_IDLE_EXIT: &str = "10m";

trait Stream: Read + Write + Send {}
impl<T: Read + Write + Send> Stream for T {}

/// Where requests go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Unix(PathBuf),
    Tcp { addr: String, token: Option<String> },
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Target::Unix(p) => write!(f, "unix:{}", p.display()),
            Target::Tcp { addr, .. } => write!(f, "http://{addr}"),
        }
    }
}

/// A request's body.
#[derive(Debug)]
pub enum Body<'a> {
    None,
    Json(Vec<u8>),
    /// A file, streamed (blob uploads).
    File(&'a Path, u64),
}

/// A response: its status and the body, decoded (chunked or not).
pub struct Response {
    pub status: u16,
    reader: BufReader<Box<dyn Read + Send>>,
    /// The target and the read timeout, for a timed-out read's error.
    host: String,
    timeout: Duration,
}

/// Whether `e` is a socket timeout (`SO_RCVTIMEO` / `SO_SNDTIMEO` expired).
fn timed_out(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

/// What a session daemon is told besides. A Mac's has one backend, whatever `PROPEL_BACKEND` says, and
/// listens on nothing but its socket: every other home's would want the same TCP port.
#[cfg(unix)]
const SESSION_ARGS: &[&str] = if cfg!(target_os = "macos") {
    &["--backend", "hvf", "--http", "off"]
} else {
    &[]
};
/// What of the starting command's environment it isn't to have: a Mac's daemon has no object store, and
/// refuses one.
#[cfg(unix)]
const NOT_FOR_SESSIONS: &[&str] = if cfg!(target_os = "macos") {
    &["PROPEL_REMOTE_URL"]
} else {
    &[]
};

/// Held while a session daemon of `store` is started, replaced or taken away, in its run directory. An
/// uninstall may have had it until now: `there` refuses if there is nothing to start one with any more, and
/// then nothing is left of the asking.
pub fn start_lock(
    store: &propel_core::store::Store,
    there: impl Fn() -> Result<()>,
) -> Result<propel_core::fsx::FileLock> {
    let path = store.run.join(propel_core::store::START_LOCK);
    loop {
        there()?;
        store.make_dirs()?;
        let lock = propel_core::fsx::lock_file(&path)?;
        // One that an uninstall has removed meanwhile excludes nobody.
        if !lock.is_at(&path) {
            continue;
        }
        return match there() {
            Ok(()) => Ok(lock),
            Err(e) => {
                let _ = std::fs::remove_file(&path);
                let _ = std::fs::remove_dir(&store.run);
                Err(e)
            }
        };
    }
}

/// Where the daemon at `host` that doesn't answer logs: beside its socket (a session daemon), in the
/// WSL2 distro, which `propel-engine vm shell` reaches, or on the Linux host it runs on.
fn where_to_look(host: &str) -> String {
    #[cfg(unix)]
    if let Some(log) = host
        .strip_prefix("unix:")
        .map(|p| propel_core::fsx::parent_dir(Path::new(p)).join(SESSION_LOG))
        .filter(|p| p.is_file())
    {
        return format!("its log: {}", log.display());
    }
    let _ = host;
    if cfg!(windows) {
        "its log: `propel-engine vm shell -- journalctl -u propel.service`".to_owned()
    } else {
        "its log: `journalctl -u propel.service` on the host it runs on".to_owned()
    }
}

/// What the daemon whose log is at `log` ended with, and where that is: its error, else its last line.
#[cfg(unix)]
fn last_error(log: &Path) -> String {
    let text = std::fs::read(log).unwrap_or_default();
    let text = String::from_utf8_lossy(&text);
    let last = || text.lines().map(str::trim).rfind(|l| !l.is_empty());
    match from_error(&text).or_else(|| last().map(str::to_owned)) {
        Some(said) => format!("{said} (its log: {})", log.display()),
        None => format!("see {}", log.display()),
    }
}

/// The last error in a daemon's log, with the lines after it.
fn from_error(log: &str) -> Option<String> {
    let lines: Vec<&str> = log.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let from = lines.iter().rposition(|l| l.starts_with("error"))?;
    Some(lines[from..].join("; "))
}

/// [`from_error`] without the `error[CODE]: ` before it.
pub fn after_error(log: &str) -> Option<String> {
    let said = from_error(log)?;
    let message = said.split_once(": ").map(|(_, m)| m.to_owned());
    Some(message.unwrap_or(said))
}

/// The error for a read or write of `what` that failed with `e`: a timeout is the daemon not
/// answering (`daemon_unreachable`, with where to look), anything else `other`.
fn io_error(
    host: &str,
    what: &str,
    timeout: Duration,
    e: &std::io::Error,
    other: impl FnOnce() -> PropelError,
) -> PropelError {
    if timed_out(e) {
        PropelError::DaemonUnreachable {
            host: host.to_owned(),
            message: format!(
                "{what}: no answer from the daemon in {}; is it wedged? (see {})",
                propel_core::error::human_ms(u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX)),
                where_to_look(host)
            ),
        }
    } else {
        other()
    }
}

impl std::fmt::Debug for Response {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Response")
            .field("status", &self.status)
            .field("host", &self.host)
            .finish_non_exhaustive()
    }
}

impl Response {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// The body as `T`.
    pub fn json<T: DeserializeOwned>(mut self) -> Result<T> {
        let mut b = Vec::new();
        self.reader.read_to_end(&mut b).map_err(|e| {
            io_error(
                &self.host,
                "reading the daemon's answer",
                self.timeout,
                &e,
                || PropelError::Internal(format!("reading the daemon's answer: {e}")),
            )
        })?;
        serde_json::from_slice(&b).map_err(|e| PropelError::Internal(format!("the daemon's answer: {e}")))
    }

    /// Each non-empty NDJSON line, until `f` returns `false` or the stream ends.
    pub fn lines(mut self, mut f: impl FnMut(&str) -> Result<bool>) -> Result<()> {
        let mut line = String::new();
        loop {
            line.clear();
            let n = self.reader.read_line(&mut line).map_err(|e| {
                io_error(
                    &self.host,
                    "reading the daemon's stream",
                    self.timeout,
                    &e,
                    || PropelError::Internal(format!("reading the daemon's stream: {e}")),
                )
            })?;
            if n == 0 {
                return Ok(());
            }
            let l = line.trim_end_matches(['\r', '\n']);
            // Keepalives.
            if l.trim().is_empty() {
                continue;
            }
            if !f(l)? {
                return Ok(());
            }
        }
    }

    /// The daemon's error for a non-2xx answer.
    fn error(self) -> PropelError {
        let status = self.status;
        let mut b = Vec::new();
        let mut r = self.reader;
        let _ = r.read_to_end(&mut b);
        match serde_json::from_slice::<ErrorBody>(&b) {
            Ok(e) => PropelError::Reported(e.error),
            Err(_) => PropelError::Internal(format!(
                "the daemon answered {status}: {}",
                String::from_utf8_lossy(&b).trim()
            )),
        }
    }
}

/// Decodes `Transfer-Encoding: chunked`.
struct Chunked<R> {
    inner: R,
    left: u64,
    done: bool,
}

impl<R: BufRead> Read for Chunked<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.done {
            return Ok(0);
        }
        if self.left == 0 {
            let mut size = String::new();
            self.inner.read_line(&mut size)?;
            let hex = size.trim().split(';').next().unwrap_or("");
            self.left = u64::from_str_radix(hex, 16).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("bad chunk size {size:?}"),
                )
            })?;
            if self.left == 0 {
                self.done = true;
                return Ok(0);
            }
        }
        let want = buf.len().min(usize::try_from(self.left).unwrap_or(usize::MAX));
        let n = self.inner.read(&mut buf[..want])?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        self.left -= n as u64;
        if self.left == 0 {
            let mut crlf = String::new();
            self.inner.read_line(&mut crlf)?;
        }
        Ok(n)
    }
}

/// The session daemon a command starts: of `exe`, for `store`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub exe: PathBuf,
    pub store: propel_core::store::Store,
}

/// The client: a target and how to start a session daemon when none answers.
#[derive(Debug, Clone)]
pub struct Client {
    pub target: Target,
    /// Into the WSL2 distro: the daemon's `direct` addresses are inside it, so they are dropped from
    /// what the CLI shows (spec §5.6).
    pub bridged: bool,
    /// Start `propel-engine serve --session` when the default socket has no daemon (as root, or on a
    /// Mac).
    autostart: Option<Session>,
    /// The read/write timeout of a plain request ([`CALL_TIMEOUT`]).
    timeout: Duration,
    /// The read timeout of an NDJSON stream ([`STREAM_IDLE`]).
    stream_idle: Duration,
    /// This host's own service, if the target is its socket: it can say why it doesn't answer.
    service: Option<Service>,
}

/// The API token for a TCP target: `$PROPEL_API_TOKEN`, else the one in [`token_file`].
fn token(ctx: &Ctx) -> Option<String> {
    if let Some(t) = ctx.api_token.clone().filter(|t| !t.is_empty()) {
        return Some(t);
    }
    token_file(ctx)
        .and_then(|f| std::fs::read_to_string(f).ok())
        .and_then(|s| crate::ctx::clean_token(&s))
}

/// The file a TCP target's token is read from: the first of `$PROPEL_HOME/api-token` and
/// `~/.propel/api-token` that can be read. `None` when `$PROPEL_API_TOKEN` gives the token.
pub fn token_file(ctx: &Ctx) -> Option<PathBuf> {
    if ctx.api_token.as_ref().is_some_and(|t| !t.is_empty()) {
        return None;
    }
    let mut files = vec![ctx.propel_home.join(propel_core::daemon::listen::TOKEN_FILE)];
    if let Some(h) = std::env::var_os("HOME") {
        files.push(
            PathBuf::from(h)
                .join(".propel")
                .join(propel_core::daemon::listen::TOKEN_FILE),
        );
    }
    // Readable: a file this user may open (read once, by whoever uses it).
    files.into_iter().find(|f| {
        std::fs::File::open(f)
            .and_then(|h| h.metadata())
            .is_ok_and(|m| m.is_file())
    })
}

/// The client for a daemon command: `--host`/`PROPEL_HOST` as given; otherwise this computer's
/// daemon, of this build. On Windows [`crate::wsl::WslBridge::ensure`] has it up first, on a Mac
/// [`crate::mac::connect`] sees to its build (their status lines on `err`, unless `quiet`).
pub fn connect(
    ctx: &Ctx,
    host: Option<&Host>,
    policy: Policy,
    o: crate::Out,
    err: &mut dyn Write,
) -> Result<Client> {
    // Starting or upgrading it takes seconds: each step is a spinner phase.
    let mut sp = crate::ui::Spinner::new(o.ui, o.quiet, err);
    let c = match (host, &ctx.platform) {
        (None, Platform::Wsl(b)) => {
            b.ensure(policy, &mut |m| sp.step(m))?;
            b.client()
        }
        (None, Platform::Mac) => crate::mac::connect(ctx, policy, &mut |m| sp.step(m))?,
        _ => return Ok(Client::new(ctx, host)),
    };
    sp.finish_phase(None);
    Ok(c)
}

/// [`connect`] for what only reads or ends instances (`ls`, `kill`, `ping`): `None` when the WSL2
/// distro sleeps ([`crate::wsl::WslBridge::ensure_awake`]), which is left asleep, as no instance
/// can run in it. Everything else always connects, as [`connect`] does.
pub fn connect_awake(
    ctx: &Ctx,
    host: Option<&Host>,
    policy: Policy,
    o: crate::Out,
    err: &mut dyn Write,
) -> Result<Option<Client>> {
    match (host, &ctx.platform) {
        (None, Platform::Wsl(b)) => {
            let mut sp = crate::ui::Spinner::new(o.ui, o.quiet, err);
            let awake = b.ensure_awake(policy, &mut |m| sp.step(m))?;
            sp.finish_phase(None);
            Ok(awake.map(|_| b.client()))
        }
        _ => connect(ctx, host, policy, o, err).map(Some),
    }
}

impl Client {
    /// The client for this command: `--host`/`PROPEL_HOST`, else the daemon socket in the run
    /// dir (or [`Ctx::local_http`]).
    pub fn new(ctx: &Ctx, host: Option<&Host>) -> Client {
        Client {
            service: Service::of(ctx, host),
            ..Client::to(ctx, host)
        }
    }

    fn to(ctx: &Ctx, host: Option<&Host>) -> Client {
        if host.is_none()
            && let Some(addr) = &ctx.local_http
        {
            return Client::with(
                Target::Tcp {
                    addr: addr.clone(),
                    token: token(ctx),
                },
                None,
            );
        }
        match host {
            Some(Host::Unix(p)) => Client::with(Target::Unix(p.clone()), None),
            Some(Host::Http(a)) => Client::with(
                Target::Tcp {
                    addr: a.clone(),
                    token: token(ctx),
                },
                None,
            ),
            None => Client::with(
                Target::Unix(ctx.run_dir.join(propel_core::daemon::listen::SOCKET_FILE)),
                ctx.autostart.then(|| Session {
                    exe: ctx.exe.clone(),
                    store: ctx.store(),
                }),
            ),
        }
    }

    /// The client for `target` with the default timeouts.
    pub fn with(target: Target, autostart: Option<Session>) -> Client {
        Client {
            target,
            bridged: false,
            autostart,
            timeout: CALL_TIMEOUT,
            stream_idle: STREAM_IDLE,
            service: None,
        }
    }

    /// The same client, never starting a session daemon: what asks whether one runs.
    #[must_use]
    pub fn without_autostart(mut self) -> Client {
        self.autostart = None;
        self
    }

    /// Whether something listens at the target (one connection, closed at once; no request,
    /// no session daemon started): `false` when there is no socket or the connection is
    /// refused, the daemon's own error (`daemon_unreachable`) for anything else.
    pub fn listening(&self) -> Result<bool> {
        use std::io::ErrorKind::{ConnectionRefused, NotFound};
        match self.connect_once(CONNECT_TIMEOUT) {
            Ok(_) => Ok(true),
            Err(e) if matches!(e.kind(), NotFound | ConnectionRefused) => Ok(false),
            Err(e) => Err(self.unreachable(&e)),
        }
    }

    /// The same client, marked as reaching the daemon in WSL2.
    #[must_use]
    pub fn bridged(mut self) -> Client {
        self.bridged = true;
        self
    }

    /// The same client with every read and write bounded by `d` (a quick probe).
    #[must_use]
    pub fn with_timeout(mut self, d: Duration) -> Client {
        self.timeout = d;
        self.stream_idle = d;
        self
    }

    /// The same client, waiting long enough for a request that may itself take `budget` (a
    /// spawn's `--timeout` plus `--wait-capacity`, an exec's `--timeout`).
    #[must_use]
    pub fn patient(&self, budget: Duration) -> Client {
        let mut c = self.clone();
        c.timeout = c.timeout.max(budget.saturating_add(PATIENCE_MARGIN));
        c
    }

    pub fn unreachable(&self, e: &std::io::Error) -> PropelError {
        use std::io::ErrorKind::{ConnectionRefused, NotFound, PermissionDenied};
        // Who may not use the socket needs that right, whatever the service does.
        let failed = self.service.as_ref().filter(|_| e.kind() != PermissionDenied);
        let message = match (&self.target, e.kind()) {
            _ if let Some(why) = failed.and_then(Service::failure) => why,
            // The distro's own daemon: nothing to start or join by hand.
            _ if self.bridged => format!(
                "{e}: the daemon in WSL doesn't answer; see `propel-engine vm status`, its log with `propel-engine vm shell -- journalctl -u propel.service`, or reinstall it with `propel-engine vm upgrade --force`"
            ),
            (Target::Unix(_), NotFound | ConnectionRefused) if cfg!(target_os = "macos") => {
                format!("{e}: no daemon is running there (`propel-engine setup` sets one up on this Mac)")
            }
            (Target::Unix(p), PermissionDenied) if cfg!(target_os = "macos") => {
                format!(
                    "{e}: {} is another user's: was Propel run with sudo?",
                    p.display()
                )
            }
            (Target::Unix(p), PermissionDenied) => format!(
                "{e}: {} belongs to root:propel; join the group (`sudo usermod -aG propel $USER`, then log in again) or use sudo",
                p.display()
            ),
            (Target::Unix(_), NotFound | ConnectionRefused) => {
                format!(
                    "{e}: no daemon is running; start it with `sudo systemctl start propel.socket` (installed by `sudo propel-engine setup`)"
                )
            }
            (Target::Tcp { .. }, _) => format!("{e}: is `propel-engine serve` running with --http there?"),
            _ => e.to_string(),
        };
        PropelError::DaemonUnreachable {
            host: self.target.to_string(),
            message,
        }
    }

    /// A connection whose reads and writes give up after `timeout`.
    fn connect_once(&self, timeout: Duration) -> std::io::Result<Box<dyn Stream>> {
        Ok(match &self.target {
            #[cfg(unix)]
            Target::Unix(p) => {
                let s = std::os::unix::net::UnixStream::connect(p)?;
                s.set_read_timeout(Some(timeout))?;
                s.set_write_timeout(Some(timeout))?;
                Box::new(s)
            }
            #[cfg(not(unix))]
            Target::Unix(p) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    format!(
                        "{}: this propel-engine reaches daemons over TCP only (`--host http://ADDR`)",
                        p.display()
                    ),
                ));
            }
            Target::Tcp { addr, .. } => {
                use std::net::ToSocketAddrs;
                let mut last = None;
                let mut conn = None;
                for a in addr.as_str().to_socket_addrs()? {
                    match std::net::TcpStream::connect_timeout(&a, CONNECT_TIMEOUT) {
                        Ok(s) => {
                            conn = Some(s);
                            break;
                        }
                        Err(e) => last = Some(e),
                    }
                }
                let s = conn.ok_or_else(|| {
                    last.unwrap_or_else(|| {
                        std::io::Error::new(std::io::ErrorKind::NotFound, format!("{addr}: no address"))
                    })
                })?;
                s.set_read_timeout(Some(timeout))?;
                s.set_write_timeout(Some(timeout))?;
                Box::new(s)
            }
        })
    }

    fn connect(&self, timeout: Duration) -> Result<Box<dyn Stream>> {
        match self.connect_once(timeout) {
            Ok(s) => Ok(s),
            Err(e) => {
                use std::io::ErrorKind::{ConnectionRefused, NotFound};
                if let (Some(session), Target::Unix(sock), NotFound | ConnectionRefused) =
                    (&self.autostart, &self.target, e.kind())
                {
                    self.start_session(session, sock)?;
                    return self.connect_once(timeout).map_err(|e| self.unreachable(&e));
                }
                Err(self.unreachable(&e))
            }
        }
    }

    /// No session daemons on Windows (the daemon runs in WSL2).
    #[cfg(not(unix))]
    fn start_session(&self, session: &Session, _sock: &Path) -> Result<()> {
        Err(PropelError::EnvUnsupported {
            message: format!("{} can't run a daemon on Windows", session.exe.display()),
            remedy: Some("propel-engine setup (the daemon runs in WSL2)".into()),
        })
    }

    /// No systemd socket: `propel-engine serve --session --idle-exit 10m` in the background (its
    /// log in the run dir), then wait for its socket. One command at a time: of several that find
    /// no daemon, the first starts it and the others use that one. It outlives the command: nothing of
    /// that one's place stays with it, neither its session nor its directory.
    #[cfg(unix)]
    fn start_session(&self, Session { exe, store }: &Session, sock: &Path) -> Result<()> {
        use std::os::unix::process::CommandExt;
        let dir = propel_core::fsx::parent_dir(sock);
        let _starting = start_lock(store, || crate::mac::set_up(store))?;
        let listens = || std::os::unix::net::UnixStream::connect(sock).is_ok();
        // One that is ending listens no more but still saves its worlds, for as long as systemd too would
        // give it; one that has only just been started doesn't listen yet.
        let t = std::time::Instant::now();
        loop {
            if listens() {
                return Ok(());
            }
            match store.try_claim()? {
                Ok(_free) => break,
                Err(h) if h.serves_elsewhere(sock) || t.elapsed() >= STOP_WAIT => return Err(h.in_use(None)),
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        let log_path = dir.join(SESSION_LOG);
        // What the one before it said last, should it have crashed.
        let _ = std::fs::rename(&log_path, dir.join(OLD_LOG));
        let log = std::fs::File::create(&log_path).map_err(|e| PropelError::io("create", &log_path, e))?;
        let err = log
            .try_clone()
            .map_err(|e| PropelError::io("open", &log_path, e))?;
        let mut cmd = std::process::Command::new(exe);
        cmd.args(["serve", "--session", "--idle-exit", SESSION_IDLE_EXIT])
            .args(SESSION_ARGS)
            .args(["--listen".to_owned(), format!("unix:{}", sock.display())])
            .env("PROPEL_HOME", &store.home)
            .env("PROPEL_RUN_DIR", &store.run)
            .current_dir("/")
            .stdin(std::process::Stdio::null())
            .stdout(log)
            .stderr(err);
        for k in NOT_FOR_SESSIONS {
            cmd.env_remove(k);
        }
        // SAFETY: setsid in the child before exec: the daemon outlives this command's session.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let mut child = cmd.spawn().map_err(|e| {
            PropelError::Internal(format!("starting `{} serve --session`: {e}", exe.display()))
        })?;
        let t = std::time::Instant::now();
        while t.elapsed() < AUTOSTART_WAIT {
            if listens() {
                return Ok(());
            }
            if let Ok(Some(st)) = child.try_wait() {
                return Err(PropelError::DaemonUnreachable {
                    host: self.target.to_string(),
                    message: format!(
                        "the session daemon exited ({st}) before it listened: {}",
                        last_error(&log_path)
                    ),
                });
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Err(PropelError::DaemonUnreachable {
            host: self.target.to_string(),
            message: format!(
                "the session daemon didn't listen within {} s; see {}",
                AUTOSTART_WAIT.as_secs(),
                log_path.display()
            ),
        })
    }

    /// Sends one request and reads the answer's head. A non-2xx answer is the daemon's error.
    pub fn send(
        &self,
        method: &str,
        path: &str,
        body: Body<'_>,
        accept: &str,
        extra: &[(&str, String)],
    ) -> Result<Response> {
        let r = self.send_raw(method, path, body, accept, extra)?;
        if r.ok() { Ok(r) } else { Err(r.error()) }
    }

    /// [`Client::send`] without turning a non-2xx answer into an error.
    pub fn send_raw(
        &self,
        method: &str,
        path: &str,
        body: Body<'_>,
        accept: &str,
        extra: &[(&str, String)],
    ) -> Result<Response> {
        let timeout = if accept == NDJSON {
            self.stream_idle
        } else {
            self.timeout
        };
        let mut s = self.connect(timeout)?;
        let host = self.target.to_string();
        let what = format!("{method} {path}");
        let io = |e: std::io::Error| {
            io_error(&host, &what, timeout, &e, || PropelError::DaemonUnreachable {
                host: host.clone(),
                message: match self.service.as_ref().and_then(Service::failure) {
                    Some(why) => why,
                    None => format!("{what}: {e}"),
                },
            })
        };
        let mut head = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nAccept: {accept}\r\nUser-Agent: propel-engine/{}\r\n",
            env!("CARGO_PKG_VERSION")
        );
        if let Target::Tcp { token: Some(t), .. } = &self.target {
            head.push_str(&format!("Authorization: Bearer {t}\r\n"));
        }
        for (k, v) in extra {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        match &body {
            Body::None => head.push_str("Content-Length: 0\r\n"),
            Body::Json(b) => head.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                b.len()
            )),
            Body::File(_, n) => head.push_str(&format!(
                "Content-Type: application/octet-stream\r\nContent-Length: {n}\r\n"
            )),
        }
        head.push_str("\r\n");
        s.write_all(head.as_bytes()).map_err(io)?;
        match body {
            Body::None => {}
            Body::Json(b) => s.write_all(&b).map_err(io)?,
            Body::File(p, _) => {
                let mut f = std::fs::File::open(p).map_err(|e| PropelError::io("read", p, e))?;
                std::io::copy(&mut f, &mut s).map_err(io)?;
            }
        }
        s.flush().map_err(io)?;
        let mut r = BufReader::new(s);
        let mut status_line = String::new();
        r.read_line(&mut status_line).map_err(io)?;
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .ok_or_else(|| PropelError::Internal(format!("not an HTTP answer: {:?}", status_line.trim())))?;
        let mut length = None;
        let mut chunked = false;
        let mut api = None;
        loop {
            let mut h = String::new();
            if r.read_line(&mut h).map_err(io)? == 0 {
                break;
            }
            let h = h.trim_end();
            if h.is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                let v = v.trim();
                match k.trim().to_ascii_lowercase().as_str() {
                    "content-length" => length = v.parse::<u64>().ok(),
                    "transfer-encoding" => chunked = v.eq_ignore_ascii_case("chunked"),
                    k if k == API_HEADER.to_ascii_lowercase() => api = Some(v.to_owned()),
                    _ => {}
                }
            }
        }
        if api.is_none() {
            return Err(PropelError::DaemonUnreachable {
                host: self.target.to_string(),
                message: format!(
                    "{method} {path}: the answer isn't from a Propel daemon (no {API_HEADER} header)"
                ),
            });
        }
        let reader: Box<dyn Read + Send> = if chunked {
            Box::new(Chunked {
                inner: r,
                left: 0,
                done: false,
            })
        } else if let Some(n) = length {
            Box::new(r.take(n))
        } else {
            Box::new(r)
        };
        Ok(Response {
            status,
            reader: BufReader::new(reader),
            host,
            timeout,
        })
    }

    /// A JSON request with a JSON answer.
    pub fn call<B: Serialize, T: DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        body: Option<&B>,
    ) -> Result<T> {
        let body = match body {
            Some(b) => Body::Json(serde_json::to_vec(b).map_err(PropelError::internal)?),
            None => Body::None,
        };
        self.send(method, path, body, "application/json", &[])?.json()
    }

    pub fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        self.call::<(), T>("GET", path, None)
    }

    /// A streaming request: each NDJSON line to `f`.
    pub fn stream<B: Serialize>(
        &self,
        method: &str,
        path: &str,
        body: Option<&B>,
        f: impl FnMut(&str) -> Result<bool>,
    ) -> Result<()> {
        let body = match body {
            Some(b) => Body::Json(serde_json::to_vec(b).map_err(PropelError::internal)?),
            None => Body::None,
        };
        self.send(method, path, body, NDJSON, &[])?.lines(f)
    }

    /// Whether the daemon has blob `sha256` (and renews its prune grace). A `HEAD` refusal has
    /// no body: a `409` is the store held past the wait (`kind: "store"`, as a body would say).
    pub fn has_blob(&self, sha256: &str) -> Result<bool> {
        let r = self.send_raw(
            "HEAD",
            &format!("/v1/blobs/sha256:{sha256}"),
            Body::None,
            "*/*",
            &[],
        )?;
        match r.status {
            200 => Ok(true),
            404 => Ok(false),
            409 => Err(PropelError::InUse {
                kind: "store".into(),
                id: "daemon".into(),
                dependents: vec![format!(
                    "{} (retry once it ends)",
                    propel_core::store::holders_of(propel_core::fsx::LockKind::Exclusive)
                )],
            }),
            _ => Err(r.error()),
        }
    }

    /// Uploads file `path` as blob `sha256`.
    pub fn put_blob(&self, sha256: &str, path: &Path, bytes: u64) -> Result<()> {
        self.send(
            "POST",
            "/v1/blobs",
            Body::File(path, bytes),
            "application/json",
            &[(SHA256_HEADER, sha256.to_owned())],
        )
        .map(drop)
    }
}

/// `/{segment}` with the argument percent-encoded (ids and names are plain, but a name with a
/// space or a slash must still reach the daemon as one segment).
pub fn seg(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests;
