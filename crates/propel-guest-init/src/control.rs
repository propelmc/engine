//! The control channel on vsock port 52, NDJSON v1 (spec §4.5). One connection serves many
//! requests in order; `logs.follow` turns the connection into a stream until the JVM is gone
//! and its log drained, or the host hangs up; `load_plugins` takes its files off it.

use crate::attach::Attach;
use crate::disk::{self, Disk};
use crate::flush;
use crate::java::Java;
use crate::load::EXIT_GRACE;
use crate::logstore::{LogStore, MAX_READ};
use crate::memory::Watch;
use crate::reaper::Reaper;
use crate::save::{LOOK_EVERY, Save, Step, Worlds};
use propel_proto::control::{
    ConsoleResult, ControlErrorCode as Code, Event, ExecResult, FLUSH_TIMEOUT, FlushResult,
    ForgetPlayerResult, GuestFrame, GuestMode, HOLD_TIMEOUT, HealthResult, HelloResult, HoldChunksResult,
    JavaState, LogsResult, MAX_LINE_BYTES, MdsSetResult, MemInfo, Op, PROTOCOL, PrepResult, RENEW_TIMEOUT,
    REPLY_BUDGET, RenewRandomResult, Reply, Request, ShutdownResult, encoded_len, forget_player_problem,
    is_player_name, truncate_encoded,
};
use propel_proto::guest::{FlushMechanism, GuestServer, LaunchConfig};
use propel_proto::line::{Line, read_line};
use propel_proto::plugins::{LOG_BYTES, LOG_LINES, LoadPluginsResult, NotLoaded, PluginFile};
use serde::Serialize;
use std::io::{self, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, TryLockError, mpsc};
use std::time::{Duration, Instant};

/// `exec` captures at most this much of each stream; the rest is dropped with a marker.
pub const EXEC_CAPTURE: usize = 256 << 10;
/// How long `exec` waits, once its command exited, for background processes that still hold its
/// output open. Their later output is dropped; they keep running.
pub const EXEC_DRAIN_GRACE: Duration = Duration::from_secs(1);
/// How often an idle `logs.follow` checks that the host is still there.
pub const FOLLOW_POLL: Duration = Duration::from_millis(250);
/// `prep`'s limit for `GC.run`.
pub const GC_TIMEOUT: Duration = propel_proto::control::PREP_GC_TIMEOUT;
/// How long a `load_plugins` waits for the one before it, whose answer may be just out.
const LOAD_TURN: Duration = Duration::from_millis(500);
/// How long a JVM that ended in a command may take to be seen as ended, once its connection is closed.
const DIED_OF_IT: Duration = Duration::from_millis(50);
const TRUNCATED: &str = "\n[propel: output truncated]\n";

/// Why an op failed, as its error reply carries it.
type Fail = (Code, String);

/// The server's name → UUID cache (a JSON array of `{name, uuid, expiresOn}`).
pub const USERCACHE: &str = "usercache.json";

/// Where Paper keeps a player's files under the level directory: `players/{data,stats,
/// advancements}/` as Paper 26.3 lays them out, the top-level `playerdata/`, `stats/` and
/// `advancements/` of older versions (both are tried, so either layout is cleaned).
fn player_files(level: &str, uuid: &str) -> Vec<String> {
    let mut files = Vec::new();
    for (data, stats, adv) in [
        ("players/data", "players/stats", "players/advancements"),
        ("playerdata", "stats", "advancements"),
    ] {
        files.extend([
            format!("{level}/{data}/{uuid}.dat"),
            format!("{level}/{data}/{uuid}.dat_old"),
            format!("{level}/{stats}/{uuid}.json"),
            format!("{level}/{adv}/{uuid}.json"),
        ]);
    }
    files
}

/// Drops `uuid`'s and `name`'s (any case) entries from the usercache at `path`; whether any went.
/// A missing cache is empty; one that isn't a JSON array is left alone and reported.
fn forget_cached(path: &std::path::Path, uuid: &str, name: &str) -> Result<bool, Fail> {
    let text = match std::fs::read(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err((Code::Internal, format!("read {USERCACHE}: {e}"))),
    };
    let entries: Vec<serde_json::Value> = serde_json::from_slice(&text)
        .map_err(|e| (Code::Internal, format!("{USERCACHE} is not a JSON array: {e}")))?;
    let field = |v: &serde_json::Value, k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_owned);
    let kept: Vec<&serde_json::Value> = entries
        .iter()
        .filter(|v| {
            !(field(v, "uuid").is_some_and(|u| u.eq_ignore_ascii_case(uuid))
                || field(v, "name").is_some_and(|n| n.eq_ignore_ascii_case(name)))
        })
        .collect();
    if kept.len() == entries.len() {
        return Ok(false);
    }
    let body = serde_json::to_vec(&kept).expect("JSON values always serialise");
    let tmp = path.with_extension("json.propel-tmp");
    let io = |e: io::Error| (Code::Internal, format!("write {USERCACHE}: {e}"));
    std::fs::write(&tmp, body).map_err(io)?;
    std::fs::rename(&tmp, path).map_err(io)?;
    Ok(true)
}

/// Files the ops read or write, injectable for tests.
#[derive(Debug, Clone)]
pub struct Paths {
    pub meminfo: PathBuf,
    pub ov_upper: PathBuf,
    pub drop_caches: PathBuf,
    pub compact_memory: PathBuf,
    /// The smallest free block the kernel reports to the host, as a power of two of its pages.
    pub reporting_order: PathBuf,
    pub attach: Attach,
    /// Paper's working directory (`forget_player` acts inside it).
    pub server_dir: PathBuf,
    /// Where the renew agent in the JVM listens.
    pub renew_socket: PathBuf,
    /// Where the load agent does.
    pub load_socket: PathBuf,
}

impl Default for Paths {
    fn default() -> Self {
        Self {
            meminfo: "/proc/meminfo".into(),
            ov_upper: crate::mounts::OV_UPPER.into(),
            drop_caches: "/proc/sys/vm/drop_caches".into(),
            compact_memory: "/proc/sys/vm/compact_memory".into(),
            reporting_order: "/sys/module/page_reporting/parameters/page_reporting_order".into(),
            attach: Attach::default(),
            server_dir: propel_proto::guest::SERVER_DIR.into(),
            renew_socket: propel_proto::guest::RENEW_SOCKET.into(),
            load_socket: propel_proto::guest::LOAD_SOCKET.into(),
        }
    }
}

/// `shutdown`'s handshake with PID 1's main loop: init must not power off before the reply has
/// been written.
#[derive(Debug, Default)]
pub struct Shutdown {
    requested: AtomicBool,
    replied: Mutex<bool>,
    cond: Condvar,
}

impl Shutdown {
    pub fn request(&self) {
        self.requested.store(true, Ordering::SeqCst);
    }

    pub fn is_requested(&self) -> bool {
        self.requested.load(Ordering::SeqCst)
    }

    pub fn mark_replied(&self) {
        *self.replied.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.cond.notify_all();
    }

    /// Waits until the shutdown reply went out (or `timeout`).
    pub fn wait_replied(&self, timeout: Duration) -> bool {
        let g = self.replied.lock().unwrap_or_else(|e| e.into_inner());
        let (g, _) = self
            .cond
            .wait_timeout_while(g, timeout, |r| !*r)
            .unwrap_or_else(|e| e.into_inner());
        *g
    }
}

/// Everything the ops act on.
#[derive(Debug)]
pub struct Guest {
    pub mode: GuestMode,
    /// `None` when `launch.json` was missing or invalid (the JVM never starts).
    pub launch: Option<LaunchConfig>,
    pub logs: Arc<LogStore>,
    pub java: Arc<Java>,
    pub reaper: &'static Reaper,
    pub started: Instant,
    pub paths: Paths,
    pub shutdown: Arc<Shutdown>,
    /// The metadata service's state: `mds_set` writes it, the HTTP server reads it.
    pub mds: Arc<crate::mds::Mds>,
    /// Over once the server is up: `prep` and `renew_random` come before a snapshot, `mds_set` before use. A
    /// `load_plugins` in a build begins it again.
    pub watch: Arc<Watch>,
    /// Held while plugins are loaded, until the reply is out: one request at a time.
    pub loading: Mutex<()>,
    /// The volume's, in durable mode.
    pub disk: Arc<Disk>,
    /// A save that was given up, and that the server may still be at.
    pub given_up: Mutex<Option<GivenUp>>,
}

/// A save whose time was up before the server answered `list`.
#[derive(Debug)]
pub struct GivenUp {
    /// When it was asked for.
    since: Instant,
    /// Up to where the log has no answer.
    at: u64,
}

/// For how long no other save is asked for behind one that was given up. After that the server may have answered in
/// a way that nobody understands, and one that is sound must not be refused for good.
const GIVEN_UP_FOR: Duration = Duration::from_secs(120);

/// `MemTotal`/`MemFree`/`MemAvailable` in bytes.
pub fn parse_meminfo(text: &str) -> MemInfo {
    let mut m = MemInfo {
        total: 0,
        free: 0,
        available: 0,
    };
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let (Some(k), Some(v)) = (it.next(), it.next()) else {
            continue;
        };
        let Ok(kib) = v.parse::<u64>() else { continue };
        let bytes = kib * 1024;
        match k {
            "MemTotal:" => m.total = bytes,
            "MemFree:" => m.free = bytes,
            "MemAvailable:" => m.available = bytes,
            _ => {}
        }
    }
    m
}

/// Bytes of regular files under `dir` (the overlay upper layer: what runtime writes cost in RAM).
pub fn tree_bytes(dir: &std::path::Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
    rd.flatten()
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => tree_bytes(&e.path()),
            Ok(t) if t.is_file() => e.metadata().map_or(0, |m| m.len()),
            _ => 0,
        })
        .sum()
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Collects up to `EXEC_CAPTURE + 1` bytes of `r` (then keeps draining it, so the writer never
/// blocks on a full pipe) and signals `done` at EOF.
fn capture(r: Option<impl Read + Send + 'static>, done: mpsc::Sender<()>) -> io::Result<Arc<Mutex<Vec<u8>>>> {
    let buf = Arc::new(Mutex::new(Vec::new()));
    let into = buf.clone();
    std::thread::Builder::new()
        .name("exec-capture".into())
        .spawn(move || {
            if let Some(mut r) = r {
                let mut chunk = [0u8; 8 << 10];
                loop {
                    match r.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            let mut g = lock(&into);
                            let room = (EXEC_CAPTURE + 1).saturating_sub(g.len());
                            g.extend_from_slice(&chunk[..n.min(room)]);
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
            }
            let _ = done.send(());
        })?;
    Ok(buf)
}

/// A captured stream as reply text: at most [`EXEC_CAPTURE`] raw bytes, and at most `budget`
/// bytes once JSON-encoded, with a marker when anything was cut.
fn captured_text(buf: &Mutex<Vec<u8>>, budget: usize) -> String {
    let raw = lock(buf);
    let mut s = String::from_utf8_lossy(&raw[..raw.len().min(EXEC_CAPTURE)]).into_owned();
    let mut cut = raw.len() > EXEC_CAPTURE;
    drop(raw);
    cut |= truncate_encoded(&mut s, budget - encoded_len(TRUNCATED));
    if cut {
        s.push_str(TRUNCATED);
    }
    s
}

/// Runs `argv` in its own process group to completion (or `timeout`, which kills the whole
/// group), capturing both streams.
pub fn run_captured(reaper: &'static Reaper, argv: &[String], timeout: Duration) -> Result<ExecResult, Fail> {
    let (prog, args) = argv
        .split_first()
        .ok_or((Code::BadRequest, "empty argv".to_owned()))?;
    let mut cmd = Command::new(prog);
    let cwd = propel_proto::guest::SERVER_DIR;
    cmd.args(args)
        .current_dir(if std::path::Path::new(cwd).is_dir() {
            cwd
        } else {
            "/"
        })
        .env_clear()
        .envs(crate::java::ENV.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = reaper
        .spawn(&mut cmd)
        .map_err(|e| (Code::BadRequest, format!("spawn {prog}: {e}")))?;
    let pid = child.id() as i32;
    let kill_group = || {
        // SAFETY: signals the command's own process group (`process_group(0)` above).
        unsafe { libc::kill(-pid, libc::SIGKILL) };
        let _ = reaper.wait(pid, Duration::from_secs(5));
        reaper.forget(pid);
    };
    let (tx, rx) = mpsc::channel();
    let streams =
        capture(child.stdout.take(), tx.clone()).and_then(|o| Ok((o, capture(child.stderr.take(), tx)?)));
    let (out, errs) = match streams {
        Ok(s) => s,
        Err(e) => {
            kill_group();
            return Err((Code::Internal, format!("exec capture thread: {e}")));
        }
    };
    let Some(status) = reaper.wait(pid, timeout) else {
        kill_group();
        return Err((
            Code::Timeout,
            format!("{prog} still running after {} ms; killed", timeout.as_millis()),
        ));
    };
    reaper.forget(pid);
    let grace = Instant::now() + EXEC_DRAIN_GRACE;
    for _ in 0..2 {
        if rx
            .recv_timeout(grace.saturating_duration_since(Instant::now()))
            .is_err()
        {
            break;
        }
    }
    Ok(ExecResult {
        status,
        stdout: captured_text(&out, REPLY_BUDGET / 2),
        stderr: captured_text(&errs, REPLY_BUDGET / 2),
    })
}

fn send(w: &mut UnixStream, frame: &str) -> io::Result<()> {
    w.write_all(frame.as_bytes())?;
    w.flush()
}

fn reply<T: Serialize>(id: u64, r: Result<T, Fail>) -> Reply {
    match r {
        Ok(v) => Reply::ok(id, &v),
        Err((code, m)) => Reply::err(id, code, m),
    }
}

impl Guest {
    fn java_running(&self) -> Result<i32, Fail> {
        self.java.running_pid().ok_or_else(|| {
            (
                Code::JavaNotRunning,
                format!("the server JVM is {:?}", self.java.status().state),
            )
        })
    }

    fn console_write(&self, line: &str) -> Result<(), Fail> {
        self.java.console(line).map_err(|e| {
            let code = if e.kind() == io::ErrorKind::TimedOut {
                Code::Timeout
            } else {
                Code::JavaNotRunning
            };
            (code, format!("console write failed: {e}"))
        })
    }

    fn hello(&self, protocol: u32) -> Result<HelloResult, Fail> {
        if protocol != PROTOCOL {
            return Err((
                Code::ProtocolMismatch,
                format!("guest speaks protocol {PROTOCOL}, host sent {protocol}"),
            ));
        }
        Ok(HelloResult {
            protocol: PROTOCOL,
            init_version: env!("CARGO_PKG_VERSION").into(),
            mode: self.mode,
            java: self.java.status(),
        })
    }

    fn health(&self) -> HealthResult {
        let refusal = || self.disk.refusal().or_else(|| self.still_saving());
        let unsaveable = (self.mode == GuestMode::Durable).then(refusal);
        let mem = std::fs::read_to_string(&self.paths.meminfo).unwrap_or_default();
        HealthResult {
            uptime_ms: self.started.elapsed().as_millis() as u64,
            java: self.java.status(),
            mem: parse_meminfo(&mem),
            ov_upper_bytes: tree_bytes(&self.paths.ov_upper),
            unsaveable: unsaveable.flatten(),
        }
    }

    /// Why no other save is asked for now: the server hasn't answered since the last one. Two slow saves are one after
    /// the other in the same tick, and Paper's watchdog ends a server whose tick takes 60 s.
    fn still_saving(&self) -> Option<String> {
        let mut given_up = self.given_up.lock().unwrap_or_else(|e| e.into_inner());
        let it = given_up.as_mut()?;
        while let Ok((lines, next)) = self.logs.read(it.at, MAX_READ)
            && !lines.is_empty()
        {
            if lines.iter().any(|l| flush::listed(&l.text)) {
                *given_up = None;
                return None;
            }
            it.at = next;
        }
        let ago = it.since.elapsed();
        (ago < GIVEN_UP_FOR && !self.logs.is_closed()).then(|| {
            format!(
                "the server was asked to save it {} ago and hasn't answered since: it hangs, or is still saving. Try \
                 again once it answers",
                disk::span(ago)
            )
        })
    }

    fn console(&self, line: &str) -> Result<ConsoleResult, Fail> {
        if line.chars().any(char::is_control) {
            return Err((
                Code::BadRequest,
                "a console line must not contain control characters".into(),
            ));
        }
        self.java_running()?;
        let log_offset = self.logs.end();
        self.console_write(line)?;
        Ok(ConsoleResult { log_offset })
    }

    fn logs(&self, from: u64, max_bytes: u64) -> Result<LogsResult, Fail> {
        let (lines, next) = self
            .logs
            .read(from, max_bytes)
            .map_err(|e| (Code::Internal, format!("read log: {e}")))?;
        Ok(LogsResult { lines, next })
    }

    fn renew_random(&self) -> Result<RenewRandomResult, Fail> {
        self.java_running()?;
        crate::renew::renew(&self.paths.renew_socket, RENEW_TIMEOUT).map_err(|e| (Code::Internal, e))
    }

    fn hold_chunks(&self, player: &str, radius: u32) -> Result<HoldChunksResult, Fail> {
        // It is a word in the line that the agent gets.
        if !is_player_name(player) {
            return Err((
                Code::BadRequest,
                format!("hold_chunks: {player:?} is not a player name"),
            ));
        }
        self.java_running()?;
        crate::renew::hold(&self.paths.renew_socket, player, radius, HOLD_TIMEOUT)
            .map_err(|e| (Code::Internal, e))
    }

    fn prep(&self, gc: bool, drop_caches: bool, tidy: bool) -> Result<PrepResult, Fail> {
        let mut res = PrepResult { gc_ms: 0, drop_ms: 0 };
        if gc {
            let pid = self.java_running()?;
            // A rehearsal: each restore waits for this one, and its first run loads classes.
            if let Err((_, e)) = self.renew_random() {
                let _ = writeln!(io::stderr(), "propel-guest-init: prep: renew_random: {e}");
            }
            let t = Instant::now();
            // What the collection gave back, then goes back from the C library to the kernel.
            let trim = tidy.then_some("System.trim_native_heap");
            for command in ["GC.run"].into_iter().chain(trim) {
                let left = GC_TIMEOUT.saturating_sub(t.elapsed());
                let ran = self.paths.attach.run(pid, command, left);
                // The JVM may say that all went well before it does it, and die of it.
                let grace = if ran.is_ok() { DIED_OF_IT } else { EXIT_GRACE };
                if let Some(code) = self.java.wait_exit(grace) {
                    let e = ran.err().unwrap_or_else(|| format!("in {command}"));
                    return Err((Code::JavaNotRunning, format!("the JVM exited with {code}: {e}")));
                }
                ran.map_err(|e| (Code::Internal, e))?;
            }
            res.gc_ms = t.elapsed().as_millis() as u64;
        }
        if drop_caches {
            let t = Instant::now();
            // SAFETY: sync has no preconditions.
            unsafe { libc::sync() };
            std::fs::write(&self.paths.drop_caches, "3\n")
                .map_err(|e| (Code::Internal, format!("drop_caches: {e}")))?;
            if tidy {
                self.tidy();
            }
            res.drop_ms = t.elapsed().as_millis() as u64;
        }
        Ok(res)
    }

    /// Free memory in one place, and reported in blocks of 64 KiB (unasked, of 4 MiB: hardly any stays
    /// that large once a server has run for a while). A kernel without either does without.
    fn tidy(&self) {
        for (path, value) in [
            (&self.paths.reporting_order, "4\n"),
            (&self.paths.compact_memory, "1\n"),
        ] {
            if let Err(e) = std::fs::write(path, value) {
                let _ = writeln!(io::stderr(), "propel-guest-init: prep: {}: {e}", path.display());
            }
        }
    }

    fn shutdown(&self, timeout_ms: u64) -> Result<ShutdownResult, Fail> {
        let status = self.java.status();
        if status.state == JavaState::Exited {
            self.shutdown.request();
            return Ok(ShutdownResult {
                exit_code: status.exit_code.unwrap_or(-1),
            });
        }
        self.java_running()?;
        self.shutdown.request();
        let stop = self.server().stop_command();
        self.console_write(stop)?;
        let exit_code = self
            .java
            .wait_exit(Duration::from_millis(timeout_ms))
            .ok_or_else(|| {
                (
                    Code::Timeout,
                    format!("the JVM did not exit within {timeout_ms} ms of `{stop}`"),
                )
            })?;
        Ok(ShutdownResult { exit_code })
    }

    fn exec(&self, argv: &[String], timeout_ms: u64) -> Result<ExecResult, Fail> {
        if !self.launch.as_ref().is_some_and(|l| l.debug_exec) {
            return Err((
                Code::ExecDisabled,
                "this image was built with debug_exec = false".into(),
            ));
        }
        run_captured(self.reaper, argv, Duration::from_millis(timeout_ms))
    }

    /// Removes a player's files and `usercache.json` entries (see [`Op::ForgetPlayer`]); a file
    /// that isn't there is fine. The cache is rewritten through a temp file and a rename, so
    /// Paper never reads half of it.
    fn forget_player(&self, level: &str, uuid: &str, name: &str) -> Result<ForgetPlayerResult, Fail> {
        if let Some(p) = forget_player_problem(level, uuid, name) {
            return Err((Code::BadRequest, format!("forget_player: {p}")));
        }
        let dir = &self.paths.server_dir;
        let mut removed = Vec::new();
        for rel in player_files(level, uuid) {
            match std::fs::remove_file(dir.join(&rel)) {
                Ok(()) => removed.push(rel),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err((Code::Internal, format!("remove {rel}: {e}"))),
            }
        }
        if forget_cached(&dir.join(USERCACHE), uuid, name)? {
            removed.push(USERCACHE.into());
        }
        Ok(ForgetPlayerResult { removed })
    }

    /// The server software this guest runs (Paper without a launch config).
    fn server(&self) -> GuestServer {
        self.launch.as_ref().map(|l| l.server).unwrap_or_default()
    }

    /// Durable mode's `flush`: the server's save on the console — `propel:flush <nonce>` for
    /// the plugin, `save-all flush` on Fabric and where the plugin doesn't answer — a wait (bounded by
    /// `timeout_ms`, 0 = [`FLUSH_TIMEOUT`]) for what shows that it is done ([`crate::save`]), then `syncfs(2)`
    /// of the volume. `flush_failed` too if the volume didn't take all of it, whatever the server says
    /// ([`crate::disk`]). A server with no live save (Folia, Velocity) is `unsupported`.
    ///
    /// A save that fails (a frozen or dead JVM, no acknowledgement, the plugin's error) still
    /// `syncfs`es the volume before it answers: the host kills the VM next (`kill --force`), and
    /// what the server already wrote — `server.properties`, rewritten by every start — would
    /// otherwise be lost with the guest's page cache, a truncated file left on the disk.
    fn flush(&self, timeout_ms: u64) -> Result<FlushResult, Fail> {
        let mechanism = self.flush_mechanism()?;
        let saved = self.save(mechanism, timeout_ms);
        let s = Instant::now();
        let synced = self.disk.sync();
        let sync_ms = s.elapsed().as_millis() as u64;
        self.disk.look();
        match (saved, self.disk.lost().or(synced.err())) {
            (Ok(r), None) => Ok(FlushResult { sync_ms, ..r }),
            (Ok(_), Some(why)) => Err((Code::FlushFailed, why)),
            (Err((Code::FlushFailed, e)), None) => {
                let when = match self.still_saving() {
                    Some(_) => "Try again once it answers",
                    None => "Trying again may help",
                };
                Err((Code::FlushFailed, format!("{e}. {when}")))
            }
            (Err(f), None) => Err(f),
            (Err((code, e)), Some(why)) => Err((code, format!("{why}; and {e}"))),
        }
    }

    /// How this guest's server saves, if it is in durable mode and has a live save at all.
    fn flush_mechanism(&self) -> Result<FlushMechanism, Fail> {
        if self.mode != GuestMode::Durable {
            return Err((
                Code::Unsupported,
                format!(
                    "flush needs a durable volume; this guest is in {:?} mode",
                    self.mode
                ),
            ));
        }
        self.server().flush().ok_or_else(|| {
            (
                Code::Unsupported,
                format!("{:?} has no live world save to flush with", self.server()),
            )
        })
    }

    /// [`Guest::flush`] past its mechanism: the save and its acknowledgement (the caller syncs, and asks
    /// what the volume lost).
    fn save(&self, mechanism: FlushMechanism, timeout_ms: u64) -> Result<FlushResult, Fail> {
        self.java_running()?;
        let timeout = match timeout_ms {
            0 => FLUSH_TIMEOUT,
            ms => Duration::from_millis(ms),
        };
        let t = Instant::now();
        let mut at = self.logs.end();
        let (mut save, lines) = Save::begin(mechanism == FlushMechanism::Plugin, timeout);
        lines.iter().try_for_each(|l| self.console_write(l))?;
        loop {
            self.disk.look();
            let (lines, next) = self
                .logs
                .read(at, MAX_READ)
                .map_err(|e| (Code::Internal, format!("read log: {e}")))?;
            let mut steps = Vec::new();
            for l in &lines {
                steps.extend(save.logged(&l.text, t.elapsed()));
                if steps.last().is_some_and(Step::is_last) {
                    break;
                }
            }
            if !steps.last().is_some_and(Step::is_last) {
                let worlds = save.needs_worlds(t.elapsed());
                let worlds = worlds.then(|| Worlds::of(&self.paths.server_dir));
                steps.extend(save.look(worlds, t.elapsed()));
            }
            for step in steps {
                match step {
                    Step::Say(line) => self.console_write(&line)?,
                    Step::Failed(why) => {
                        let given_up = save.is_unanswered().then_some(GivenUp { since: t, at: next });
                        *self.given_up.lock().unwrap_or_else(|e| e.into_inner()) = given_up;
                        return Err((Code::FlushFailed, why));
                    }
                    Step::Saved(s) => {
                        return Ok(FlushResult {
                            flush_ms: s.at.as_millis() as u64,
                            sync_ms: 0, // the caller's syncfs
                            mechanism: s.mechanism.into(),
                            instead: s.instead,
                        });
                    }
                }
            }
            at = next;
            if lines.is_empty() {
                if self.logs.is_closed() {
                    return Err((Code::JavaNotRunning, "the JVM exited during the flush".into()));
                }
                self.logs.wait_beyond(at, save.wait(t.elapsed()).min(LOOK_EVERY));
            }
        }
    }

    /// `r`, of the last thing a server that starts is asked for.
    fn up<T, E>(&self, r: Result<T, E>) -> Result<T, E> {
        if r.is_ok() && self.watch.end() {
            let _ = writeln!(io::stderr(), "propel-guest-init: {}", propel_proto::guest::IS_UP);
        }
        r
    }

    /// Answers one non-streaming request.
    pub fn answer(&self, req: &Request) -> Reply {
        let id = req.id;
        match &req.op {
            Op::Hello { protocol } => reply(id, self.hello(*protocol)),
            Op::Health => Reply::ok(id, &self.health()),
            Op::Console { line } => reply(id, self.console(line)),
            Op::Logs { from, max_bytes } => reply(id, self.logs(*from, *max_bytes)),
            Op::Prep {
                gc,
                drop_caches,
                tidy,
            } => reply(id, self.up(self.prep(*gc, *drop_caches, *tidy))),
            Op::Shutdown { timeout_ms } => reply(id, self.shutdown(*timeout_ms)),
            Op::Exec { argv, timeout_ms } => reply(id, self.exec(argv, *timeout_ms)),
            Op::ForgetPlayer { level, uuid, name } => reply(id, self.forget_player(level, uuid, name)),
            Op::Flush { timeout_ms } => reply(id, self.flush(*timeout_ms)),
            Op::MdsSet {
                version,
                instance,
                metadata,
            } => reply(
                id,
                self.up(self.mds.set(*version, instance.clone(), metadata.clone()))
                    .map(|version| MdsSetResult { version })
                    .map_err(|e| (Code::BadRequest, format!("mds_set: {e}"))),
            ),
            Op::RenewRandom => reply(id, self.up(self.renew_random())),
            Op::HoldChunks { player, radius } => reply(id, self.hold_chunks(player, *radius)),
            Op::LogsFollow { .. } | Op::LoadPlugins { .. } => {
                Reply::err(id, Code::Internal, format!("{} is a stream", req.op.name()))
            }
        }
    }

    /// Streams log lines from `from` until the JVM is gone and the log drained (`end`), or the
    /// host goes away (`Ok` either way; an I/O error ends the stream silently).
    fn follow(&self, id: u64, from: u64, w: &mut UnixStream) -> io::Result<()> {
        let mut at = from;
        let mut batch = String::new();
        loop {
            let (lines, next) = self.logs.read(at, MAX_READ)?;
            batch.clear();
            let nexts: Vec<u64> = lines.iter().skip(1).map(|l| l.offset).chain([next]).collect();
            for (l, line_next) in lines.into_iter().zip(nexts) {
                let event = Event::Log {
                    offset: l.offset,
                    next: line_next,
                    text: l.text,
                };
                batch.push_str(&GuestFrame::Event { id, event }.encode());
            }
            let drained = next == at;
            at = next;
            if drained && self.logs.is_closed() {
                batch.push_str(
                    &GuestFrame::Event {
                        id,
                        event: Event::End,
                    }
                    .encode(),
                );
                w.write_all(batch.as_bytes())?;
                return w.flush();
            }
            if !batch.is_empty() {
                w.write_all(batch.as_bytes())?;
                w.flush()?;
            }
            if drained && !self.logs.wait_beyond(at, FOLLOW_POLL) && peer_closed(w) {
                return Ok(());
            }
        }
    }

    /// `load_plugins` ([`crate::load`]): `send`, the files, and the reply when the server has them,
    /// after what it logged if they failed in it. `Err` when the host has gone.
    fn load_plugins(
        &self,
        id: u64,
        files: &[PluginFile],
        timeout: Duration,
        in_a_build: bool,
        r: &mut impl Read,
        w: &mut UnixStream,
    ) -> io::Result<()> {
        let ready = || {
            if !self.server().loads_plugins_late() {
                let what = format!("a running {:?} server can't load plugins", self.server());
                return Err((Code::Unsupported, what));
            }
            self.java_running()?;
            let one = self
                .turn_to_load()
                .ok_or_else(|| (Code::Internal, "the server is loading other plugins".to_owned()))?;
            crate::load::check(&self.paths.server_dir, files)?;
            Ok((one, crate::load::Staging::new(&self.paths.server_dir)?))
        };
        let (_until_answered, staging) = match ready() {
            Ok(r) => r,
            Err(e) => return send(w, &reply(id, Err::<(), _>(e)).encode()),
        };
        let log_offset = self.logs.end();
        let event = Event::Send { log_offset };
        send(w, &GuestFrame::Event { id, event }.encode())?;
        if in_a_build {
            self.watch.again(&self.logs);
        }
        let result = staging.receive(r, files)?.and_then(|()| {
            crate::load::load(&self.paths.load_socket, staging.dir(), timeout, |wait| {
                self.java.wait_exit(wait)
            })
        });
        drop(staging);
        if let Ok(LoadPluginsResult::NotLoaded(NotLoaded { changed: true, .. })) = result {
            self.send_last_words(id, log_offset, w)?;
        }
        send(w, &reply(id, result).encode())
    }

    /// The right to load plugins. The request before this one has it until its answer is out, so whoever asks on
    /// that answer may be here a moment before it is free.
    fn turn_to_load(&self) -> Option<MutexGuard<'_, ()>> {
        let until = Instant::now() + LOAD_TURN;
        loop {
            match self.loading.try_lock() {
                Ok(turn) => return Some(turn),
                Err(_) if Instant::now() >= until => return None,
                Err(_) => std::thread::sleep(Duration::from_millis(2)),
            }
        }
    }

    /// The last of what the server logged from `since` on, as events of request `id`.
    fn send_last_words(&self, id: u64, since: u64, w: &mut UnixStream) -> io::Result<()> {
        if self.java.status().state == JavaState::Exited {
            self.logs.wait_closed();
        } else {
            // What it has just logged may still be on its way through the pipe.
            for _ in 0..10 {
                if !self.logs.wait_beyond(self.logs.end(), Duration::from_millis(50)) {
                    break;
                }
            }
        }
        let mut lines = self.logs.last(LOG_LINES, since, LOG_BYTES).into_iter().peekable();
        while let Some(l) = lines.next() {
            let event = Event::Log {
                offset: l.offset,
                next: lines.peek().map_or_else(|| self.logs.end(), |n| n.offset),
                text: l.text,
            };
            w.write_all(GuestFrame::Event { id, event }.encode().as_bytes())?;
        }
        Ok(())
    }

    /// Waits until a load that is under way has been answered, at most `timeout`; whether there was
    /// one.
    pub fn wait_loaded(&self, timeout: Duration) -> bool {
        let until = Instant::now() + timeout;
        let under_way = || matches!(self.loading.try_lock(), Err(TryLockError::WouldBlock));
        let was = under_way();
        while under_way() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        was
    }

    /// Serves one connection until the host closes it.
    pub fn serve(&self, stream: UnixStream) -> io::Result<()> {
        let mut w = stream.try_clone()?;
        let mut r = BufReader::new(stream);
        let mut line = Vec::new();
        loop {
            line.clear();
            match read_line(&mut r, MAX_LINE_BYTES, &mut line)? {
                Line::Complete => {}
                Line::Eof => return Ok(()),
                Line::TooLong => {
                    let e = Reply::err(
                        0,
                        Code::BadRequest,
                        format!("frame exceeds {MAX_LINE_BYTES} bytes"),
                    );
                    w.write_all(e.encode().as_bytes())?;
                    return w.flush();
                }
            }
            let req = match Request::decode(&String::from_utf8_lossy(&line)) {
                Ok(r) => r,
                Err(e) => {
                    w.write_all(e.to_reply().encode().as_bytes())?;
                    w.flush()?;
                    continue;
                }
            };
            match &req.op {
                Op::LogsFollow { from } => {
                    self.follow(req.id, *from, &mut w)?;
                    continue;
                }
                Op::LoadPlugins {
                    files,
                    timeout_ms,
                    in_a_build,
                } => {
                    let timeout = Duration::from_millis(*timeout_ms);
                    self.load_plugins(req.id, files, timeout, *in_a_build, &mut r, &mut w)?;
                    continue;
                }
                _ => {}
            }
            let shutdown = matches!(req.op, Op::Shutdown { .. });
            let reply = self.answer(&req);
            let ok = matches!(reply, Reply::Ok { .. });
            send(&mut w, &reply.encode())?;
            if shutdown && ok {
                self.shutdown.mark_replied();
            }
        }
    }
}

/// Whether the peer has closed its end: a non-blocking peek that reads EOF (or fails).
fn peer_closed(s: &UnixStream) -> bool {
    use std::os::fd::AsRawFd;
    let mut b = [0u8; 1];
    // SAFETY: peeks at most one byte into `b` on our own socket.
    let n = unsafe {
        libc::recv(
            s.as_raw_fd(),
            b.as_mut_ptr().cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    n == 0 || (n < 0 && io::Error::last_os_error().kind() != io::ErrorKind::WouldBlock)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::{Left, ROOM};
    use crate::java::tests::FAKE_SERVER;
    use crate::save::QUIET;
    use crate::testkit::{fake_java, jvm, wait_for_line};
    use propel_proto::control::ControlError;
    use std::fs::File;
    use std::io::BufRead;

    struct Fixture {
        _dir: tempfile::TempDir,
        guest: Arc<Guest>,
        dir: PathBuf,
    }

    fn fixture(debug_exec: bool, start_java: bool) -> Fixture {
        let (d, logs, java) = fake_java();
        let dir = d.path().to_path_buf();
        let java = Arc::new(java);
        if start_java {
            let argv: Vec<String> = ["sh", "-c", FAKE_SERVER].map(String::from).to_vec();
            java.start(&argv, &dir, logs.clone()).unwrap();
            wait_for_line(&logs, "Done (");
        }
        std::fs::write(
            dir.join("meminfo"),
            "MemTotal:        2014764 kB\nMemFree:         1200000 kB\nMemAvailable:    1500000 kB\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("upper/plugins")).unwrap();
        std::fs::write(dir.join("upper/plugins/a"), [0u8; 100]).unwrap();
        std::fs::write(dir.join("upper/b"), [0u8; 23]).unwrap();
        let guest = crate::testkit::guest(&dir, logs, java, debug_exec);
        Fixture {
            _dir: d,
            guest: Arc::new(guest),
            dir,
        }
    }

    /// A host-side connection to `serve`.
    struct Host {
        w: UnixStream,
        r: BufReader<UnixStream>,
        /// What came with the last reply to `load_plugins`.
        log: Vec<String>,
        _t: std::thread::JoinHandle<io::Result<()>>,
    }

    impl Host {
        fn connect(g: &Arc<Guest>) -> Host {
            let (h, gs) = UnixStream::pair().unwrap();
            let g = g.clone();
            let t = std::thread::spawn(move || g.serve(gs));
            Host {
                r: BufReader::new(h.try_clone().unwrap()),
                w: h,
                log: Vec::new(),
                _t: t,
            }
        }
        fn send(&mut self, line: &str) {
            self.w.write_all(line.as_bytes()).unwrap();
            self.w.write_all(b"\n").unwrap();
        }
        fn frame(&mut self) -> GuestFrame {
            let mut l = String::new();
            self.r.read_line(&mut l).unwrap();
            GuestFrame::decode(&l).unwrap_or_else(|e| panic!("{l:?}: {e}"))
        }
        fn call(&mut self, op: Op) -> Reply {
            self.send(Request { id: 9, op }.encode().trim_end());
            match self.frame() {
                GuestFrame::Reply(r) => {
                    assert_eq!(r.id(), 9);
                    r
                }
                f => panic!("{f:?}"),
            }
        }
        fn ok<T: serde::de::DeserializeOwned>(&mut self, op: Op) -> T {
            self.call(op).into_result().unwrap()
        }
        fn fail(&mut self, op: Op) -> ControlError {
            self.call(op).into_result::<serde_json::Value>().unwrap_err()
        }
    }

    #[test]
    fn hello_and_health_report_the_guest() {
        let f = fixture(true, true);
        let mut h = Host::connect(&f.guest);
        let hello: HelloResult = h.ok(Op::Hello { protocol: 1 });
        assert_eq!(hello.protocol, 1);
        assert_eq!(hello.mode, GuestMode::Run);
        assert_eq!(hello.init_version, env!("CARGO_PKG_VERSION"));
        assert_eq!(hello.java.state, JavaState::Running);
        assert_eq!(h.fail(Op::Hello { protocol: 2 }).code, Code::ProtocolMismatch);
        let health: HealthResult = h.ok(Op::Health);
        assert_eq!(
            health.mem,
            MemInfo {
                total: 2014764 * 1024,
                free: 1200000 * 1024,
                available: 1500000 * 1024
            }
        );
        assert_eq!(health.ov_upper_bytes, 123);
        assert_eq!(health.java.state, JavaState::Running);
    }

    #[test]
    fn mds_set_stores_the_state_and_refuses_oversized_metadata() {
        use propel_proto::mds::{MAX_METADATA_BYTES, MdsInstance};
        let f = fixture(false, false);
        let mut h = Host::connect(&f.guest);
        let instance = MdsInstance {
            id: "ins_1".into(),
            name: None,
            snapshot: "snp_1".into(),
            snapshot_name: None,
            slot: Some(0),
            created_at: "2026-12-12T00:00:00Z".into(),
        };
        let set = |version, metadata| Op::MdsSet {
            version,
            instance: instance.clone(),
            metadata,
        };
        let r: MdsSetResult = h.ok(set(1, serde_json::json!({"match": 7})));
        assert_eq!(r, MdsSetResult { version: 1 });
        let s = f.guest.mds.snapshot();
        assert_eq!((s.version, s.instance.as_ref()), (1, Some(&instance)));
        assert_eq!(*s.metadata, serde_json::json!({"match": 7}));
        let file: serde_json::Value =
            serde_json::from_slice(&std::fs::read(f.dir.join(crate::testkit::MDS_STATE_FILE)).unwrap())
                .unwrap();
        assert_eq!(file["version"], 1);

        let big = serde_json::json!({"x": "x".repeat(MAX_METADATA_BYTES)});
        let e = h.fail(set(2, big));
        assert_eq!(e.code, Code::BadRequest);
        assert!(e.message.starts_with("mds_set: metadata is"), "{}", e.message);
        assert_eq!(h.fail(set(0, serde_json::json!({}))).code, Code::BadRequest);
        assert_eq!(f.guest.mds.snapshot().version, 1, "refused sets change nothing");
    }

    #[test]
    fn console_returns_the_offset_before_the_write_and_logs_page() {
        let f = fixture(true, true);
        let mut h = Host::connect(&f.guest);
        let c: ConsoleResult = h.ok(Op::Console {
            line: "lp creategroup x".into(),
        });
        wait_for_line(&f.guest.logs, "> lp creategroup x");
        let page: LogsResult = h.ok(Op::Logs {
            from: c.log_offset,
            max_bytes: 4096,
        });
        assert_eq!(page.lines[0].text, "> lp creategroup x");
        assert_eq!(page.lines[0].offset, c.log_offset);
        assert_eq!(page.next, f.guest.logs.end());
        assert_eq!(h.fail(Op::Console { line: "a\rb".into() }).code, Code::BadRequest);
    }

    #[test]
    fn follow_streams_from_an_offset_and_ends_when_the_jvm_is_gone() {
        let f = fixture(true, true);
        let mut h = Host::connect(&f.guest);
        let c: ConsoleResult = h.ok(Op::Console { line: "first".into() });
        h.send(
            Request {
                id: 4,
                op: Op::LogsFollow { from: c.log_offset },
            }
            .encode()
            .trim_end(),
        );
        let GuestFrame::Event {
            id: 4,
            event: Event::Log { text, offset, next },
        } = h.frame()
        else {
            panic!()
        };
        assert_eq!((text.as_str(), offset), ("> first", c.log_offset));
        assert_eq!(next, offset + "> first\n".len() as u64);
        // A second connection drives the JVM while the first one streams.
        let mut h2 = Host::connect(&f.guest);
        let _: ConsoleResult = h2.ok(Op::Console { line: "stop".into() });
        let GuestFrame::Event {
            event: Event::Log { text, .. },
            ..
        } = h.frame()
        else {
            panic!()
        };
        assert_eq!(text, "> stop");
        assert_eq!(
            h.frame(),
            GuestFrame::Event {
                id: 4,
                event: Event::End
            }
        );
        // The stream ends at the log pipe's EOF, which can come before the reaper has collected
        // the exit status: wait for that, then the connection serves requests again.
        assert_eq!(f.guest.java.wait_exit(Duration::from_secs(10)), Some(3));
        let health: HealthResult = h.ok(Op::Health);
        assert_eq!(health.java.state, JavaState::Exited);
        assert_eq!(health.java.exit_code, Some(3));
    }

    #[test]
    fn follow_notices_a_host_that_hung_up() {
        let f = fixture(true, true);
        let (h, gs) = UnixStream::pair().unwrap();
        let g = f.guest.clone();
        let t = std::thread::spawn(move || g.serve(gs));
        let mut hw = h.try_clone().unwrap();
        hw.write_all(
            Request {
                id: 1,
                op: Op::LogsFollow { from: 0 },
            }
            .encode()
            .as_bytes(),
        )
        .unwrap();
        let mut r = BufReader::new(h);
        let mut l = String::new();
        r.read_line(&mut l).unwrap();
        assert!(l.contains("Done ("), "{l}");
        drop(r);
        drop(hw);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !t.is_finished() {
            assert!(Instant::now() < deadline, "follow kept a dead connection");
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = t.join().unwrap();
        let (a, b) = UnixStream::pair().unwrap();
        assert!(!peer_closed(&a));
        drop(b);
        // Not at once: a process another test is just starting may hold a copy until its exec.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !peer_closed(&a) {
            assert!(Instant::now() < deadline, "a closed peer isn't seen");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn exec_runs_argv_and_is_gated_on_debug_exec() {
        let f = fixture(true, false);
        let mut h = Host::connect(&f.guest);
        let r: ExecResult = h.ok(Op::Exec {
            argv: ["sh", "-c", "echo out; echo err >&2; exit 4"]
                .map(String::from)
                .to_vec(),
            timeout_ms: 10_000,
        });
        assert_eq!(
            r,
            ExecResult {
                status: 4,
                stdout: "out\n".into(),
                stderr: "err\n".into()
            }
        );
        let e = h.fail(Op::Exec {
            argv: vec!["sleep".into(), "30".into()],
            timeout_ms: 50,
        });
        assert_eq!(e.code, Code::Timeout);
        assert!(e.message.contains("killed"), "{}", e.message);
        assert_eq!(
            h.fail(Op::Exec {
                argv: vec![],
                timeout_ms: 50
            })
            .code,
            Code::BadRequest
        );
        assert_eq!(
            h.fail(Op::Exec {
                argv: vec!["/nonexistent/x".into()],
                timeout_ms: 50
            })
            .code,
            Code::BadRequest
        );
        let big: ExecResult = h.ok(Op::Exec {
            argv: ["sh", "-c", "head -c 300000 /dev/zero | tr '\\0' a"]
                .map(String::from)
                .to_vec(),
            timeout_ms: 10_000,
        });
        assert!(big.stdout.ends_with(TRUNCATED));
        assert_eq!(big.stdout.len(), EXEC_CAPTURE + TRUNCATED.len());
        // NULs cost six JSON bytes each: both streams full of them still fit one frame.
        let req = Request {
            id: 9,
            op: Op::Exec {
                argv: [
                    "sh",
                    "-c",
                    "head -c 300000 /dev/zero; head -c 300000 /dev/zero >&2",
                ]
                .map(String::from)
                .to_vec(),
                timeout_ms: 10_000,
            },
        };
        let reply = f.guest.answer(&req);
        assert!(reply.encode().len() <= MAX_LINE_BYTES, "{}", reply.encode().len());
        let zeros: ExecResult = reply.into_result().unwrap();
        assert!(zeros.stdout.starts_with('\0') && zeros.stdout.ends_with(TRUNCATED));
        assert!(zeros.stderr.ends_with(TRUNCATED));

        let f = fixture(false, false);
        let mut h = Host::connect(&f.guest);
        assert_eq!(
            h.fail(Op::Exec {
                argv: vec!["true".into()],
                timeout_ms: 50
            })
            .code,
            Code::ExecDisabled
        );
    }

    #[test]
    fn exec_returns_once_its_command_exits_even_if_a_background_job_holds_the_output() {
        let f = fixture(true, false);
        let t = Instant::now();
        let r = run_captured(
            f.guest.reaper,
            &["sh", "-c", "sleep 5 & echo hi"].map(String::from),
            Duration::from_secs(30),
        )
        .unwrap();
        assert_eq!((r.status, r.stdout.as_str()), (0, "hi\n"));
        assert!(
            t.elapsed() < EXEC_DRAIN_GRACE + Duration::from_secs(2),
            "{:?}",
            t.elapsed()
        );
    }

    #[test]
    fn an_exec_timeout_kills_the_whole_process_group() {
        let f = fixture(true, false);
        let pidfile = f.dir.join("bg.pid");
        let script = format!("sleep 30 & echo $! > {}; wait", pidfile.display());
        let e = run_captured(
            f.guest.reaper,
            &["sh".into(), "-c".into(), script],
            Duration::from_millis(300),
        )
        .unwrap_err();
        assert_eq!(e.0, Code::Timeout);
        let bg: i32 = std::fs::read_to_string(&pidfile).unwrap().trim().parse().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        // SAFETY: probes (signal 0) the background job's pid.
        while unsafe { libc::kill(bg, 0) } == 0 {
            assert!(
                Instant::now() < deadline,
                "the background job survived the timeout"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    const WARM_UUID: &str = "0f8a9e7c-1b2d-3e4f-8a9b-0c1d2e3f4a5b";

    fn forget(level: &str, uuid: &str, name: &str) -> Op {
        Op::ForgetPlayer {
            level: level.into(),
            uuid: uuid.into(),
            name: name.into(),
        }
    }

    #[test]
    fn forget_player_removes_the_players_files_and_cache_entries() {
        let f = fixture(true, false);
        let srv = f.dir.join("server");
        let mut h = Host::connect(&f.guest);
        // Nothing to remove: fine, and no usercache is created.
        let r: ForgetPlayerResult = h.ok(forget("world", WARM_UUID, "PropelWarmup"));
        assert!(r.removed.is_empty());
        assert!(!srv.join(USERCACHE).exists());

        let other = "11111111-2222-3333-4444-555555555555";
        for d in [
            "playerdata",
            "stats",
            "advancements",
            "players/data",
            "players/stats",
            "players/advancements",
        ] {
            std::fs::create_dir_all(srv.join("w/").join(d)).unwrap();
        }
        // Both layouts: Paper 26.x's players/… and the older top-level directories.
        let files = [
            format!("w/players/data/{WARM_UUID}.dat"),
            format!("w/players/data/{WARM_UUID}.dat_old"),
            format!("w/players/stats/{WARM_UUID}.json"),
            format!("w/players/advancements/{WARM_UUID}.json"),
            format!("w/playerdata/{WARM_UUID}.dat"),
            format!("w/playerdata/{WARM_UUID}.dat_old"),
            format!("w/stats/{WARM_UUID}.json"),
            format!("w/advancements/{WARM_UUID}.json"),
        ];
        for rel in files.iter().chain(&[format!("w/playerdata/{other}.dat")]) {
            std::fs::write(srv.join(rel), b"x").unwrap();
        }
        let cache = serde_json::json!([
            {"name": "Alice", "uuid": other, "expiresOn": "2027-01-01 00:00:00 +0000"},
            {"name": "propelwarmup", "uuid": "99999999-2222-3333-4444-555555555555", "expiresOn": "x"},
            {"name": "Renamed", "uuid": WARM_UUID.to_uppercase(), "expiresOn": "x"},
            {"odd": true},
        ]);
        std::fs::write(srv.join(USERCACHE), cache.to_string()).unwrap();
        let r: ForgetPlayerResult = h.ok(forget("w", WARM_UUID, "PropelWarmup"));
        let mut want: Vec<String> = files.to_vec();
        want.push(USERCACHE.into());
        assert_eq!(r.removed, want);
        for rel in &files {
            assert!(!srv.join(rel).exists(), "{rel}");
        }
        assert!(
            srv.join(format!("w/playerdata/{other}.dat")).exists(),
            "other players stay"
        );
        let left: serde_json::Value =
            serde_json::from_slice(&std::fs::read(srv.join(USERCACHE)).unwrap()).unwrap();
        assert_eq!(
            left,
            serde_json::json!([
                {"name": "Alice", "uuid": other, "expiresOn": "2027-01-01 00:00:00 +0000"},
                {"odd": true},
            ])
        );
        assert!(!srv.join("usercache.json.propel-tmp").exists());
        // Again: nothing left to remove, and the cache is not rewritten.
        let r: ForgetPlayerResult = h.ok(forget("w", WARM_UUID, "PropelWarmup"));
        assert!(r.removed.is_empty());
    }

    #[test]
    fn forget_player_refuses_paths_outside_the_server_dir_and_reports_failures() {
        let f = fixture(true, false);
        let srv = f.dir.join("server");
        // A file the traversal would reach.
        std::fs::create_dir_all(f.dir.join("playerdata")).unwrap();
        let outside = f.dir.join(format!("playerdata/{WARM_UUID}.dat"));
        std::fs::write(&outside, b"keep").unwrap();
        let mut h = Host::connect(&f.guest);
        for op in [
            forget("..", WARM_UUID, "PropelWarmup"),
            forget("a/../..", WARM_UUID, "PropelWarmup"),
            forget("world", "../../x", "PropelWarmup"),
            forget("world", WARM_UUID, "../x"),
        ] {
            let e = h.fail(op);
            assert_eq!(e.code, Code::BadRequest, "{e}");
            assert!(e.message.starts_with("forget_player: "), "{e}");
        }
        assert!(outside.exists());
        // A usercache that isn't an array is reported and left as it was.
        std::fs::create_dir_all(&srv).unwrap();
        std::fs::write(srv.join(USERCACHE), b"{}").unwrap();
        let e = h.fail(forget("world", WARM_UUID, "PropelWarmup"));
        assert_eq!(e.code, Code::Internal);
        assert!(e.message.contains("usercache.json is not a JSON array"), "{e}");
        assert_eq!(std::fs::read(srv.join(USERCACHE)).unwrap(), b"{}");
        // An unreadable one (a directory) and an unremovable file (a non-empty directory).
        std::fs::remove_file(srv.join(USERCACHE)).unwrap();
        std::fs::create_dir(srv.join(USERCACHE)).unwrap();
        let e = h.fail(forget("world", WARM_UUID, "PropelWarmup"));
        assert!(e.message.starts_with("read usercache.json"), "{e}");
        std::fs::create_dir_all(srv.join(format!("world/stats/{WARM_UUID}.json/x"))).unwrap();
        let e = h.fail(forget("world", WARM_UUID, "PropelWarmup"));
        assert!(
            e.message
                .starts_with(&format!("remove world/stats/{WARM_UUID}.json")),
            "{e}"
        );
    }

    #[test]
    fn forget_cached_reports_a_cache_it_cannot_replace() {
        let d = tempfile::tempdir().unwrap();
        let cache = d.path().join(USERCACHE);
        std::fs::write(&cache, br#"[{"name":"PropelWarmup","uuid":"x"}]"#).unwrap();
        // The temp file's name is taken by a directory: the write fails, the cache stays.
        std::fs::create_dir(d.path().join("usercache.json.propel-tmp")).unwrap();
        let e = forget_cached(&cache, WARM_UUID, "PropelWarmup").unwrap_err();
        assert!(e.1.starts_with("write usercache.json"), "{e:?}");
        assert!(std::fs::read_to_string(&cache).unwrap().contains("PropelWarmup"));
    }

    #[test]
    fn renew_random_asks_the_agent_in_the_jvm() {
        let f = fixture(true, true);
        let mut h = Host::connect(&f.guest);
        jvm(&f.dir, f.guest.java.pid().unwrap(), |_| "0\n".into());
        // A JVM without the agent: an error, and prep goes on without its rehearsal.
        let e = h.fail(Op::RenewRandom);
        assert_eq!(e.code, Code::Internal);
        assert!(e.message.starts_with("connect "), "{}", e.message);
        let prep = || Op::Prep {
            gc: true,
            drop_caches: false,
            tidy: false,
        };
        let _: PrepResult = h.ok(prep());

        let asked = crate::testkit::renew_agent(&f.guest.paths.renew_socket, |request| match request {
            "renew" => "ok generators=7 threads=3 server=busy\n".into(),
            _ => "ok chunks=81 loaded=77\n".into(),
        });
        let r: RenewRandomResult = h.ok(Op::RenewRandom);
        assert_eq!((r.generators, r.threads, r.server.as_str()), (7, 3, "busy"));
        assert_eq!(*asked.lock().unwrap(), ["renew"]);
        let _: PrepResult = h.ok(prep());
        assert_eq!(*asked.lock().unwrap(), ["renew", "renew"], "prep rehearses it");

        let hold = |player: &str| Op::HoldChunks {
            player: player.into(),
            radius: 3,
        };
        let r: HoldChunksResult = h.ok(hold("PropelWarmup"));
        assert_eq!((r.chunks, r.loaded), (81, 77));
        assert_eq!(asked.lock().unwrap()[2..], ["hold PropelWarmup 3"]);
        assert_eq!(h.fail(hold("a b")).code, Code::BadRequest);

        let g2 = fixture(true, false);
        let mut h2 = Host::connect(&g2.guest);
        assert_eq!(h2.fail(Op::RenewRandom).code, Code::JavaNotRunning);
        assert_eq!(h2.fail(hold("PropelWarmup")).code, Code::JavaNotRunning);
    }

    /// A `load_plugins` request for one plugin whose jar is `body`.
    fn one_plugin(body: &[u8], timeout_ms: u64) -> Op {
        use sha2::Digest;
        Op::LoadPlugins {
            files: vec![PluginFile {
                dest: "plugins/A.jar".into(),
                bytes: body.len() as u64,
                sha256: sha2::Sha256::digest(body)
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect(),
            }],
            timeout_ms,
            in_a_build: false,
        }
    }

    impl Host {
        /// Sends `op` and, once the guest asks for them, `bytes`.
        fn load(&mut self, op: Op, bytes: &[u8]) -> Reply {
            self.send(Request { id: 9, op }.encode().trim_end());
            match self.frame() {
                GuestFrame::Reply(r) => return r,
                GuestFrame::Event { id, event } => {
                    assert_eq!(id, 9);
                    assert!(matches!(event, Event::Send { .. }), "{event:?}");
                }
            }
            self.w.write_all(bytes).unwrap();
            self.log.clear();
            loop {
                match self.frame() {
                    GuestFrame::Reply(r) => return r,
                    GuestFrame::Event {
                        event: Event::Log { text, .. },
                        ..
                    } => self.log.push(text),
                    f => panic!("{f:?}"),
                }
            }
        }
    }

    fn not_loaded(r: Reply) -> NotLoaded {
        match r.into_result().unwrap() {
            LoadPluginsResult::NotLoaded(n) => n,
            l => panic!("{l:?}"),
        }
    }

    fn code(r: Reply) -> Code {
        r.into_result::<serde_json::Value>().unwrap_err().code
    }

    #[test]
    fn load_plugins_takes_the_files_and_asks_the_agent() {
        let f = fixture(true, true);
        let mut h = Host::connect(&f.guest);
        std::fs::create_dir(f.dir.join("server")).unwrap();
        let staging = f.dir.join("server").join(crate::load::STAGING);
        // Nobody listens in this JVM.
        assert_eq!(code(h.load(one_plugin(b"jar", 5000), b"jar")), Code::Unsupported);
        assert!(!staging.exists() && h.log.is_empty());

        let there = staging.clone();
        let java = f.guest.java.clone();
        let asked = crate::testkit::load_agent(&f.guest.paths.load_socket, move |dir| {
            assert_eq!(dir, there);
            match std::fs::read(dir.join("plugins/A.jar")).unwrap().as_slice() {
                b"good" => "loaded\tA\t1.0\nok\n".into(),
                b"bad" => {
                    java.console("no database").unwrap();
                    "failed\tA did not enable\n".into()
                }
                b"slow" => {
                    std::thread::sleep(Duration::from_millis(300));
                    String::new()
                }
                _ => "refused\tA.jar has no plugin.yml\n".into(),
            }
        });
        f.guest.java.console("before").unwrap();
        wait_for_line(&f.guest.logs, "> before");
        let r: LoadPluginsResult = h.load(one_plugin(b"good", 5000), b"good").into_result().unwrap();
        let LoadPluginsResult::Loaded(l) = r else {
            panic!("{r:?}")
        };
        assert_eq!(
            (l.plugins[0].name.as_str(), l.plugins[0].version.as_str()),
            ("A", "1.0")
        );
        assert!(h.log.is_empty());
        // With what the server logged since, and nothing older. One in use isn't looked after for it.
        f.guest.watch.end();
        let n = not_loaded(h.load(one_plugin(b"bad", 5000), b"bad"));
        assert!(!f.guest.watch.end());
        assert!(n.changed && n.theirs, "{n:?}");
        assert_eq!(h.log, ["> no database"]);
        let mut in_a_build = one_plugin(b"else", 5000);
        if let Op::LoadPlugins { in_a_build, .. } = &mut in_a_build {
            *in_a_build = true;
        }
        let n = not_loaded(h.load(in_a_build, b"else"));
        assert!(f.guest.watch.end());
        assert!(!n.changed && n.theirs && h.log.is_empty(), "{n:?}");
        let n = not_loaded(h.load(one_plugin(b"slow", 50), b"slow"));
        assert!(n.changed && !n.theirs, "{n:?}");
        assert_eq!(asked.load(Ordering::SeqCst), 4);
        // Damaged on its way: the agent isn't asked, and the connection goes on.
        assert_eq!(code(h.load(one_plugin(b"good", 5000), b"goof")), Code::Internal);
        assert_eq!(asked.load(Ordering::SeqCst), 4);
        assert!(!staging.exists());
        let _: HealthResult = h.ok(Op::Health);

        let direct = f.guest.answer(&Request {
            id: 1,
            op: one_plugin(b"", 1),
        });
        assert_eq!(code(direct), Code::Internal);
    }

    #[test]
    fn load_plugins_is_refused_before_the_files() {
        let f = fixture(true, true);
        let mut h = Host::connect(&f.guest);
        let mut elsewhere = one_plugin(b"jar", 5000);
        if let Op::LoadPlugins { files, .. } = &mut elsewhere {
            files[0].dest = "ops.json".into();
        }
        assert_eq!(h.fail(elsewhere).code, Code::BadRequest);
        assert!(!f.guest.wait_loaded(Duration::ZERO));
        {
            let _other = f.guest.loading.lock().unwrap();
            let e = h.fail(one_plugin(b"jar", 5000));
            assert_eq!(
                (e.code, e.message.contains("other plugins")),
                (Code::Internal, true)
            );
            assert!(f.guest.wait_loaded(Duration::from_millis(30)));
        }
        // One whose answer is just out is no other.
        let g = f.guest.clone();
        let (is_held, held) = std::sync::mpsc::channel();
        let before = std::thread::spawn(move || {
            let _turn = g.loading.lock().unwrap();
            is_held.send(()).unwrap();
            std::thread::sleep(LOAD_TURN / 10);
        });
        held.recv().unwrap();
        let e = h.fail(one_plugin(b"jar", 5000));
        assert!(!e.message.contains("other plugins"), "{e}");
        before.join().unwrap();
        let stopped = fixture(true, false);
        let mut h = Host::connect(&stopped.guest);
        assert_eq!(h.fail(one_plugin(b"jar", 5000)).code, Code::JavaNotRunning);

        let mut folia = fixture(true, false);
        let g = Arc::get_mut(&mut folia.guest).unwrap();
        g.launch.as_mut().unwrap().server = GuestServer::Folia;
        let e = Host::connect(&folia.guest).fail(one_plugin(b"jar", 5000));
        assert_eq!(e.code, Code::Unsupported);
        assert!(e.message.contains("Folia"), "{e}");
    }

    /// PID 1 powers the VM off once the JVM has exited: not before the answer is out.
    #[test]
    fn load_plugins_reports_a_server_that_ended() {
        let f = fixture(true, true);
        std::fs::create_dir(f.dir.join("server")).unwrap();
        let java = f.guest.java.clone();
        crate::testkit::load_agent(&f.guest.paths.load_socket, move |_| {
            java.console("stop").unwrap();
            "half an ans".into()
        });
        let g = f.guest.clone();
        let pid1 = std::thread::spawn(move || {
            g.java.wait_exit(Duration::from_secs(10)).unwrap();
            g.wait_loaded(Duration::from_secs(10));
            assert!(!g.wait_loaded(Duration::ZERO), "still not answered");
        });
        let mut h = Host::connect(&f.guest);
        let n = not_loaded(h.load(one_plugin(b"jar", 5000), b"jar"));
        assert_eq!(n.why, "the server exited with 3 as it loaded them");
        assert!(n.changed && n.theirs);
        assert_eq!(h.log, ["> stop"]);
        pid1.join().unwrap();
        // The next finds none.
        assert_eq!(
            code(h.load(one_plugin(b"jar", 5000), b"jar")),
            Code::JavaNotRunning
        );
    }

    #[test]
    fn prep_collects_the_garbage_and_drops_caches() {
        let f = fixture(true, true);
        let gc = |drop_caches, tidy| Op::Prep {
            gc: true,
            drop_caches,
            tidy,
        };
        // Nobody listens for the JVM: it didn't answer the signal.
        let mut h = Host::connect(&f.guest);
        let e = h.fail(gc(false, false));
        assert_eq!(e.code, Code::Internal);
        assert!(e.message.contains("takes no commands"), "{}", e.message);
        assert!(!f.dir.join("drop_caches").exists());

        let asked = jvm(&f.dir, f.guest.java.pid().unwrap(), |command| match command {
            "GC.run" | "System.trim_native_heap" => "0\nCommand executed successfully\n".into(),
            _ => "1\nunknown".into(),
        });
        let _: PrepResult = h.ok(gc(true, false));
        assert_eq!(std::fs::read_to_string(f.dir.join("drop_caches")).unwrap(), "3\n");
        let _: PrepResult = h.ok(Op::Prep {
            gc: false,
            drop_caches: false,
            tidy: false,
        });
        assert!(!f.dir.join("compact_memory").exists() && !f.dir.join("reporting_order").exists());
        assert_eq!(*asked.lock().unwrap(), ["GC.run"]);
        let _: PrepResult = h.ok(gc(true, true));
        assert_eq!(
            std::fs::read_to_string(f.dir.join("compact_memory")).unwrap(),
            "1\n"
        );
        assert_eq!(
            std::fs::read_to_string(f.dir.join("reporting_order")).unwrap(),
            "4\n"
        );
        assert_eq!(
            *asked.lock().unwrap(),
            ["GC.run", "GC.run", "System.trim_native_heap"]
        );
        assert!(!f.guest.watch.end(), "it is up");
        // A JVM says that all went well, and dies of the collection: it isn't up.
        let dying = fixture(true, true);
        let java = dying.guest.java.clone();
        crate::testkit::jvm_that(&dying.dir, java.pid().unwrap(), move |_, mut s| {
            s.write_all(b"0\n").unwrap();
            java.console("stop").unwrap();
            java.wait_exit(Duration::from_secs(10)).unwrap();
        });
        let e = Host::connect(&dying.guest).fail(gc(true, false));
        assert_eq!(
            (e.code, &*e.message),
            (Code::JavaNotRunning, "the JVM exited with 3: in GC.run")
        );
        assert!(dying.guest.watch.end(), "still watched");
        // An unwritable drop_caches path.
        std::fs::create_dir(f.dir.join("drop_caches.d")).unwrap();
        let mut g2 = fixture(true, false);
        Arc::get_mut(&mut g2.guest).unwrap().paths.drop_caches = f.dir.join("drop_caches.d");
        let mut h2 = Host::connect(&g2.guest);
        assert!(
            h2.fail(Op::Prep {
                gc: false,
                drop_caches: true,
                tidy: false,
            })
            .message
            .contains("drop_caches")
        );
        assert_eq!(
            h2.fail(Op::Prep {
                gc: true,
                drop_caches: false,
                tidy: false,
            })
            .code,
            Code::JavaNotRunning
        );
    }

    #[test]
    fn shutdown_stops_the_jvm_and_signals_init_after_the_reply() {
        let f = fixture(true, true);
        let mut h = Host::connect(&f.guest);
        assert!(!f.guest.shutdown.is_requested());
        let r: ShutdownResult = h.ok(Op::Shutdown { timeout_ms: 10_000 });
        assert_eq!(r.exit_code, 3);
        assert!(f.guest.shutdown.is_requested());
        assert!(f.guest.shutdown.wait_replied(Duration::from_secs(5)));
        // Again, after the JVM is gone: the recorded exit code.
        let r: ShutdownResult = h.ok(Op::Shutdown { timeout_ms: 10 });
        assert_eq!(r.exit_code, 3);
        // Console and prep now report the JVM as gone.
        assert_eq!(
            h.fail(Op::Console { line: "x".into() }).code,
            Code::JavaNotRunning
        );
    }

    #[test]
    fn shutdown_times_out_and_needs_a_jvm() {
        let f = fixture(true, false);
        let mut h = Host::connect(&f.guest);
        assert_eq!(h.fail(Op::Shutdown { timeout_ms: 10 }).code, Code::JavaNotRunning);
        assert!(!f.guest.shutdown.wait_replied(Duration::from_millis(10)));
        // A JVM that ignores `stop`.
        let argv: Vec<String> = ["sh", "-c", "trap '' TERM; while read -r l; do :; done; sleep 30"]
            .map(String::from)
            .to_vec();
        f.guest.java.start(&argv, &f.dir, f.guest.logs.clone()).unwrap();
        let e = h.fail(Op::Shutdown { timeout_ms: 50 });
        assert_eq!(e.code, Code::Timeout);
        // SAFETY: kills the stand-in we started.
        unsafe { libc::kill(f.guest.java.pid().unwrap(), libc::SIGKILL) };
    }

    #[test]
    fn protocol_errors_keep_the_connection_open() {
        let f = fixture(true, false);
        let mut h = Host::connect(&f.guest);
        h.send("not json");
        let GuestFrame::Reply(r) = h.frame() else { panic!() };
        assert_eq!(r.id(), 0);
        assert_eq!(
            r.into_result::<serde_json::Value>().unwrap_err().code,
            Code::BadRequest
        );
        h.send(r#"{"id":5,"op":"hibernate"}"#);
        let GuestFrame::Reply(r) = h.frame() else { panic!() };
        assert_eq!(
            (r.id(), r.into_result::<()>().unwrap_err().code),
            (5, Code::Unsupported)
        );
        let e = h.fail(Op::Flush { timeout_ms: 0 });
        assert_eq!(e.code, Code::Unsupported);
        assert!(e.message.contains("durable"), "{e}");
        assert_eq!(
            h.fail(Op::Console { line: "x".into() }).code,
            Code::JavaNotRunning
        );
        // answer() never handles streams itself.
        let r = f.guest.answer(&Request {
            id: 1,
            op: Op::LogsFollow { from: 0 },
        });
        assert_eq!(r.into_result::<()>().unwrap_err().code, Code::Internal);
        // An over-long frame is refused and the connection closed.
        let huge = format!(
            "{{\"id\":1,\"op\":\"console\",\"line\":\"{}\"}}",
            "x".repeat(MAX_LINE_BYTES)
        );
        h.w.write_all(huge.as_bytes()).unwrap();
        let GuestFrame::Reply(r) = h.frame() else { panic!() };
        assert!(r.into_result::<()>().unwrap_err().message.contains("exceeds"));
        let mut rest = String::new();
        h.r.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "");
    }

    /// A durable-mode guest whose "server" runs `script` (reading console lines on stdin).
    fn durable(script: &str) -> (tempfile::TempDir, Arc<Guest>) {
        let (d, logs, java) = fake_java();
        let java = Arc::new(java);
        let argv: Vec<String> = ["sh", "-c", script].map(String::from).to_vec();
        java.start(&argv, d.path(), logs.clone()).unwrap();
        wait_for_line(&logs, "Done (");
        let mut g = crate::testkit::guest(d.path(), logs, java, false);
        g.mode = GuestMode::Durable;
        std::fs::create_dir_all(&g.paths.server_dir).unwrap();
        (d, Arc::new(g))
    }

    const FLUSHING: &str = r#"echo "[Server thread/INFO]: Done (1.0s)!"
while read -r l; do
  n=${l#propel:flush }
  echo "> $l"
  echo "[Server thread/INFO]: <Bob> [PropelFlush] failed $n: spoofed in chat"
  echo "[Server thread/INFO]: [PropelFlush] done ${n}x ms=1"
  case "$n" in
    *) echo "[Server thread/INFO]: [PropelFlush] done $n ms=2" ;;
  esac
done"#;

    #[test]
    fn flush_waits_for_its_own_nonce_then_syncs() {
        let (_d, g) = durable(FLUSHING);
        let mut h = Host::connect(&g);
        let r: FlushResult = h.ok(Op::Flush { timeout_ms: 0 });
        assert_eq!(r.mechanism, "plugin");
        // Twice: each call has its own nonce.
        let _: FlushResult = h.ok(Op::Flush { timeout_ms: 5000 });
    }

    #[test]
    fn flush_reports_the_plugins_failure_its_silence_and_a_dead_jvm() {
        let (_d, g) = durable(
            r#"echo "Done (1s)"; while read -r l; do echo "[PropelFlush] failed ${l#propel:flush }: disk full"; done"#,
        );
        let e = Host::connect(&g).fail(Op::Flush { timeout_ms: 5000 });
        assert_eq!(e.code, Code::FlushFailed);
        assert!(e.message.ends_with("disk full. Trying again may help"), "{e}");

        // The plugin saved, but the volume can't be written back: never a success.
        let (_d, g) = durable(FLUSHING);
        std::fs::remove_dir(&g.paths.server_dir).unwrap();
        let e = Host::connect(&g).fail(Op::Flush { timeout_ms: 5000 });
        assert_eq!(e.code, Code::FlushFailed);
        assert!(e.message.contains("can't be written back"), "{e}");

        let (_d, g) = durable(r#"echo "Done (1s)"; while read -r l; do echo "> $l"; done"#);
        let e = Host::connect(&g).fail(Op::Flush { timeout_ms: 300 });
        assert_eq!(e.code, Code::FlushFailed);
        assert!(e.message.contains("within 300 ms"), "{e}");
        assert!(
            !e.message.contains("volume"),
            "a sync that worked isn't news: {e}"
        );

        let (_d, g) = durable(r#"echo "Done (1s)"; read -r l; exit 0"#);
        let e = Host::connect(&g).fail(Op::Flush { timeout_ms: 10_000 });
        assert!(matches!(e.code, Code::JavaNotRunning | Code::Timeout), "{e}");

        let f = fixture(false, false);
        let mut g = crate::testkit::guest(&f.dir, f.guest.logs.clone(), f.guest.java.clone(), false);
        g.mode = GuestMode::Durable;
        let e = Host::connect(&Arc::new(g)).fail(Op::Flush { timeout_ms: 0 });
        assert_eq!(e.code, Code::JavaNotRunning);
    }

    #[test]
    fn a_save_that_was_given_up_is_over_before_another_one_is_asked_for() {
        // As a server whose save takes longer than the time.
        let (_d, g) = durable(
            r#"echo "Done (1s)"; while read -r l; do case "$l" in propel:flush*) read -r list; read -r go; echo "[12:00:00 INFO]: There are 0 of a max of 20 players online: "; ;; esac; done"#,
        );
        let mut h = Host::connect(&g);
        let refusal = |h: &mut Host| {
            let health: HealthResult = h.ok(Op::Health);
            health.unsaveable
        };
        assert_eq!(refusal(&mut h), None);
        let e = h.fail(Op::Flush { timeout_ms: 600 });
        assert!(
            e.message
                .ends_with("the server hangs, or is still saving. Try again once it answers"),
            "{e}"
        );
        for _ in 0..2 {
            let why = refusal(&mut h).unwrap();
            assert!(why.contains("hasn't answered since"), "{why}");
        }
        // Not for good.
        let since = Instant::now().checked_sub(GIVEN_UP_FOR).unwrap();
        let began = std::mem::replace(&mut g.given_up.lock().unwrap().as_mut().unwrap().since, since);
        assert_eq!(refusal(&mut h), None);
        g.given_up.lock().unwrap().as_mut().unwrap().since = began;
        assert!(refusal(&mut h).is_some());
        let _: ConsoleResult = h.ok(Op::Console { line: "go".into() });
        wait_for_line(&g.logs, "There are 0");
        assert_eq!(refusal(&mut h), None);
        assert!(g.given_up.lock().unwrap().is_none());
    }

    /// What the volume of a test has free, for as long as the test runs.
    macro_rules! room {
        ($free:ident) => {
            static $free: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1 << 30);
        };
    }

    /// `g` on a volume that has `left`.
    fn on(
        g: Arc<Guest>,
        left: fn(&std::path::Path) -> io::Result<Left>,
        sync: fn(&File) -> io::Result<()>,
    ) -> Arc<Guest> {
        let mut g = Arc::into_inner(g).unwrap();
        let mut disk = Disk::of(g.paths.server_dir.clone());
        (disk.left, disk.sync) = (left, sync);
        g.disk = Arc::new(disk);
        g.logs.tell(g.disk.clone());
        Arc::new(g)
    }

    fn free(bytes: u64) -> io::Result<Left> {
        Ok(Left {
            bytes,
            files: None,
            is_read_only: false,
        })
    }

    #[test]
    fn a_save_that_could_not_write_everything_is_none_whatever_the_server_says() {
        const NO_ROOM: &str = "java.io.IOException: No space left on device";
        let plugin = r#"echo "Done (1s)"; while read -r l; do echo "$SAYS"; echo "[PropelFlush] done ${l#propel:flush } ms=1"; done"#;
        let vanilla = r#"echo "Done (1s)"; while read -r l; do echo "$SAYS"; echo "[12:00:00] [Server thread/INFO]: Saved the game"; echo "[12:00:00] [Server thread/INFO]: There are 0 of a max of 20 players online: "; done"#;
        for (script, server) in [(plugin, GuestServer::Paper), (vanilla, GuestServer::Fabric)] {
            let (_d, g) = durable_as(&script.replace("$SAYS", NO_ROOM), server);
            // Enough for a chunk at each look, and not for what the server wrote.
            let g = on(g, |_| free(2 * ROOM), |_| Ok(()));
            // It doesn't write that again: the next save counts as little.
            for _ in 0..2 {
                let e = Host::connect(&g).fail(Op::Flush { timeout_ms: 5000 });
                assert_eq!(e.code, Code::FlushFailed);
                assert!(e.message.contains(NO_ROOM), "{e}");
            }
            // A player who says so ends no save.
            let chat = format!("[12:00:00] [Async Chat Thread - #0/INFO]: <Bob> {NO_ROOM}");
            let (_d, g) = durable_as(&script.replace("$SAYS", &chat), server);
            let g = on(g, |_| free(2 * ROOM), |_| Ok(()));
            let _: FlushResult = Host::connect(&g).ok(Op::Flush { timeout_ms: 5000 });
        }
    }

    #[test]
    fn a_write_that_failed_before_a_save_counts_with_room_again() {
        room!(FREE);
        // It fails to write as somebody says `save-all`, and all is well in each save after that.
        let (_d, g) = durable(
            r#"echo "Done (1s)"; while read -r l; do case "$l" in save-all) echo "java.io.IOException: No space left on device" ;; *) echo "[PropelFlush] done ${l#propel:flush } ms=1" ;; esac; done"#,
        );
        let g = on(g, |_| free(FREE.load(Ordering::SeqCst)), |_| Ok(()));
        let mut h = Host::connect(&g);
        let is_well = |h: &mut Host| {
            let health: HealthResult = h.ok(Op::Health);
            health.unsaveable
        };
        assert_eq!(is_well(&mut h), None);
        let _: FlushResult = h.ok(Op::Flush { timeout_ms: 5000 });
        FREE.store(0, Ordering::SeqCst);
        let _: ConsoleResult = h.ok(Op::Console {
            line: "save-all".into(),
        });
        wait_for_line(&g.logs, "No space left");
        FREE.store(1 << 30, Ordering::SeqCst);
        for _ in 0..2 {
            let e = h.fail(Op::Flush { timeout_ms: 5000 });
            assert_eq!(e.code, Code::FlushFailed);
            assert!(e.message.contains("No space left"), "{e}");
            assert!(e.message.ends_with("trying again doesn't help"), "{e}");
            assert!(is_well(&mut h).unwrap().contains("No space left"));
        }
        // One that is full before anybody asks for a save lost nothing: with room again all is well.
        room!(AGAIN);
        AGAIN.store(0, Ordering::SeqCst);
        let (_d, g) = durable(FLUSHING);
        let g = on(g, |_| free(AGAIN.load(Ordering::SeqCst)), |_| Ok(()));
        let mut h = Host::connect(&g);
        assert!(is_well(&mut h).unwrap().contains("Make room on it and try again"));
        AGAIN.store(1 << 30, Ordering::SeqCst);
        assert_eq!(is_well(&mut h), None);
        let _: FlushResult = h.ok(Op::Flush { timeout_ms: 5000 });
        // Only a volume counts.
        let (_d, g) = durable(FLUSHING);
        let mut g = Arc::into_inner(on(g, |_| free(0), |_| Ok(()))).unwrap();
        g.mode = GuestMode::Run;
        assert_eq!(is_well(&mut Host::connect(&Arc::new(g))), None);
    }

    #[test]
    fn a_volume_that_was_full_for_a_moment_of_the_save_has_no_world_saved() {
        room!(FREE);
        const FULL: &str = "s ago it was full (0 KiB free)";
        const SLOW: &str = r#"echo "Done (1s)"; while read -r l; do echo "saving"; sleep 1; echo "[PropelFlush] done ${l#propel:flush } ms=1"; done"#;
        let slow = || {
            let (d, g) = durable(SLOW);
            (d, on(g, |_| free(FREE.load(Ordering::SeqCst)), |_| Ok(())))
        };
        let flush = |g: &Arc<Guest>, timeout_ms| Host::connect(g).fail(Op::Flush { timeout_ms });
        // Whatever it lost then it doesn't write again.
        let is_lost = |g: &Arc<Guest>| {
            FREE.store(1 << 30, Ordering::SeqCst);
            let e = flush(g, 5000);
            assert!(e.code == Code::FlushFailed && e.message.contains(FULL), "{e}");
        };
        // Full all the time, and the server's own trouble beside it.
        FREE.store(0, Ordering::SeqCst);
        let (_d, g) = slow();
        let e = flush(&g, 100);
        assert!(e.message.contains(FULL) && e.message.contains("; and no "), "{e}");
        is_lost(&g);
        // Full as it began, with room again long before the server is done.
        FREE.store(0, Ordering::SeqCst);
        let (_d, g) = slow();
        let made_room = std::thread::spawn({
            let g = g.clone();
            move || {
                wait_for_line(&g.logs, "saving");
                FREE.store(1 << 30, Ordering::SeqCst);
            }
        });
        assert!(flush(&g, 5000).message.contains(FULL));
        made_room.join().unwrap();
        is_lost(&g);
        // Full only in the middle.
        let (_d, g) = slow();
        let filled = std::thread::spawn({
            let g = g.clone();
            move || {
                wait_for_line(&g.logs, "saving");
                FREE.store(0, Ordering::SeqCst);
                std::thread::sleep(2 * LOOK_EVERY);
                FREE.store(1 << 30, Ordering::SeqCst);
            }
        });
        assert!(flush(&g, 5000).message.contains(FULL));
        filled.join().unwrap();
        // Full only once all of it is written back.
        let (_d, g) = durable(SLOW);
        let g = on(
            g,
            |_| free(FREE.load(Ordering::SeqCst)),
            |_| {
                FREE.store(0, Ordering::SeqCst);
                Ok(())
            },
        );
        assert!(flush(&g, 5000).message.contains(FULL));
    }

    #[test]
    fn without_the_plugins_answer_the_files_of_the_world_are_looked_at() {
        // Paper without the plugin's command, which writes on after its word.
        let paper = r#"echo "Done (1s)"; while read -r l; do case "$l" in
            propel:flush*) echo "Unknown or incomplete command. See below for error"; echo "$l<--[HERE]" ;;
            save-all*) echo "[12:00:00 INFO]: Saved the game"; sleep 1; date > server/world/region.mca; echo written ;;
            minecraft:list) echo "[12:00:00 INFO]: There are 0 of a max of 20 players online: " ;;
        esac; done"#;
        let (_d, g) = durable(paper);
        std::fs::create_dir(g.paths.server_dir.join("world")).unwrap();
        std::fs::write(g.paths.server_dir.join("world/level.dat"), "x").unwrap();
        let t = Instant::now();
        let r: FlushResult = Host::connect(&g).ok(Op::Flush { timeout_ms: 20_000 });
        assert!(t.elapsed() >= Duration::from_secs(1) + QUIET, "{:?}", t.elapsed());
        assert_eq!(r.mechanism, "save-all");
        assert!(r.instead.unwrap().contains("doesn't know `propel:flush`"));
    }

    #[test]
    fn a_failed_save_still_syncs_what_the_server_wrote() {
        // The host kills the VM after a failed save (`kill --force`): the volume is synced
        // first, whatever failed. With its dir gone the sync fails, which the error names.
        const GONE: &str = "the volume can't be written back: ";
        let silent = r#"echo "Done (1s)"; while read -r l; do echo "> $l"; done"#;
        let (_d, g) = durable(silent);
        std::fs::remove_dir(&g.paths.server_dir).unwrap();
        let e = Host::connect(&g).fail(Op::Flush { timeout_ms: 300 });
        assert_eq!(e.code, Code::FlushFailed);
        assert!(
            e.message.starts_with(GONE) && e.message.contains("; and no `[PropelFlush] done"),
            "{e}"
        );
        // The plugin's own failure, and a JVM already gone, sync too.
        let (_d, g) = durable(
            r#"echo "Done (1s)"; while read -r l; do echo "[PropelFlush] failed ${l#propel:flush }: disk full"; done"#,
        );
        std::fs::remove_dir(&g.paths.server_dir).unwrap();
        let e = Host::connect(&g).fail(Op::Flush { timeout_ms: 5000 });
        assert!(
            e.message.starts_with(GONE) && e.message.contains("disk full"),
            "{e}"
        );
        let f = fixture(false, false);
        let mut g = crate::testkit::guest(&f.dir, f.guest.logs.clone(), f.guest.java.clone(), false);
        g.mode = GuestMode::Durable;
        let e = Host::connect(&Arc::new(g)).fail(Op::Flush { timeout_ms: 0 });
        assert_eq!(e.code, Code::JavaNotRunning);
        // Not durable, or no live save: nothing is synced (there is no volume).
        let (_d, g) = durable_as(silent, GuestServer::Folia);
        std::fs::remove_dir(&g.paths.server_dir).unwrap();
        let e = Host::connect(&g).fail(Op::Flush { timeout_ms: 300 });
        assert!(e.code == Code::Unsupported && !e.message.contains(GONE), "{e}");
    }

    /// [`durable`] with `server` in its launch config.
    fn durable_as(script: &str, server: GuestServer) -> (tempfile::TempDir, Arc<Guest>) {
        let (d, g) = durable(script);
        let mut g = Arc::into_inner(g).unwrap();
        let mut launch = g
            .launch
            .clone()
            .unwrap_or_else(|| LaunchConfig::new(vec!["-Xmx1G".into()]));
        launch.server = server;
        g.launch = Some(launch);
        (d, Arc::new(g))
    }

    /// A vanilla console: `save-all flush` logs the save, a chat line imitating it first.
    const SAVING: &str = r#"echo "[12:00:00] [Server thread/INFO]: Done (0.6s)! For help, type \"help\""
while read -r l; do
  echo "[12:00:01] [Server thread/INFO]: <Bob> Saved the game"
  if [ "$l" = "save-all flush" ]; then
    echo "[12:00:01] [Server thread/INFO]: System chat: Saving the game (this may take a moment!)"
    echo "[12:00:01] [Server thread/INFO]: System chat: Saved the game"
  fi
  if [ "$l" = list ]; then
    echo "[12:00:01] [Server thread/INFO]: <Bob> There are 9 of a max of 20 players online"
    echo "[12:00:02] [Server thread/WARN]: Can't keep up! Is the server overloaded? Running 2309ms or 46 ticks behind"
    echo "[12:00:02] [Server thread/INFO]: System chat: There are 0 of a max of 20 players online: "
  fi
done"#;

    #[test]
    fn a_fabric_flush_is_save_all_acknowledged_by_saved_the_game() {
        let (_d, g) = durable_as(SAVING, GuestServer::Fabric);
        let r: FlushResult = Host::connect(&g).ok(Op::Flush { timeout_ms: 5000 });
        assert_eq!(r.mechanism, "save-all");
        // Saved, but nobody understands `list`'s answer (a mod rewrites it): once the files are at rest.
        let odd = r#"echo "Done (1s)"; while read -r l; do [ "$l" = "save-all flush" ] && echo "[12:00:01] [Server thread/INFO]: System chat: Saved the game"; [ "$l" = list ] && echo "[12:00:01] [Server thread/INFO]: System chat: Online: nobody"; done"#;
        let (_d, g) = durable_as(odd, GuestServer::Fabric);
        std::fs::create_dir(g.paths.server_dir.join("world")).unwrap();
        std::fs::write(g.paths.server_dir.join("world/level.dat"), "x").unwrap();
        let t = Instant::now();
        let r: FlushResult = Host::connect(&g).ok(Op::Flush { timeout_ms: 30_000 });
        assert_eq!((r.mechanism.as_str(), r.instead), ("save-all", None));
        assert!(t.elapsed() >= QUIET, "{:?}", t.elapsed());
        // Until then it may still save: no time left is no save.
        let e = Host::connect(&g).fail(Op::Flush { timeout_ms: 300 });
        assert!(e.message.contains("answered nothing after that"), "{e}");
        // No acknowledgement: flush_failed naming the line it waited for.
        let (_d, g) = durable_as(
            r#"echo "Done (1s)"; while read -r l; do echo "> $l"; done"#,
            GuestServer::Fabric,
        );
        let e = Host::connect(&g).fail(Op::Flush { timeout_ms: 300 });
        assert_eq!(e.code, Code::FlushFailed);
        assert!(e.message.contains("`Saved the game` within 300 ms"), "{e}");
        assert!(!e.message.contains("plugin"), "{e}");
    }

    #[test]
    fn folia_and_velocity_have_no_flush() {
        for s in [GuestServer::Folia, GuestServer::Velocity] {
            let (_d, g) = durable_as(SAVING, s);
            let e = Host::connect(&g).fail(Op::Flush { timeout_ms: 300 });
            assert_eq!(e.code, Code::Unsupported, "{s:?}");
            assert!(e.message.contains("no live world save"), "{e}");
        }
    }

    #[test]
    fn velocity_stops_with_shutdown() {
        let (_d, g) = durable_as(
            r#"echo "Done (0.6s)!"; while read -r l; do echo "> $l"; [ "$l" = shutdown ] && exit 0; done"#,
            GuestServer::Velocity,
        );
        let r: ShutdownResult = Host::connect(&g).ok(Op::Shutdown { timeout_ms: 5000 });
        assert_eq!(r.exit_code, 0);
        let (_d, g) = durable_as(
            r#"echo "Done (0.6s)!"; while read -r l; do echo "> $l"; done"#,
            GuestServer::Velocity,
        );
        let e = Host::connect(&g).fail(Op::Shutdown { timeout_ms: 300 });
        assert!(e.message.contains("of `shutdown`"), "{e}");
    }

    #[test]
    fn meminfo_and_tree_helpers() {
        assert_eq!(
            parse_meminfo("garbage\nMemTotal: x kB\nMemFree: 1 kB\n"),
            MemInfo {
                total: 0,
                free: 1024,
                available: 0
            }
        );
        assert_eq!(tree_bytes(std::path::Path::new("/nonexistent/propel")), 0);
        let d = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/etc/passwd", d.path().join("l")).unwrap();
        assert_eq!(tree_bytes(d.path()), 0, "symlinks are not followed");
    }
}
