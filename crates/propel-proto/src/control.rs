//! Control channel — vsock port 52, NDJSON protocol v1 (spec §4.5).
//!
//! Requests: `{"id":<u64>,"op":"<name>",…}`. Replies: `{"id":…,"ok":true,"result":{…}}` or
//! `{"id":…,"ok":false,"error":{"code":"…","message":"…"}}`. Streams emit
//! `{"id":…,"event":"…",…}` until `{"id":…,"event":"end"}`. One connection serves many requests.
//! Host request ids start at 1: id 0 is reserved for replies to frames whose id was unrecoverable.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use std::time::Duration;

/// `prep`'s limit for `GC.run` in the guest.
pub const PREP_GC_TIMEOUT: Duration = Duration::from_secs(120);

/// How long the host waits for a whole `prep`: the rehearsal of `renew_random`, the GC, and a margin
/// for the dropped caches and the reply.
pub const PREP_TIMEOUT: Duration = RENEW_TIMEOUT
    .saturating_add(PREP_GC_TIMEOUT)
    .saturating_add(Duration::from_secs(30));

/// Control protocol version negotiated by `hello`.
pub const PROTOCOL: u32 = 1;
/// Upper bound on one NDJSON line (newline included). Log lines are chunked below this.
pub const MAX_LINE_BYTES: usize = 1 << 20;
/// The largest `logs.max_bytes` a guest honours (raw log bytes per page).
pub const LOGS_MAX_BYTES: u64 = 128 << 10;
/// What one reply's payload (log lines, exec output) may take as JSON, leaving room for the
/// envelope: a guest budgets by *encoded* size, because escaping can grow a raw byte six-fold.
pub const REPLY_BUDGET: usize = MAX_LINE_BYTES - (4 << 10);

/// Bytes `v` takes as compact JSON, counted without building the string.
pub fn encoded_len<T: Serialize + ?Sized>(v: &T) -> usize {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0 += b.len();
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut c = Count(0);
    serde_json::to_writer(&mut c, v).expect("control frames always serialise");
    c.0
}

/// Bytes `c` takes inside a JSON string (serde_json escapes `"`, `\` and C0 controls only).
pub fn json_char_len(c: char) -> usize {
    match c {
        '"' | '\\' | '\u{8}' | '\u{c}' | '\n' | '\r' | '\t' => 2,
        '\0'..='\u{1f}' => 6,
        _ => c.len_utf8(),
    }
}

/// Cuts `s` at a char boundary so that it encodes (quotes included) in at most `budget` bytes;
/// `true` if anything was cut.
pub fn truncate_encoded(s: &mut String, budget: usize) -> bool {
    let mut used = 2;
    for (i, c) in s.char_indices() {
        used += json_char_len(c);
        if used > budget {
            s.truncate(i);
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    #[serde(flatten)]
    pub op: Op,
}

/// Every control operation. A v0.1 guest answers `flush` `unsupported`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    Hello {
        protocol: u32,
    },
    Health,
    Console {
        line: String,
    },
    Logs {
        from: u64,
        max_bytes: u64,
    },
    #[serde(rename = "logs.follow")]
    LogsFollow {
        from: u64,
    },
    /// Makes the guest's memory small before a snapshot. `tidy` also gives back what the JVM's
    /// allocator keeps, and has the kernel put its free memory together and report it to the host in
    /// smaller pieces from then on: where the host's pages are small, what a clone frees goes back.
    Prep {
        gc: bool,
        drop_caches: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        tidy: bool,
    },
    Shutdown {
        timeout_ms: u64,
    },
    Exec {
        argv: Vec<String>,
        timeout_ms: u64,
    },
    /// Removes what a player left in the server dir ([`forget_player_problem`] checks the
    /// fields): `<uuid>.dat` and `.dat_old`, `stats/<uuid>.json` and `advancements/<uuid>.json`
    /// under `<level>/players/` (Paper 26.3) or directly under `<level>/` (`playerdata/…`, older
    /// versions), and the player's `usercache.json` entries. The build
    /// runs it after its warmup join.
    ForgetPlayer {
        level: String,
        uuid: String,
        name: String,
    },
    /// Durable mode only: `propel:flush <nonce>` on the console (every world saved, players
    /// saved, on the main thread), a bounded wait for `[PropelFlush] done <nonce>` in the log,
    /// then `syncfs(2)` of the volume. Without the plugin, or its answer: `save-all flush`, and a wait for
    /// what shows that it is done. `timeout_ms` 0 means [`FLUSH_TIMEOUT`].
    Flush {
        #[serde(default)]
        timeout_ms: u64,
    },
    /// The metadata service's new state ([`crate::mds`]): who the instance is and the client's
    /// metadata, at `version`. The guest keeps it and wakes every long poll. `metadata` over
    /// [`crate::mds::MAX_METADATA_BYTES`] is `bad_request`.
    MdsSet {
        version: u64,
        instance: crate::mds::MdsInstance,
        metadata: Value,
    },
    /// Gives the JVM's random generators new seeds: a clone's go on from its snapshot's state, the
    /// same in each. Answers once they have them, or after [`RENEW_TIMEOUT`]. It doesn't wait for
    /// those that only the server's thread can renew ([`RenewRandomResult::server`]).
    RenewRandom,
    /// Has a Paper or Purpur server keep the chunks up to `radius` away from `player`, and from wherever
    /// players come in at the world's spawn, loaded when it leaves, until another player comes, and answers
    /// once they are ([`HoldChunksResult`]). They are not ticked, so a clone that nobody joins never writes to
    /// them. For the build's warmup join, while it is there.
    HoldChunks {
        player: String,
        radius: u32,
    },
    /// Loads plugins into the server that runs ([`crate::plugins`]): the guest answers
    /// [`Event::Send`], the host then sends the bytes of `files`, and the guest its reply.
    /// `timeout_ms` is the server's, from the last of these bytes on. `in_a_build`: nobody uses the server yet,
    /// so until `prep` or `renew_random` it is looked after as one that starts, and ended if it has too little
    /// memory.
    LoadPlugins {
        files: Vec<crate::plugins::PluginFile>,
        timeout_ms: u64,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        in_a_build: bool,
    },
}

/// How long the guest waits for the JVM's answer to `hold_chunks`: the agent in it gives the server 5 s.
pub const HOLD_TIMEOUT: Duration = Duration::from_secs(7);

/// How long the guest waits for the JVM's answer to `renew_random`. Where the agent in it has to wait
/// for the server's thread, it gives it 5 s before it answers without it.
pub const RENEW_TIMEOUT: Duration = Duration::from_secs(8);

/// The default bound on `flush`'s wait for the plugin's `done` line.
pub const FLUSH_TIMEOUT: Duration = Duration::from_secs(60);

impl Op {
    /// The wire name of the operation.
    pub fn name(&self) -> &'static str {
        match self {
            Op::Hello { .. } => "hello",
            Op::Health => "health",
            Op::Console { .. } => "console",
            Op::Logs { .. } => "logs",
            Op::LogsFollow { .. } => "logs.follow",
            Op::Prep { .. } => "prep",
            Op::Shutdown { .. } => "shutdown",
            Op::Exec { .. } => "exec",
            Op::ForgetPlayer { .. } => "forget_player",
            Op::Flush { .. } => "flush",
            Op::MdsSet { .. } => "mds_set",
            Op::RenewRandom => "renew_random",
            Op::HoldChunks { .. } => "hold_chunks",
            Op::LoadPlugins { .. } => "load_plugins",
        }
    }

    /// Whether it takes more of the connection than one line, and one line back.
    pub fn is_stream(&self) -> bool {
        matches!(self, Op::LogsFollow { .. } | Op::LoadPlugins { .. })
    }
}

/// Error codes a guest can return on the control channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlErrorCode {
    /// Unparseable frame or invalid fields.
    BadRequest,
    /// Unknown op, or one this guest does not serve: `flush` outside durable mode, `load_plugins` in a
    /// server that can't take plugins.
    Unsupported,
    /// `load_plugins` in a server that hasn't the room for these.
    NoRoom,
    /// `hello.protocol` is not one this guest speaks.
    ProtocolMismatch,
    /// The op needs a running JVM and there is none.
    JavaNotRunning,
    /// `exec` on a snapshot built with `debug_exec = false`.
    ExecDisabled,
    /// `flush` failed: the plugin reported an error or never answered, or `syncfs(2)` reported a writeback error.
    FlushFailed,
    Timeout,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlError {
    pub code: ControlErrorCode,
    pub message: String,
}

impl ControlErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            ControlErrorCode::BadRequest => "bad_request",
            ControlErrorCode::Unsupported => "unsupported",
            ControlErrorCode::NoRoom => "no_room",
            ControlErrorCode::ProtocolMismatch => "protocol_mismatch",
            ControlErrorCode::JavaNotRunning => "java_not_running",
            ControlErrorCode::ExecDisabled => "exec_disabled",
            ControlErrorCode::FlushFailed => "flush_failed",
            ControlErrorCode::Timeout => "timeout",
            ControlErrorCode::Internal => "internal",
        }
    }
}

impl fmt::Display for ControlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for ControlError {}

/// A reply frame (`ok` discriminates `result` from `error`).
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Ok { id: u64, result: Value },
    Err { id: u64, error: ControlError },
}

/// Stream event payloads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// One log line: `offset` is where it starts, `next` one past its newline (the raw line may
    /// be longer than `text`, which drops a `\r` and replaces invalid UTF-8).
    Log {
        offset: u64,
        next: u64,
        text: String,
    },
    End,
    /// `load_plugins`: the guest is ready for the files' bytes. The server's log stands at
    /// `log_offset`.
    Send {
        log_offset: u64,
    },
}

/// Any frame a guest sends to the host.
#[derive(Debug, Clone, PartialEq)]
pub enum GuestFrame {
    Reply(Reply),
    Event { id: u64, event: Event },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplyWire {
    id: u64,
    ok: bool,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<ControlError>,
}

/// Keeps a present `"result": null` as `Some(Null)`, so a unit result still satisfies "result iff ok".
fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(d).map(Some)
}

#[derive(Serialize)]
struct EventWire<'a> {
    id: u64,
    #[serde(flatten)]
    event: &'a Event,
}

/// Why a frame could not be decoded. `id` is recovered when the frame was valid JSON with a
/// numeric `id`, so a guest can still address its `bad_request`/`unsupported` reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeError {
    pub id: Option<u64>,
    pub code: ControlErrorCode,
    pub message: String,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "control frame: {}", self.message)
    }
}

impl std::error::Error for DecodeError {}

impl DecodeError {
    /// The reply a guest sends for this decode failure (the reserved id 0 when none was recoverable).
    pub fn to_reply(&self) -> Reply {
        Reply::Err {
            id: self.id.unwrap_or(0),
            error: ControlError {
                code: self.code,
                message: self.message.clone(),
            },
        }
    }
}

const KNOWN_OPS: [&str; 14] = [
    "hello",
    "health",
    "console",
    "logs",
    "logs.follow",
    "prep",
    "shutdown",
    "exec",
    "forget_player",
    "flush",
    "mds_set",
    "renew_random",
    "hold_chunks",
    "load_plugins",
];

/// Whether `name` is a vanilla player name: 1–16 of `A–Z a–z 0–9 _`, so never a target selector,
/// a space or anything else a console line or a path could be bent with.
pub fn is_player_name(name: &str) -> bool {
    (1..=16).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// What is wrong with a `forget_player` request, if anything: `level` must be one directory name
/// (no `/`, not `.` or `..`, so nothing outside the server dir is touched), `uuid` the canonical
/// lowercase hyphenated form, `name` a vanilla player name (1–16 of `A–Z a–z 0–9 _`).
pub fn forget_player_problem(level: &str, uuid: &str, name: &str) -> Option<String> {
    if level.is_empty() || level == "." || level == ".." || level.len() > 255 || level.contains(['/', '\0']) {
        return Some(format!("level {level:?} must be one directory name"));
    }
    let hex = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    let groups: Vec<&str> = uuid.split('-').collect();
    let shape_ok = groups.iter().map(|g| g.len()).eq([8, 4, 4, 4, 12]);
    if !shape_ok || !groups.iter().all(|g| hex(g)) {
        return Some(format!("uuid {uuid:?} is not a lowercase hyphenated UUID"));
    }
    if !is_player_name(name) {
        return Some(format!("name {name:?} is not a player name"));
    }
    None
}

fn bad(id: Option<u64>, message: impl Into<String>) -> DecodeError {
    DecodeError {
        id,
        code: ControlErrorCode::BadRequest,
        message: message.into(),
    }
}

fn check_line(line: &str) -> Result<&str, DecodeError> {
    if line.len() > MAX_LINE_BYTES {
        return Err(bad(None, format!("frame exceeds {MAX_LINE_BYTES} bytes")));
    }
    let line = line.strip_suffix('\n').unwrap_or(line);
    if line.contains('\n') {
        return Err(bad(None, "embedded newline"));
    }
    Ok(line)
}

/// Serialises one frame as a single NDJSON line (compact JSON never contains a raw newline).
fn line_of<T: Serialize>(v: &T) -> String {
    let mut s = serde_json::to_string(v).expect("control frames always serialise");
    s.push('\n');
    s
}

impl Request {
    pub fn encode(&self) -> String {
        line_of(self)
    }

    /// Two-stage decode so an unknown op from a newer host is answered `unsupported` (with its
    /// id) rather than as an anonymous parse failure.
    pub fn decode(line: &str) -> Result<Self, DecodeError> {
        let line = check_line(line)?;
        let v: Value = serde_json::from_str(line).map_err(|e| bad(None, format!("invalid JSON: {e}")))?;
        let obj = v.as_object().ok_or_else(|| bad(None, "frame is not an object"))?;
        let id = obj.get("id").and_then(Value::as_u64);
        let Some(id) = id else {
            return Err(bad(None, "missing or non-u64 id"));
        };
        let op = obj
            .get("op")
            .and_then(Value::as_str)
            .ok_or_else(|| bad(Some(id), "missing op"))?
            .to_owned();
        if !KNOWN_OPS.contains(&op.as_str()) {
            return Err(DecodeError {
                id: Some(id),
                code: ControlErrorCode::Unsupported,
                message: format!("unknown op {op:?}"),
            });
        }
        serde_json::from_value(v).map_err(|e| bad(Some(id), format!("invalid {op} request: {e}")))
    }
}

impl Reply {
    pub fn ok<T: Serialize>(id: u64, result: &T) -> Self {
        Reply::Ok {
            id,
            result: serde_json::to_value(result).expect("results always serialise"),
        }
    }

    pub fn err(id: u64, code: ControlErrorCode, message: impl Into<String>) -> Self {
        Reply::Err {
            id,
            error: ControlError {
                code,
                message: message.into(),
            },
        }
    }

    pub fn id(&self) -> u64 {
        match self {
            Reply::Ok { id, .. } | Reply::Err { id, .. } => *id,
        }
    }

    pub fn encode(&self) -> String {
        line_of(&match self {
            Reply::Ok { id, result } => ReplyWire {
                id: *id,
                ok: true,
                result: Some(result.clone()),
                error: None,
            },
            Reply::Err { id, error } => ReplyWire {
                id: *id,
                ok: false,
                result: None,
                error: Some(error.clone()),
            },
        })
    }

    /// Deserialises a successful result into its typed form, or returns the guest's error.
    pub fn into_result<T: serde::de::DeserializeOwned>(self) -> Result<T, ControlError> {
        match self {
            Reply::Ok { result, .. } => serde_json::from_value(result).map_err(|e| ControlError {
                code: ControlErrorCode::Internal,
                message: format!("unexpected result shape: {e}"),
            }),
            Reply::Err { error, .. } => Err(error),
        }
    }
}

impl GuestFrame {
    pub fn encode(&self) -> String {
        match self {
            GuestFrame::Reply(r) => r.encode(),
            GuestFrame::Event { id, event } => line_of(&EventWire { id: *id, event }),
        }
    }

    pub fn decode(line: &str) -> Result<Self, DecodeError> {
        let line = check_line(line)?;
        let mut v: Value = serde_json::from_str(line).map_err(|e| bad(None, format!("invalid JSON: {e}")))?;
        let obj = v
            .as_object_mut()
            .ok_or_else(|| bad(None, "frame is not an object"))?;
        let id = obj
            .get("id")
            .and_then(Value::as_u64)
            .ok_or_else(|| bad(None, "missing or non-u64 id"))?;
        if obj.contains_key("event") {
            obj.remove("id");
            let event =
                serde_json::from_value(v).map_err(|e| bad(Some(id), format!("invalid event: {e}")))?;
            return Ok(GuestFrame::Event { id, event });
        }
        let w: ReplyWire =
            serde_json::from_value(v).map_err(|e| bad(Some(id), format!("invalid reply: {e}")))?;
        match (w.ok, w.result, w.error) {
            (true, Some(result), None) => Ok(GuestFrame::Reply(Reply::Ok { id, result })),
            (false, None, Some(error)) => Ok(GuestFrame::Reply(Reply::Err { id, error })),
            _ => Err(bad(Some(id), "reply must carry result iff ok, error iff !ok")),
        }
    }
}

// ---- typed results -------------------------------------------------------------------------

/// Lifecycle of the JVM child of PID 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JavaState {
    NotStarted,
    Running,
    Exited,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JavaStatus {
    pub pid: Option<u32>,
    pub state: JavaState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}

/// Which boot the guest is in (kernel cmdline `propel.mode=`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestMode {
    Bake,
    Run,
    /// A persistent volume mounted read-write at the server dir (no overlay).
    Durable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloResult {
    pub protocol: u32,
    pub init_version: String,
    pub mode: GuestMode,
    pub java: JavaStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemInfo {
    pub total: u64,
    pub free: u64,
    pub available: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthResult {
    pub uptime_ms: u64,
    pub java: JavaStatus,
    pub mem: MemInfo,
    pub ov_upper_bytes: u64,
    /// Durable mode: why a [`Op::Flush`] can't succeed now, whatever the server does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsaveable: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsoleResult {
    /// Log offset *before* the console write: the host streams from here.
    pub log_offset: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogLine {
    pub offset: u64,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogsResult {
    pub lines: Vec<LogLine>,
    pub next: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepResult {
    pub gc_ms: u64,
    pub drop_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlushResult {
    /// From the console write to the plugin's `done` line, or what goes for it.
    pub flush_ms: u64,
    pub sync_ms: u64,
    /// How the server's state reached the disk (`plugin`: `propel:flush`, then `syncfs(2)`; `save-all`: the
    /// server's own `save-all flush`).
    pub mechanism: String,
    /// Why it wasn't in the way this server software is usually saved, and by what it is known to be.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instead: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShutdownResult {
    pub exit_code: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForgetPlayerResult {
    /// What was removed, relative to the server dir (`usercache.json` when entries went).
    pub removed: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MdsSetResult {
    /// The version the guest now serves.
    pub version: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenewRandomResult {
    /// `Random`s and `SecureRandom`s that had chosen their own seed.
    pub generators: u64,
    /// Threads, for their `ThreadLocalRandom`.
    pub threads: u64,
    /// Minecraft's own generators: `renewed`, `queued` (the entities' is, and the server's thread will
    /// come to the others), `none` (not a server whose are known), `busy` (its thread hasn't come to
    /// any yet, but will) or `failed: …`.
    pub server: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldChunksResult {
    pub chunks: u32,
    /// How many of them are loaded now. The server goes on with the rest.
    pub loaded: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecResult {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn all_ops() -> Vec<(Op, Value)> {
        vec![
            (
                Op::Hello { protocol: 1 },
                json!({"id":1,"op":"hello","protocol":1}),
            ),
            (Op::Health, json!({"id":1,"op":"health"})),
            (
                Op::Console {
                    line: "lp creategroup x".into(),
                },
                json!({"id":1,"op":"console","line":"lp creategroup x"}),
            ),
            (
                Op::Logs {
                    from: 10,
                    max_bytes: 4096,
                },
                json!({"id":1,"op":"logs","from":10,"max_bytes":4096}),
            ),
            (
                Op::LogsFollow { from: 3 },
                json!({"id":1,"op":"logs.follow","from":3}),
            ),
            (
                Op::Prep {
                    gc: true,
                    drop_caches: false,
                    tidy: false,
                },
                json!({"id":1,"op":"prep","gc":true,"drop_caches":false}),
            ),
            (
                Op::Prep {
                    gc: true,
                    drop_caches: true,
                    tidy: true,
                },
                json!({"id":1,"op":"prep","gc":true,"drop_caches":true,"tidy":true}),
            ),
            (
                Op::Shutdown { timeout_ms: 30000 },
                json!({"id":1,"op":"shutdown","timeout_ms":30000}),
            ),
            (
                Op::Exec {
                    argv: vec!["cat".into(), "/proc/meminfo".into()],
                    timeout_ms: 5000,
                },
                json!({"id":1,"op":"exec","argv":["cat","/proc/meminfo"],"timeout_ms":5000}),
            ),
            (
                Op::ForgetPlayer {
                    level: "world".into(),
                    uuid: "0f8a9e7c-1b2d-3e4f-8a9b-0c1d2e3f4a5b".into(),
                    name: "PropelWarmup".into(),
                },
                json!({"id":1,"op":"forget_player","level":"world",
                       "uuid":"0f8a9e7c-1b2d-3e4f-8a9b-0c1d2e3f4a5b","name":"PropelWarmup"}),
            ),
            (
                Op::Flush { timeout_ms: 5000 },
                json!({"id":1,"op":"flush","timeout_ms":5000}),
            ),
            (
                Op::MdsSet {
                    version: 2,
                    instance: crate::mds::MdsInstance {
                        id: "ins_1".into(),
                        name: None,
                        snapshot: "snp_1".into(),
                        snapshot_name: Some("lobby".into()),
                        slot: Some(3),
                        created_at: "2026-12-12T00:00:00Z".into(),
                    },
                    metadata: json!({"match": 7}),
                },
                json!({"id":1,"op":"mds_set","version":2,
                       "instance":{"id":"ins_1","name":null,"snapshot":"snp_1","snapshot_name":"lobby",
                                   "slot":3,"created_at":"2026-12-12T00:00:00Z"},
                       "metadata":{"match":7}}),
            ),
            (Op::RenewRandom, json!({"id":1,"op":"renew_random"})),
            (
                Op::HoldChunks {
                    player: "PropelWarmup".into(),
                    radius: 3,
                },
                json!({"id":1,"op":"hold_chunks","player":"PropelWarmup","radius":3}),
            ),
            (
                Op::LoadPlugins {
                    files: vec![crate::plugins::PluginFile {
                        dest: "plugins/A.jar".into(),
                        bytes: 9,
                        sha256: "ab".repeat(32),
                    }],
                    timeout_ms: 60_000,
                    in_a_build: true,
                },
                json!({"id":1,"op":"load_plugins","timeout_ms":60_000,"in_a_build":true,
                       "files":[{"dest":"plugins/A.jar","bytes":9,"sha256":"ab".repeat(32)}]}),
            ),
        ]
    }

    #[test]
    fn every_op_has_the_spec_wire_shape_and_round_trips() {
        let ops = all_ops();
        let named: std::collections::BTreeSet<_> = ops.iter().map(|(op, _)| op.name()).collect();
        assert_eq!(named.len(), KNOWN_OPS.len());
        for (op, wire) in ops {
            assert!(KNOWN_OPS.contains(&op.name()));
            let req = Request {
                id: 1,
                op: op.clone(),
            };
            let line = req.encode();
            assert!(line.ends_with('\n') && line.matches('\n').count() == 1);
            assert_eq!(
                serde_json::from_str::<Value>(&line).unwrap(),
                wire,
                "{}",
                op.name()
            );
            assert_eq!(Request::decode(&line).unwrap(), req);
            assert_eq!(Request::decode(line.trim_end()).unwrap(), req);
            assert_eq!(
                op.is_stream(),
                ["logs.follow", "load_plugins"].contains(&op.name())
            );
        }
    }

    #[test]
    fn unknown_op_is_unsupported_with_its_id() {
        let e = Request::decode(r#"{"id":9,"op":"hibernate"}"#).unwrap_err();
        assert_eq!(e.id, Some(9));
        assert_eq!(e.code, ControlErrorCode::Unsupported);
        assert_eq!(
            e.to_reply().encode(),
            "{\"id\":9,\"ok\":false,\"error\":{\"code\":\"unsupported\",\"message\":\"unknown op \\\"hibernate\\\"\"}}\n"
        );
    }

    #[test]
    fn malformed_requests_are_bad_request() {
        let huge = format!(
            "{{\"id\":1,\"op\":\"console\",\"line\":\"{}\"}}",
            "x".repeat(MAX_LINE_BYTES)
        );
        let cases: [(&str, Option<u64>); 9] = [
            ("not json", None),
            ("[1,2]", None),
            (r#"{"op":"health"}"#, None),
            (r#"{"id":-1,"op":"health"}"#, None),
            (r#"{"id":"1","op":"health"}"#, None),
            (r#"{"id":4}"#, Some(4)),
            (r#"{"id":5,"op":"logs","from":1}"#, Some(5)),
            (r#"{"id":6,"op":"console","line":7}"#, Some(6)),
            ("{\"id\":1,\"op\":\"health\"}\n{\"id\":2,\"op\":\"health\"}", None),
        ];
        for (line, id) in cases {
            let e = Request::decode(line).unwrap_err();
            assert_eq!((e.id, e.code), (id, ControlErrorCode::BadRequest), "{line}");
            assert!(e.to_string().starts_with("control frame: "));
            assert_eq!(e.to_reply().id(), id.unwrap_or(0));
        }
        assert_eq!(
            Request::decode(&huge).unwrap_err().code,
            ControlErrorCode::BadRequest
        );
    }

    #[test]
    fn replies_round_trip_and_type_their_results() {
        let hello = HelloResult {
            protocol: PROTOCOL,
            init_version: "0.1.0".into(),
            mode: GuestMode::Run,
            java: JavaStatus {
                pid: Some(212),
                state: JavaState::Running,
                exit_code: None,
            },
        };
        let r = Reply::ok(1, &hello);
        assert_eq!(
            serde_json::from_str::<Value>(&r.encode()).unwrap(),
            json!({"id":1,"ok":true,"result":{"protocol":1,"init_version":"0.1.0","mode":"run",
                "java":{"pid":212,"state":"running"}}})
        );
        assert_eq!(GuestFrame::Reply(r.clone()).encode(), r.encode());
        let GuestFrame::Reply(back) = GuestFrame::decode(&r.encode()).unwrap() else {
            panic!()
        };
        assert_eq!(back, r);
        assert_eq!(back.into_result::<HelloResult>().unwrap(), hello);

        let e = Reply::err(
            2,
            ControlErrorCode::ExecDisabled,
            "snapshot built with debug_exec=false",
        );
        assert_eq!(e.id(), 2);
        let GuestFrame::Reply(back) = GuestFrame::decode(&e.encode()).unwrap() else {
            panic!()
        };
        let err = back.into_result::<ExecResult>().unwrap_err();
        assert_eq!(err.code, ControlErrorCode::ExecDisabled);
        assert_eq!(
            err.to_string(),
            "exec_disabled: snapshot built with debug_exec=false"
        );

        // A result with the wrong shape is reported, not silently defaulted.
        let wrong = Reply::ok(3, &json!({"nope": 1}))
            .into_result::<PrepResult>()
            .unwrap_err();
        assert_eq!(wrong.code, ControlErrorCode::Internal);

        // A unit result encodes as `"result":null` and must decode back.
        let unit = Reply::ok(4, &());
        assert_eq!(unit.encode(), "{\"id\":4,\"ok\":true,\"result\":null}\n");
        assert_eq!(
            GuestFrame::decode(&unit.encode()).unwrap(),
            GuestFrame::Reply(unit)
        );
    }

    #[test]
    fn every_error_code_displays_its_wire_name() {
        for code in [
            ControlErrorCode::BadRequest,
            ControlErrorCode::Unsupported,
            ControlErrorCode::NoRoom,
            ControlErrorCode::ProtocolMismatch,
            ControlErrorCode::JavaNotRunning,
            ControlErrorCode::ExecDisabled,
            ControlErrorCode::FlushFailed,
            ControlErrorCode::Timeout,
            ControlErrorCode::Internal,
        ] {
            assert_eq!(serde_json::to_value(code).unwrap(), json!(code.as_str()));
        }
    }

    #[test]
    fn every_typed_result_round_trips() {
        fn rt<T: Serialize + serde::de::DeserializeOwned + PartialEq + fmt::Debug>(v: T) {
            assert_eq!(Reply::ok(1, &v).into_result::<T>().unwrap(), v);
        }
        rt(HealthResult {
            uptime_ms: 1,
            java: JavaStatus {
                pid: None,
                state: JavaState::Exited,
                exit_code: Some(137),
            },
            mem: MemInfo {
                total: 2,
                free: 1,
                available: 1,
            },
            ov_upper_bytes: 4096,
            unsaveable: Some("the volume is full".into()),
        });
        rt(ConsoleResult { log_offset: 99 });
        rt(LogsResult {
            lines: vec![LogLine {
                offset: 0,
                text: "[Server thread/INFO]: Done (1.2s)!".into(),
            }],
            next: 35,
        });
        rt(PrepResult {
            gc_ms: 312,
            drop_ms: 40,
        });
        rt(ShutdownResult { exit_code: 0 });
        rt(MdsSetResult { version: 3 });
        rt(RenewRandomResult {
            generators: 120,
            threads: 46,
            server: "renewed".into(),
        });
        rt(ForgetPlayerResult {
            removed: vec!["world/playerdata/x.dat".into(), "usercache.json".into()],
        });
        rt(ExecResult {
            status: 0,
            stdout: "ok\n".into(),
            stderr: String::new(),
        });
        rt(JavaStatus {
            pid: None,
            state: JavaState::NotStarted,
            exit_code: None,
        });
        rt(GuestMode::Bake);
        rt(GuestMode::Durable);
        rt(FlushResult {
            flush_ms: 120,
            sync_ms: 3,
            mechanism: "plugin".into(),
            instead: None,
        });
        use crate::plugins::{LoadPluginsResult, Loaded, LoadedPlugin, NotLoaded, Shared};
        rt(LoadPluginsResult::Loaded(Loaded {
            plugins: vec![LoadedPlugin {
                name: "LuckPerms".into(),
                version: "5.5.71".into(),
            }],
            problems: vec!["[LuckPerms] no database".into()],
            shared: vec![Shared {
                command: "ext".into(),
                has: String::new(),
                of: [("A".into(), "declared".into())].into(),
            }],
            unlike: vec![],
            off: vec![],
            busy: vec!["A".into()],
            load_ms: 840,
        }));
        rt(LoadPluginsResult::NotLoaded(NotLoaded {
            why: "A needs B, which isn't there".into(),
            plugin: Some("A".into()),
            changed: false,
            theirs: true,
        }));
    }

    #[test]
    fn flush_timeout_defaults_to_zero_on_the_wire() {
        let r = Request::decode(r#"{"id":4,"op":"flush"}"#).unwrap();
        assert_eq!(r.op, Op::Flush { timeout_ms: 0 });
    }

    #[test]
    fn forget_player_fields_are_confined() {
        let (u, n) = ("0f8a9e7c-1b2d-3e4f-8a9b-0c1d2e3f4a5b", "PropelWarmup");
        assert_eq!(forget_player_problem("world", u, n), None);
        assert_eq!(forget_player_problem("my world.v2", u, "a_B9"), None);
        for level in ["", ".", "..", "a/b", "/abs", "../x", "x\0", &"w".repeat(256)] {
            let p = forget_player_problem(level, u, n).unwrap();
            assert!(p.starts_with("level "), "{level:?}: {p}");
        }
        for uuid in [
            "",
            "0F8A9E7C-1B2D-3E4F-8A9B-0C1D2E3F4A5B",
            "0f8a9e7c1b2d3e4f8a9b0c1d2e3f4a5b",
            "0f8a9e7c-1b2d-3e4f-8a9b-0c1d2e3f4a5g",
            "0f8a9e7c-1b2d-3e4f-8a9b-0c1d2e3f4a5",
            "../../../../etc/passwd-x-x-x-x",
        ] {
            let p = forget_player_problem("world", uuid, n).unwrap();
            assert!(p.starts_with("uuid "), "{uuid:?}: {p}");
        }
        for name in ["", "a-b", "x/y", "seventeen_chars_x", "é"] {
            let p = forget_player_problem("world", u, name).unwrap();
            assert!(p.starts_with("name "), "{name:?}: {p}");
        }
    }

    #[test]
    fn stream_events_round_trip() {
        let log = GuestFrame::Event {
            id: 7,
            event: Event::Log {
                offset: 120,
                next: 124,
                text: "hi".into(),
            },
        };
        assert_eq!(
            log.encode(),
            "{\"id\":7,\"event\":\"log\",\"offset\":120,\"next\":124,\"text\":\"hi\"}\n"
        );
        assert_eq!(GuestFrame::decode(&log.encode()).unwrap(), log);
        let end = GuestFrame::Event {
            id: 7,
            event: Event::End,
        };
        assert_eq!(end.encode(), "{\"id\":7,\"event\":\"end\"}\n");
        let send = GuestFrame::Event {
            id: 7,
            event: Event::Send { log_offset: 9 },
        };
        assert_eq!(send.encode(), "{\"id\":7,\"event\":\"send\",\"log_offset\":9}\n");
        assert_eq!(GuestFrame::decode(&send.encode()).unwrap(), send);
        assert_eq!(GuestFrame::decode(&end.encode()).unwrap(), end);
    }

    #[test]
    fn encoded_sizes_match_serde_json() {
        let mut probe: Vec<char> = (0u8..0x80).map(char::from).collect();
        probe.extend(['\u{7f}', 'é', '€', '\u{fffd}', '😀']);
        for c in probe {
            assert_eq!(json_char_len(c) + 2, encoded_len(&c.to_string()), "{:?}", c);
        }
        let line = LogLine {
            offset: 12,
            text: "a\0\"b".into(),
        };
        assert_eq!(encoded_len(&line), serde_json::to_string(&line).unwrap().len());
        let mut s = "ab\0c".to_owned();
        assert!(!truncate_encoded(&mut s, 11));
        assert!(truncate_encoded(&mut s, 10));
        assert_eq!(s, "ab\0");
        assert!(truncate_encoded(&mut s, 9));
        assert_eq!(s, "ab", "an escape is never split");
        let mut s = "é€".to_owned();
        assert!(truncate_encoded(&mut s, 6));
        assert_eq!(s, "é", "cuts at a char boundary");
    }

    #[test]
    fn malformed_guest_frames_are_rejected() {
        for bad in [
            "nope",
            "1",
            r#"{"ok":true,"result":{}}"#,
            r#"{"id":1,"event":"mystery"}"#,
            r#"{"id":1,"ok":true}"#,
            r#"{"id":1,"ok":false}"#,
            r#"{"id":1,"ok":true,"result":{},"error":{"code":"internal","message":""}}"#,
            r#"{"id":1,"ok":false,"result":{}}"#,
            r#"{"id":1,"ok":true,"result":{},"extra":1}"#,
            r#"{"id":1,"ok":false,"error":{"code":"weird","message":""}}"#,
        ] {
            assert!(GuestFrame::decode(bad).is_err(), "{bad}");
        }
    }
}
