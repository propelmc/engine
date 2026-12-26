//! [`PropelError`]: every failure Propel reports, with its stable wire code, HTTP status (spec
//! §5.2) and CLI exit code (§5.1). The mapping itself lives on [`ErrorCode`] so a client can
//! derive the exit code from an error body it received over the wire.

use propel_proto::api::IneligibleReason;
use propel_proto::error::DEFAULT_RETRY_AFTER_S;
use propel_proto::{ErrorBody, ErrorCode, ErrorObject};
use serde_json::{Value, json};

/// `Retry-After` of a [`PropelError::ServerBusy`]: what keeps a server busy for that long rarely ends in
/// a second.
const BUSY_RETRY_AFTER_S: u32 = 30;

pub type Result<T, E = PropelError> = std::result::Result<T, E>;

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum PropelError {
    #[error("internal error: {0}")]
    Internal(String),

    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    /// One entry per problem, each `"<toml path>: <what is wrong>"`.
    #[error("invalid recipe {}: {}", .path.as_deref().unwrap_or("<inline>"), .problems.join("; "))]
    RecipeInvalid {
        path: Option<String>,
        problems: Vec<String>,
    },

    #[error("propel daemon unreachable at {host}: {message}")]
    DaemonUnreachable { host: String, message: String },

    #[error("version mismatch: client build {client}, daemon build {daemon}{}", .remedy.as_deref().map(|r| format!("; {r}")).unwrap_or_default())]
    VersionMismatch {
        client: String,
        daemon: String,
        remedy: Option<String>,
    },

    /// The daemon's TCP listener refused the request's API token (missing or wrong).
    #[error("unauthorized: {message}")]
    Unauthorized { message: String },

    #[error("timed out after {} waiting for {what}", human_ms(*.after_ms))]
    Timeout { what: String, after_ms: u64 },

    #[error("expectation {expect:?} not matched")]
    ExpectNotMatched { expect: String, lines: Vec<String> },

    #[error("{kind} {id:?} not found")]
    NotFound { kind: String, id: String },

    #[error("{kind} {id:?} is in use by {}", .dependents.join(", "))]
    InUse {
        kind: String,
        id: String,
        dependents: Vec<String>,
    },

    #[error("name {name:?} is already taken")]
    NameConflict { name: String },

    #[error("snapshot {id} is stale on this host ({})", mismatch_list(.reasons))]
    SnapshotStale {
        id: String,
        reasons: Vec<IneligibleReason>,
    },

    #[error("snapshot {id} is not supported by this build ({})", mismatch_list(.reasons))]
    UnsupportedSnapshot {
        id: String,
        reasons: Vec<IneligibleReason>,
    },

    #[error("capacity exhausted: {resource} {}", shortfall(.unit, *.need, *.available))]
    CapacityExhausted {
        resource: String,
        /// What `need` and `available` count (`pages`, `MiB`, `slots`, …); empty for none.
        unit: String,
        need: u64,
        available: u64,
        retry_after_s: u32,
    },

    #[error("environment unsupported: {message}{}", .remedy.as_deref().map(|r| format!("; {r}")).unwrap_or_default())]
    EnvUnsupported { message: String, remedy: Option<String> },

    #[error("{feature} is not implemented in this build{}", .available_in.as_deref().map(|m| format!(" (planned: {m})")).unwrap_or_default())]
    NotImplemented {
        feature: String,
        available_in: Option<String>,
    },

    #[error("boot failed: {message}")]
    BootFailed { message: String, log_tail: Vec<String> },

    #[error("restore failed: {message}")]
    RestoreFailed { message: String, log_tail: Vec<String> },

    #[error("guest crashed: {message}")]
    GuestCrashed { message: String, log_tail: Vec<String> },

    #[error("clock step failed: {message}")]
    StepFailed { message: String },

    #[error("KVM entry failed (KVM_EXIT_FAIL_ENTRY); retryable: {message}")]
    InfraKvmEntryFailed { message: String },

    #[error("download of {url} failed: {message}")]
    DownloadFailed { url: String, message: String },

    /// What a volume-backed (durable) instance can't do, or a `hibernate` of one that isn't:
    /// `reason` says which and what to do instead.
    #[error("instance {id}: {reason}")]
    DurableIneligible { id: String, reason: String },

    #[error("flush failed: {message}")]
    FlushFailed { message: String },

    /// A remote memory tier failed past its bounded retries (or its index or vmstate before the
    /// VM was forked); `chunk` names the 2 MiB page when one did.
    #[error("remote fetch failed: {message}")]
    RemoteFetchFailed { message: String, chunk: Option<u64> },

    /// The object store failed a push, pull, lease or remote prune.
    #[error("remote store failed: {message}")]
    RemoteStoreFailed { message: String },

    /// What the server of instance `id` didn't do in time before its memory would have been saved
    /// ([`crate::vm::settle`]).
    #[error("instance {id} is busy: its server didn't {what} within {}; it runs on, try again later", human_ms(*.after_ms))]
    ServerBusy { id: String, what: String, after_ms: u64 },
    /// A running server didn't take the plugins it was given ([`crate::late_plugins`]).
    #[error("plugins failed to load: {message}")]
    PluginLoadFailed { message: String, log_tail: Vec<String> },

    /// An error another Propel process reported over the wire (an instance holder; the daemon
    /// in M4), kept verbatim: its code, message, retryability and details.
    #[error("{}", .0.message)]
    Reported(ErrorObject),
}

/// `after_ms` as a person reads it: `500 ms`, `2.5 s`, `30 s`, `2 min`, `1 min 30 s`.
pub fn human_ms(ms: u64) -> String {
    match ms {
        0..1_000 => format!("{ms} ms"),
        1_000..60_000 if ms.is_multiple_of(1_000) => format!("{} s", ms / 1_000),
        1_000..60_000 => format!("{:.1} s", ms as f64 / 1e3),
        _ => {
            let (m, s) = (ms / 60_000, (ms % 60_000) / 1_000);
            if s == 0 {
                format!("{m} min")
            } else {
                format!("{m} min {s} s")
            }
        }
    }
}

/// What a capacity refusal is short of: `needs 4624 MiB, 1280 MiB available`. Hugepages are said
/// in MiB, as memory is everywhere else a person reads of it.
pub fn shortfall(unit: &str, need: u64, available: u64) -> String {
    let (unit, need, available) = match unit {
        "pages" => (
            "MiB",
            need.saturating_mul(crate::backing::HUGEPAGE_MIB),
            available.saturating_mul(crate::backing::HUGEPAGE_MIB),
        ),
        u => (u, need, available),
    };
    format!(
        "needs {need}{}, {available}{} available",
        unit_suffix(unit, need),
        unit_suffix(unit, available)
    )
}

/// ` <unit>` after a count of `n`: singular for one of a counted thing ("1 slot", "1 page"),
/// never for a measure ("1 MiB").
fn unit_suffix(unit: &str, n: u64) -> String {
    match unit {
        "" => String::new(),
        u if n == 1 && u != "MiB" => format!(" {}", u.strip_suffix('s').unwrap_or(u)),
        u => format!(" {u}"),
    }
}

fn mismatch_list(reasons: &[IneligibleReason]) -> String {
    reasons
        .iter()
        .map(|r| r.field.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// A capacity refusal's `resource` with `why` in its parentheses (after a `; ` when something is
/// there already): the numbers follow the resource, so whatever explains it stays inside them.
pub fn noted(resource: &str, why: impl std::fmt::Display) -> String {
    match resource.strip_suffix(')') {
        Some(open) => format!("{open}; {why})"),
        None => format!("{resource} ({why})"),
    }
}

impl PropelError {
    /// A capacity refusal whose resource also says `why` ([`noted`]); any other error as it is.
    pub fn noting(mut self, why: impl std::fmt::Display) -> PropelError {
        if let PropelError::CapacityExhausted { resource, .. } = &mut self {
            *resource = noted(resource, why);
        }
        self
    }

    /// Its message without the `capacity exhausted: ` of a refusal, to be quoted in another's.
    pub fn shortage(&self) -> String {
        let s = self.to_string();
        s.strip_prefix("capacity exhausted: ").unwrap_or(&s).to_owned()
    }

    pub fn code(&self) -> ErrorCode {
        match self {
            PropelError::Internal(_) => ErrorCode::Internal,
            PropelError::InvalidArgument(_) => ErrorCode::InvalidArgument,
            PropelError::RecipeInvalid { .. } => ErrorCode::RecipeInvalid,
            PropelError::DaemonUnreachable { .. } => ErrorCode::DaemonUnreachable,
            PropelError::VersionMismatch { .. } => ErrorCode::VersionMismatch,
            PropelError::Unauthorized { .. } => ErrorCode::Unauthorized,
            PropelError::Timeout { .. } => ErrorCode::Timeout,
            PropelError::ExpectNotMatched { .. } => ErrorCode::ExpectNotMatched,
            PropelError::NotFound { .. } => ErrorCode::NotFound,
            PropelError::InUse { .. } => ErrorCode::InUse,
            PropelError::NameConflict { .. } => ErrorCode::NameConflict,
            PropelError::SnapshotStale { .. } => ErrorCode::SnapshotStale,
            PropelError::UnsupportedSnapshot { .. } => ErrorCode::UnsupportedSnapshot,
            PropelError::CapacityExhausted { .. } => ErrorCode::CapacityExhausted,
            PropelError::EnvUnsupported { .. } => ErrorCode::EnvUnsupported,
            PropelError::NotImplemented { .. } => ErrorCode::NotImplemented,
            PropelError::BootFailed { .. } => ErrorCode::BootFailed,
            PropelError::RestoreFailed { .. } => ErrorCode::RestoreFailed,
            PropelError::GuestCrashed { .. } => ErrorCode::GuestCrashed,
            PropelError::StepFailed { .. } => ErrorCode::StepFailed,
            PropelError::InfraKvmEntryFailed { .. } => ErrorCode::InfraKvmEntryFailed,
            PropelError::DownloadFailed { .. } => ErrorCode::DownloadFailed,
            PropelError::DurableIneligible { .. } => ErrorCode::DurableIneligible,
            PropelError::FlushFailed { .. } => ErrorCode::FlushFailed,
            PropelError::RemoteFetchFailed { .. } => ErrorCode::RemoteFetchFailed,
            PropelError::RemoteStoreFailed { .. } => ErrorCode::RemoteStoreFailed,
            PropelError::ServerBusy { .. } => ErrorCode::ServerBusy,
            PropelError::PluginLoadFailed { .. } => ErrorCode::PluginLoadFailed,
            PropelError::Reported(o) => o.code,
        }
    }

    pub fn http_status(&self) -> u16 {
        self.code().http_status()
    }

    pub fn exit_code(&self) -> u8 {
        self.code().exit_code()
    }

    pub fn retryable(&self) -> bool {
        match self {
            PropelError::Reported(o) => o.retryable,
            e => e.code().retryable(),
        }
    }

    /// `Retry-After` seconds for 503 responses.
    pub fn retry_after_s(&self) -> Option<u32> {
        match self {
            PropelError::CapacityExhausted { retry_after_s, .. } => Some(*retry_after_s),
            PropelError::ServerBusy { .. } => Some(BUSY_RETRY_AFTER_S),
            PropelError::Reported(o) if o.code.sends_retry_after() => Some(
                o.details
                    .as_ref()
                    .and_then(|d| d.get("retry_after_s"))
                    .and_then(Value::as_u64)
                    .map_or(DEFAULT_RETRY_AFTER_S, |s| s.min(u64::from(u32::MAX)) as u32),
            ),
            e if e.code().sends_retry_after() => Some(DEFAULT_RETRY_AFTER_S),
            _ => None,
        }
    }

    /// Structured `error.details`. Of an error that is a server's lack of memory, and of one that came after such
    /// a lack, they say so (`lacked_memory`), and whichever log they have, its lines of the server are there once
    /// more on their own (`server_log`).
    pub fn details(&self) -> Option<Value> {
        let own = self.own_details();
        if matches!(self, PropelError::Reported(_)) {
            return own;
        }
        let mut all = own.unwrap_or_else(|| json!({}));
        let lines = all["log_tail"].as_array().into_iter().flatten();
        let servers = lines.filter_map(|l| l.as_str()?.strip_prefix(crate::boot::OF_SERVER));
        let servers: Vec<_> = servers.map(str::to_owned).collect();
        if !servers.is_empty() {
            all["server_log"] = json!(servers);
        }
        if crate::boot::asks_for_memory(self) {
            all["lacked_memory"] = json!(true);
        }
        Some(all).filter(|d| d.as_object().is_none_or(|d| !d.is_empty()))
    }

    fn own_details(&self) -> Option<Value> {
        let tail = |t: &Vec<String>| (!t.is_empty()).then(|| json!({ "log_tail": t }));
        match self {
            PropelError::Internal(_)
            | PropelError::InvalidArgument(_)
            | PropelError::Unauthorized { .. }
            | PropelError::StepFailed { .. }
            | PropelError::FlushFailed { .. }
            | PropelError::RemoteStoreFailed { .. }
            | PropelError::InfraKvmEntryFailed { .. } => None,
            PropelError::RemoteFetchFailed { chunk, .. } => chunk.map(|c| json!({ "chunk": c })),
            PropelError::DurableIneligible { id, reason } => {
                Some(json!({ "instance": id, "reason": reason }))
            }
            PropelError::RecipeInvalid { path, problems } => {
                Some(json!({ "path": path, "problems": problems }))
            }
            PropelError::DaemonUnreachable { host, .. } => Some(json!({ "host": host })),
            PropelError::VersionMismatch {
                client,
                daemon,
                remedy,
            } => Some(match remedy {
                Some(r) => json!({ "client": client, "daemon": daemon, "remedy": r }),
                None => json!({ "client": client, "daemon": daemon }),
            }),
            PropelError::Timeout { what, after_ms } => Some(json!({ "what": what, "after_ms": after_ms })),
            PropelError::ExpectNotMatched { expect, lines } => {
                Some(json!({ "expect": expect, "lines": lines }))
            }
            PropelError::NotFound { kind, id } => Some(json!({ "kind": kind, "id": id })),
            PropelError::InUse { kind, id, dependents } => {
                Some(json!({ "kind": kind, "id": id, "dependents": dependents }))
            }
            PropelError::NameConflict { name } => Some(json!({ "name": name })),
            PropelError::SnapshotStale { id, reasons } | PropelError::UnsupportedSnapshot { id, reasons } => {
                let mismatch: Vec<&str> = reasons.iter().map(|r| r.field.as_str()).collect();
                Some(json!({ "snapshot_id": id, "mismatch": mismatch, "reasons": reasons }))
            }
            PropelError::CapacityExhausted {
                resource,
                unit,
                need,
                available,
                retry_after_s,
            } => Some(
                json!({ "resource": resource, "unit": unit, "need": need, "available": available, "retry_after_s": retry_after_s }),
            ),
            PropelError::EnvUnsupported { remedy, .. } => remedy.as_ref().map(|r| json!({ "remedy": r })),
            PropelError::NotImplemented {
                feature,
                available_in,
            } => Some(json!({ "feature": feature, "available_in": available_in })),
            PropelError::BootFailed { log_tail, .. }
            | PropelError::RestoreFailed { log_tail, .. }
            | PropelError::GuestCrashed { log_tail, .. }
            | PropelError::PluginLoadFailed { log_tail, .. } => tail(log_tail),
            PropelError::DownloadFailed { url, .. } => Some(json!({ "url": url })),
            PropelError::ServerBusy { id, what, after_ms } => Some(json!({
                "instance": id, "what": what, "after_ms": after_ms, "retry_after_s": BUSY_RETRY_AFTER_S
            })),
            PropelError::Reported(o) => o.details.clone(),
        }
    }

    pub fn to_object(&self) -> ErrorObject {
        if let PropelError::Reported(o) = self {
            return o.clone();
        }
        let o = ErrorObject::new(self.code(), self.to_string());
        match self.details() {
            Some(d) => o.with_details(d),
            None => o,
        }
    }

    pub fn to_body(&self) -> ErrorBody {
        ErrorBody {
            error: self.to_object(),
        }
    }

    pub fn internal(e: impl std::fmt::Display) -> Self {
        PropelError::Internal(e.to_string())
    }

    /// The message alone, without `internal error: ` (when it becomes part of another error's).
    pub fn bare_message(&self) -> String {
        match self {
            PropelError::Internal(m) => m.clone(),
            other => other.to_string(),
        }
    }

    /// `restore_failed` with no guest log.
    pub fn restore_failed(message: impl Into<String>) -> Self {
        PropelError::RestoreFailed {
            message: message.into(),
            log_tail: Vec::new(),
        }
    }

    /// An I/O failure on `path` (`"<what> <path>: <error>"`), an internal error.
    pub fn io(what: &str, path: &std::path::Path, e: std::io::Error) -> Self {
        PropelError::Internal(format!("{what} {}: {e}", path.display()))
    }

    /// `what` did not happen within `after`.
    pub fn timeout(what: impl Into<String>, after: std::time::Duration) -> Self {
        PropelError::Timeout {
            what: what.into(),
            after_ms: duration_ms(after),
        }
    }

    /// A single recipe (or lock) problem; `origin` is the file it came from.
    pub fn recipe_invalid(origin: Option<&str>, problem: impl Into<String>) -> Self {
        PropelError::RecipeInvalid {
            path: origin.map(str::to_owned),
            problems: vec![problem.into()],
        }
    }

    /// `env_unsupported` for a binary built without the real guest init (spec §1: it can't build
    /// a bootable rootfs).
    pub fn dev_build() -> Self {
        PropelError::EnvUnsupported {
            message: "dev build without guest init".into(),
            remedy: Some("use `cargo xtask dist`".into()),
        }
    }
}

/// `d` in whole milliseconds, saturating.
pub fn duration_ms(d: std::time::Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// Whether `e` is a socket timeout (`SO_RCVTIMEO`/`SO_SNDTIMEO` report `WouldBlock` on Unix).
pub fn is_timeout(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_capacity_refusal_counts_in_its_unit_singular_for_one() {
        let e = |unit: &str, need, available| {
            PropelError::CapacityExhausted {
                resource: "r".into(),
                unit: unit.into(),
                need,
                available,
                retry_after_s: 1,
            }
            .to_string()
        };
        assert_eq!(
            e("slots", 1, 0),
            "capacity exhausted: r needs 1 slot, 0 slots available"
        );
        assert_eq!(
            e("pages", 2, 1),
            "capacity exhausted: r needs 4 MiB, 2 MiB available"
        );
        assert_eq!(
            e("MiB", 1, 0),
            "capacity exhausted: r needs 1 MiB, 0 MiB available"
        );
        assert_eq!(e("", 1, 0), "capacity exhausted: r needs 1, 0 available");
    }

    #[test]
    fn timeouts_read_in_the_units_people_use() {
        assert_eq!(human_ms(0), "0 ms");
        assert_eq!(human_ms(999), "999 ms");
        assert_eq!(human_ms(1_000), "1 s");
        assert_eq!(human_ms(2_500), "2.5 s");
        assert_eq!(human_ms(59_000), "59 s");
        assert_eq!(human_ms(60_000), "1 min");
        assert_eq!(human_ms(90_000), "1 min 30 s");
        assert_eq!(human_ms(600_000), "10 min");
        let e = PropelError::Timeout {
            what: "the server's SLP".into(),
            after_ms: 120_000,
        };
        assert_eq!(
            e.to_string(),
            "timed out after 2 min waiting for the server's SLP"
        );
    }
    use propel_proto::api::IneligibleKind;

    fn reason(field: &str) -> IneligibleReason {
        IneligibleReason {
            field: field.into(),
            kind: IneligibleKind::Mismatch,
            snapshot: Some(json!("7.0.0-1018-aws")),
            host: Some(json!("7.0.0-1020-azure")),
        }
    }

    /// One instance of every variant. The match in `code()` is exhaustive, so a new variant can't
    /// compile without a code; this list makes the test fail until the variant is exercised here.
    fn every_variant() -> Vec<PropelError> {
        let s = String::from;
        vec![
            PropelError::Internal(s("boom")),
            PropelError::InvalidArgument(s("--count must be ≥ 1")),
            PropelError::RecipeInvalid {
                path: Some(s("propel.toml")),
                problems: vec![s("schema: must be 1")],
            },
            PropelError::DaemonUnreachable {
                host: s("unix:/run/propel/propel.sock"),
                message: s("ENOENT"),
            },
            PropelError::VersionMismatch {
                client: s("abc"),
                daemon: s("def"),
                remedy: None,
            },
            PropelError::Unauthorized {
                message: s("missing bearer token"),
            },
            PropelError::Timeout {
                what: s("SLP"),
                after_ms: 30_000,
            },
            PropelError::ExpectNotMatched {
                expect: s("created"),
                lines: vec![s("x")],
            },
            PropelError::NotFound {
                kind: s("instance"),
                id: s("ins_1"),
            },
            PropelError::InUse {
                kind: s("snapshot"),
                id: s("snp_1"),
                dependents: vec![s("ins_1"), s("ins_2")],
            },
            PropelError::NameConflict { name: s("lp-demo") },
            PropelError::SnapshotStale {
                id: s("snp_1"),
                reasons: vec![reason("fingerprint.host_kernel.release")],
            },
            PropelError::UnsupportedSnapshot {
                id: s("snp_1"),
                reasons: vec![reason("fingerprint.disk_mode")],
            },
            PropelError::CapacityExhausted {
                unit: s("pages"),
                resource: s("hugepages"),
                need: 1024,
                available: 512,
                retry_after_s: 5,
            },
            PropelError::EnvUnsupported {
                message: s("no /dev/kvm"),
                remedy: Some(s("gVisor backend is v0.2")),
            },
            PropelError::NotImplemented {
                feature: s("propel-engine spawn"),
                available_in: Some(s("M3b")),
            },
            PropelError::BootFailed {
                message: s("no Done ("),
                log_tail: vec![s("panic")],
            },
            PropelError::RestoreFailed {
                message: s("chunk 7 corrupt"),
                log_tail: vec![],
            },
            PropelError::GuestCrashed {
                message: s("firecracker exited 1"),
                log_tail: vec![s("l")],
            },
            PropelError::StepFailed {
                message: s("ERR bad request"),
            },
            PropelError::InfraKvmEntryFailed { message: s("fc.log") },
            PropelError::DownloadFailed {
                url: s("https://fill.papermc.io"),
                message: s("HTTP 429"),
            },
            PropelError::DurableIneligible {
                id: s("ins_1"),
                reason: s("no volume attached"),
            },
            PropelError::FlushFailed {
                message: s("no done line"),
            },
            PropelError::RemoteFetchFailed {
                message: s("chunk 7 failed its sha256 twice"),
                chunk: Some(7),
            },
            PropelError::RemoteStoreFailed {
                message: s("PUT manifest.json: HTTP 403"),
            },
            PropelError::ServerBusy {
                id: s("ins_1"),
                what: s("answer a status ping"),
                after_ms: 10_000,
            },
            PropelError::PluginLoadFailed {
                message: s("Foo did not enable"),
                log_tail: vec![s("java.lang.NullPointerException")],
            },
        ]
    }

    #[test]
    fn every_variant_maps_to_a_distinct_code_and_its_status_and_exit() {
        let all = every_variant();
        let codes: Vec<ErrorCode> = all.iter().map(PropelError::code).collect();
        assert_eq!(
            codes,
            ErrorCode::ALL.to_vec(),
            "one variant per code, in ErrorCode order"
        );
        for e in &all {
            let c = e.code();
            assert_eq!(e.http_status(), c.http_status());
            assert_eq!(e.exit_code(), c.exit_code());
            assert_eq!(e.retryable(), c.retryable());
            let body = e.to_body();
            assert_eq!(body.error.code, c);
            assert_eq!(body.error.message, e.to_string());
            assert_eq!(body.error.retryable, c.retryable());
            assert_eq!(body.error.details, e.details());
            assert_eq!(e.retry_after_s().is_some(), c.http_status() == 503, "{c}");
            // Body round-trips through the wire type.
            let wire = serde_json::to_value(&body).unwrap();
            assert_eq!(serde_json::from_value::<ErrorBody>(wire).unwrap(), body);
        }
    }

    #[test]
    fn a_remote_fetch_failure_names_its_chunk_when_it_has_one() {
        let e = PropelError::RemoteFetchFailed {
            message: "mem.index.json: HTTP 404".into(),
            chunk: None,
        };
        assert_eq!(e.details(), None);
        assert_eq!(e.retry_after_s(), Some(DEFAULT_RETRY_AFTER_S));
        let e = PropelError::RemoteFetchFailed {
            message: "x".into(),
            chunk: Some(42),
        };
        assert_eq!(e.to_object().details, Some(json!({"chunk": 42})));
        assert!(e.retryable());
    }

    #[test]
    fn a_version_mismatch_carries_its_remedy() {
        let e = PropelError::VersionMismatch {
            client: "abc".into(),
            daemon: "def".into(),
            remedy: Some("propel-engine vm upgrade --force".into()),
        };
        assert_eq!(
            e.to_string(),
            "version mismatch: client build abc, daemon build def; propel-engine vm upgrade --force"
        );
        assert_eq!(
            e.details().unwrap(),
            json!({"client": "abc", "daemon": "def", "remedy": "propel-engine vm upgrade --force"})
        );
        assert_eq!(e.exit_code(), 3);
    }

    #[test]
    fn messages_are_human_readable() {
        let msgs: Vec<String> = every_variant().iter().map(ToString::to_string).collect();
        assert_eq!(msgs[2], "invalid recipe propel.toml: schema: must be 1");
        assert_eq!(msgs[5], "unauthorized: missing bearer token");
        assert_eq!(msgs[9], "snapshot \"snp_1\" is in use by ins_1, ins_2");
        assert_eq!(
            msgs[26],
            "instance ins_1 is busy: its server didn't answer a status ping within 10 s; it runs on, try again later"
        );
        assert_eq!(
            msgs[11],
            "snapshot snp_1 is stale on this host (fingerprint.host_kernel.release)"
        );
        assert_eq!(
            msgs[14],
            "environment unsupported: no /dev/kvm; gVisor backend is v0.2"
        );
        assert_eq!(
            msgs[15],
            "propel-engine spawn is not implemented in this build (planned: M3b)"
        );
        assert_eq!(
            PropelError::RecipeInvalid {
                path: None,
                problems: vec!["a".into(), "b".into()]
            }
            .to_string(),
            "invalid recipe <inline>: a; b"
        );
        assert_eq!(
            PropelError::EnvUnsupported {
                message: "x".into(),
                remedy: None
            }
            .to_string(),
            "environment unsupported: x"
        );
        assert_eq!(
            PropelError::NotImplemented {
                feature: "f".into(),
                available_in: None
            }
            .to_string(),
            "f is not implemented in this build"
        );
        assert_eq!(
            PropelError::internal("disk full").to_string(),
            "internal error: disk full"
        );
    }

    #[test]
    fn stale_details_match_the_spec_shape() {
        let e = PropelError::SnapshotStale {
            id: "snp_1".into(),
            reasons: vec![reason("fingerprint.host_kernel.release")],
        };
        let d = e.details().unwrap();
        assert_eq!(d["mismatch"], json!(["fingerprint.host_kernel.release"]));
        assert_eq!(d["reasons"][0]["snapshot"], json!("7.0.0-1018-aws"));
        assert_eq!(d["reasons"][0]["host"], json!("7.0.0-1020-azure"));
    }

    #[test]
    fn retry_after_and_optional_details() {
        let cap = PropelError::CapacityExhausted {
            unit: "slots".into(),
            resource: "slots".into(),
            need: 1,
            available: 0,
            retry_after_s: 9,
        };
        assert_eq!(cap.retry_after_s(), Some(9));
        assert_eq!(
            PropelError::InfraKvmEntryFailed {
                message: String::new()
            }
            .retry_after_s(),
            Some(1)
        );
        assert_eq!(PropelError::Internal("x".into()).retry_after_s(), None);
        assert_eq!(
            PropelError::EnvUnsupported {
                message: "x".into(),
                remedy: None
            }
            .details(),
            None
        );
        assert_eq!(
            PropelError::BootFailed {
                message: "x".into(),
                log_tail: vec![]
            }
            .details(),
            None
        );
        assert!(
            PropelError::Internal("x".into())
                .to_body()
                .error
                .details
                .is_none()
        );
    }

    #[test]
    fn a_reported_error_round_trips_verbatim() {
        let original = PropelError::CapacityExhausted {
            unit: "pages".into(),
            resource: "2 MiB hugepages".into(),
            need: 1024,
            available: 3,
            retry_after_s: 7,
        };
        let r = PropelError::Reported(original.to_object());
        assert_eq!(r.code(), ErrorCode::CapacityExhausted);
        assert_eq!(r.exit_code(), 7);
        assert_eq!(r.to_string(), original.to_string());
        assert_eq!(r.to_body(), original.to_body());
        assert_eq!(r.retry_after_s(), Some(7));
        assert!(r.retryable());
        let stale = PropelError::Reported(ErrorObject::new(ErrorCode::SnapshotStale, "stale"));
        assert_eq!(
            (stale.exit_code(), stale.retry_after_s(), stale.details()),
            (6, None, None)
        );
        // A 503 code without details falls back to the default Retry-After.
        let kvm = PropelError::Reported(ErrorObject::new(ErrorCode::InfraKvmEntryFailed, "x"));
        assert_eq!(kvm.retry_after_s(), Some(DEFAULT_RETRY_AFTER_S));
    }

    #[test]
    fn a_bare_message_drops_only_the_internal_prefix() {
        let e = PropelError::Internal("snapshot/create: 400".into());
        assert_eq!(e.to_string(), "internal error: snapshot/create: 400");
        assert_eq!(e.bare_message(), "snapshot/create: 400");
        let t = PropelError::timeout("pause", std::time::Duration::from_secs(1));
        assert_eq!(t.bare_message(), t.to_string());
    }
}
