//! The stable error vocabulary shared by the daemon (HTTP bodies) and the CLI (exit codes).
//!
//! Spec §5.1 fixes the exit codes and §5.2 the HTTP statuses for most codes. The rows the spec
//! leaves open are completed here and recorded in `docs/m0-notes.md`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// `Retry-After` seconds of a 503 whose error carries no more specific value.
pub const DEFAULT_RETRY_AFTER_S: u32 = 1;
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    Internal,
    InvalidArgument,
    RecipeInvalid,
    DaemonUnreachable,
    VersionMismatch,
    Unauthorized,
    Timeout,
    ExpectNotMatched,
    NotFound,
    InUse,
    NameConflict,
    SnapshotStale,
    UnsupportedSnapshot,
    CapacityExhausted,
    EnvUnsupported,
    NotImplemented,
    BootFailed,
    RestoreFailed,
    GuestCrashed,
    StepFailed,
    InfraKvmEntryFailed,
    DownloadFailed,
    /// The instance can't hibernate (no volume, or a guest without the flush plugin).
    DurableIneligible,
    /// The guest could not get the server's state onto the volume.
    FlushFailed,
    /// A remote memory tier could not be read: a chunk (or the index, or the vmstate) failed its
    /// integrity check or its fetch past the bounded retries.
    RemoteFetchFailed,
    /// The object store refused or failed a push, a pull, a lease or a remote prune.
    RemoteStoreFailed,
    /// The instance's server is in the middle of something and didn't get ready for a snapshot of
    /// its memory in time; it runs on.
    ServerBusy,
    /// A plugin didn't load into the running server, or the server crashed or hung as it did. The
    /// instance has a part of the request's plugins at best.
    PluginLoadFailed,
}

impl ErrorCode {
    /// Every code, in declaration order.
    pub const ALL: [ErrorCode; 28] = [
        ErrorCode::Internal,
        ErrorCode::InvalidArgument,
        ErrorCode::RecipeInvalid,
        ErrorCode::DaemonUnreachable,
        ErrorCode::VersionMismatch,
        ErrorCode::Unauthorized,
        ErrorCode::Timeout,
        ErrorCode::ExpectNotMatched,
        ErrorCode::NotFound,
        ErrorCode::InUse,
        ErrorCode::NameConflict,
        ErrorCode::SnapshotStale,
        ErrorCode::UnsupportedSnapshot,
        ErrorCode::CapacityExhausted,
        ErrorCode::EnvUnsupported,
        ErrorCode::NotImplemented,
        ErrorCode::BootFailed,
        ErrorCode::RestoreFailed,
        ErrorCode::GuestCrashed,
        ErrorCode::StepFailed,
        ErrorCode::InfraKvmEntryFailed,
        ErrorCode::DownloadFailed,
        ErrorCode::DurableIneligible,
        ErrorCode::FlushFailed,
        ErrorCode::RemoteFetchFailed,
        ErrorCode::RemoteStoreFailed,
        ErrorCode::ServerBusy,
        ErrorCode::PluginLoadFailed,
    ];

    /// The wire string (`"snapshot_stale"`, …).
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorCode::Internal => "internal",
            ErrorCode::InvalidArgument => "invalid_argument",
            ErrorCode::RecipeInvalid => "recipe_invalid",
            ErrorCode::DaemonUnreachable => "daemon_unreachable",
            ErrorCode::VersionMismatch => "version_mismatch",
            ErrorCode::Unauthorized => "unauthorized",
            ErrorCode::Timeout => "timeout",
            ErrorCode::ExpectNotMatched => "expect_not_matched",
            ErrorCode::NotFound => "not_found",
            ErrorCode::InUse => "in_use",
            ErrorCode::NameConflict => "name_conflict",
            ErrorCode::SnapshotStale => "snapshot_stale",
            ErrorCode::UnsupportedSnapshot => "unsupported_snapshot",
            ErrorCode::CapacityExhausted => "capacity_exhausted",
            ErrorCode::EnvUnsupported => "env_unsupported",
            ErrorCode::NotImplemented => "not_implemented",
            ErrorCode::BootFailed => "boot_failed",
            ErrorCode::RestoreFailed => "restore_failed",
            ErrorCode::GuestCrashed => "guest_crashed",
            ErrorCode::StepFailed => "step_failed",
            ErrorCode::InfraKvmEntryFailed => "infra_kvm_entry_failed",
            ErrorCode::DownloadFailed => "download_failed",
            ErrorCode::DurableIneligible => "durable_ineligible",
            ErrorCode::FlushFailed => "flush_failed",
            ErrorCode::RemoteFetchFailed => "remote_fetch_failed",
            ErrorCode::RemoteStoreFailed => "remote_store_failed",
            ErrorCode::ServerBusy => "server_busy",
            ErrorCode::PluginLoadFailed => "plugin_load_failed",
        }
    }

    /// CLI process exit code (spec §5.1).
    pub fn exit_code(self) -> u8 {
        match self {
            ErrorCode::Internal => 1,
            ErrorCode::InvalidArgument | ErrorCode::RecipeInvalid => 2,
            // Completed (spec leaves open): both are "fix your invocation" conflicts.
            ErrorCode::InUse | ErrorCode::NameConflict => 2,
            // Completed: a missing or wrong API token means the client can't talk to the daemon.
            ErrorCode::DaemonUnreachable | ErrorCode::VersionMismatch | ErrorCode::Unauthorized => 3,
            ErrorCode::Timeout | ErrorCode::ExpectNotMatched | ErrorCode::ServerBusy => 4,
            ErrorCode::NotFound => 5,
            ErrorCode::SnapshotStale | ErrorCode::UnsupportedSnapshot | ErrorCode::DurableIneligible => 6,
            ErrorCode::CapacityExhausted => 7,
            // Completed: a feature this build doesn't have is an unsupported environment.
            ErrorCode::EnvUnsupported | ErrorCode::NotImplemented => 8,
            ErrorCode::BootFailed
            | ErrorCode::RestoreFailed
            | ErrorCode::GuestCrashed
            | ErrorCode::StepFailed
            | ErrorCode::FlushFailed
            | ErrorCode::PluginLoadFailed => 9,
            ErrorCode::InfraKvmEntryFailed
            | ErrorCode::DownloadFailed
            | ErrorCode::RemoteFetchFailed
            | ErrorCode::RemoteStoreFailed => 10,
        }
    }

    /// HTTP status of an API error body carrying this code (spec §5.2).
    pub fn http_status(self) -> u16 {
        match self {
            ErrorCode::InvalidArgument => 400,
            ErrorCode::NotFound => 404,
            ErrorCode::InUse
            | ErrorCode::NameConflict
            | ErrorCode::SnapshotStale
            | ErrorCode::DurableIneligible => 409,
            // `plugin_load_failed`: completed, the request's own plugins are the reason.
            ErrorCode::RecipeInvalid | ErrorCode::ExpectNotMatched | ErrorCode::PluginLoadFailed => 422,
            ErrorCode::Timeout => 408,
            ErrorCode::EnvUnsupported | ErrorCode::NotImplemented => 501,
            ErrorCode::CapacityExhausted
            | ErrorCode::InfraKvmEntryFailed
            | ErrorCode::RemoteFetchFailed
            | ErrorCode::RemoteStoreFailed
            | ErrorCode::ServerBusy => 503,
            ErrorCode::Internal => 500,
            // Completed rows (spec §5.2 leaves these open):
            ErrorCode::UnsupportedSnapshot => 409, // same family as snapshot_stale
            ErrorCode::VersionMismatch => 409,     // client/daemon build conflict
            ErrorCode::Unauthorized => 401,        // the TCP listener's bearer token
            ErrorCode::DownloadFailed => 503,      // retryable infra, like infra_*
            ErrorCode::DaemonUnreachable => 503,   // client-side, or a daemon shutting down
            ErrorCode::BootFailed
            | ErrorCode::RestoreFailed
            | ErrorCode::GuestCrashed
            | ErrorCode::StepFailed
            | ErrorCode::FlushFailed => 500,
        }
    }

    /// Whether retrying the identical request can succeed without changing anything.
    pub fn retryable(self) -> bool {
        matches!(
            self,
            ErrorCode::CapacityExhausted
                | ErrorCode::InfraKvmEntryFailed
                | ErrorCode::DownloadFailed
                | ErrorCode::DaemonUnreachable
                | ErrorCode::RemoteFetchFailed
                | ErrorCode::RemoteStoreFailed
                | ErrorCode::ServerBusy
        )
    }

    /// 503 responses carry `Retry-After` ([`DEFAULT_RETRY_AFTER_S`] unless the error says otherwise).
    pub fn sends_retry_after(self) -> bool {
        self.http_status() == 503
    }
}

impl std::fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `{"error":{…}}` — CLI stderr with `--json`, and every HTTP error body.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub error: ErrorObject,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorObject {
    pub code: ErrorCode,
    pub message: String,
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl ErrorObject {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retryable: code.retryable(),
            details: None,
        }
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeSet;

    /// The full mapping, row by row. Spec §5.1 (exit) / §5.2 (status); `*` = a row the spec leaves open, completed here.
    const TABLE: [(ErrorCode, &str, u8, u16, bool); 28] = [
        (ErrorCode::Internal, "internal", 1, 500, false),
        (ErrorCode::InvalidArgument, "invalid_argument", 2, 400, false),
        (ErrorCode::RecipeInvalid, "recipe_invalid", 2, 422, false),
        (ErrorCode::DaemonUnreachable, "daemon_unreachable", 3, 503, true), // * status
        (ErrorCode::VersionMismatch, "version_mismatch", 3, 409, false),    // * status
        (ErrorCode::Unauthorized, "unauthorized", 3, 401, false),           // * exit + status
        (ErrorCode::Timeout, "timeout", 4, 408, false),
        (ErrorCode::ExpectNotMatched, "expect_not_matched", 4, 422, false),
        (ErrorCode::NotFound, "not_found", 5, 404, false),
        (ErrorCode::InUse, "in_use", 2, 409, false), // * exit
        (ErrorCode::NameConflict, "name_conflict", 2, 409, false), // * exit
        (ErrorCode::SnapshotStale, "snapshot_stale", 6, 409, false),
        (
            ErrorCode::UnsupportedSnapshot,
            "unsupported_snapshot",
            6,
            409,
            false,
        ), // * status
        (ErrorCode::CapacityExhausted, "capacity_exhausted", 7, 503, true),
        (ErrorCode::EnvUnsupported, "env_unsupported", 8, 501, false),
        (ErrorCode::NotImplemented, "not_implemented", 8, 501, false), // * exit
        (ErrorCode::BootFailed, "boot_failed", 9, 500, false),         // * status
        (ErrorCode::RestoreFailed, "restore_failed", 9, 500, false),   // * status
        (ErrorCode::GuestCrashed, "guest_crashed", 9, 500, false),     // * status
        (ErrorCode::StepFailed, "step_failed", 9, 500, false),         // * status
        (
            ErrorCode::InfraKvmEntryFailed,
            "infra_kvm_entry_failed",
            10,
            503,
            true,
        ),
        (ErrorCode::DownloadFailed, "download_failed", 10, 503, true), // * status
        (ErrorCode::DurableIneligible, "durable_ineligible", 6, 409, false),
        (ErrorCode::FlushFailed, "flush_failed", 9, 500, false),
        (ErrorCode::RemoteFetchFailed, "remote_fetch_failed", 10, 503, true),
        (ErrorCode::RemoteStoreFailed, "remote_store_failed", 10, 503, true),
        (ErrorCode::ServerBusy, "server_busy", 4, 503, true),
        (ErrorCode::PluginLoadFailed, "plugin_load_failed", 9, 422, false),
    ];

    #[test]
    fn every_code_maps_exactly_as_specified() {
        assert_eq!(TABLE.len(), ErrorCode::ALL.len());
        for (i, (code, s, exit, status, retry)) in TABLE.into_iter().enumerate() {
            assert_eq!(ErrorCode::ALL[i], code);
            assert_eq!(code.as_str(), s);
            assert_eq!(code.to_string(), s);
            assert_eq!(serde_json::to_value(code).unwrap(), json!(s));
            assert_eq!(serde_json::from_value::<ErrorCode>(json!(s)).unwrap(), code);
            assert_eq!(code.exit_code(), exit, "{s} exit");
            assert_eq!(code.http_status(), status, "{s} status");
            assert_eq!(code.retryable(), retry, "{s} retryable");
            assert_eq!(code.sends_retry_after(), status == 503, "{s} retry-after");
        }
        let distinct: BTreeSet<_> = ErrorCode::ALL.iter().collect();
        assert_eq!(distinct.len(), ErrorCode::ALL.len());
    }

    #[test]
    fn exit_codes_cover_the_spec_range_without_gaps() {
        let used: BTreeSet<u8> = ErrorCode::ALL.iter().map(|c| c.exit_code()).collect();
        assert_eq!(used, (1..=10).collect());
    }

    #[test]
    fn unknown_code_strings_do_not_parse() {
        assert!(serde_json::from_value::<ErrorCode>(json!("weird")).is_err());
        assert!(serde_json::from_value::<ErrorCode>(json!("SnapshotStale")).is_err());
    }

    #[test]
    fn error_body_matches_spec_example() {
        let spec = json!({"error":{"code":"snapshot_stale","message":"host kernel changed since snapshot",
            "retryable":false,"details":{"mismatch":["host_kernel.release"],"snapshot":"7.0.0-1018-aws",
            "host":"7.0.0-1020-azure"}}});
        let body: ErrorBody = serde_json::from_value(spec.clone()).unwrap();
        assert_eq!(body.error.code, ErrorCode::SnapshotStale);
        assert_eq!(serde_json::to_value(&body).unwrap(), spec);

        let built = ErrorBody {
            error: ErrorObject::new(ErrorCode::SnapshotStale, "host kernel changed since snapshot").with_details(
                json!({"mismatch":["host_kernel.release"],"snapshot":"7.0.0-1018-aws","host":"7.0.0-1020-azure"}),
            ),
        };
        assert_eq!(built, body);
    }

    #[test]
    fn details_are_omitted_when_absent() {
        let o = ErrorObject::new(ErrorCode::CapacityExhausted, "pool short");
        assert!(o.retryable);
        assert_eq!(
            serde_json::to_value(&o).unwrap(),
            json!({"code":"capacity_exhausted","message":"pool short","retryable":true})
        );
    }
}
