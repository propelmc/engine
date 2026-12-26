//! `propel.service` on this Linux host, for a client whose request it didn't answer: whether it ended by
//! itself, with its own last error.
//!
//! systemd listens for it. A service that can't start is tried a few times, then its socket is closed, and
//! all that the waiting request hears is "connection reset". So the client asks systemd for the service's
//! result, and the journal for what that one run of it said last (by its invocation, so that an error from
//! before is never told as the reason). Without a right to read the journal, or where the service was
//! killed, there is only the result.

use crate::cli::Host;
use crate::client::after_error;
use crate::ctx::{Ctx, Platform};
use propel_core::daemon::listen::SOCKET_FILE;
use propel_core::setup::{Runner, SERVICE_PATH, SERVICE_UNIT, SOCKET_UNIT};
use std::sync::Arc;

/// The most seconds that each question takes: a command that fails anyway isn't to hang on it.
const ASK: &str = "3";

#[derive(Clone)]
pub struct Service(Arc<dyn Runner + Send + Sync>);

impl std::fmt::Debug for Service {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Service")
    }
}

impl Service {
    /// The service behind the socket that a command with `host` reaches, if that is an installed one's.
    pub fn of(ctx: &Ctx, host: Option<&Host>) -> Option<Service> {
        let its = ctx.host_run().join(SOCKET_FILE);
        let reached = match host {
            Some(Host::Unix(p)) => *p == its,
            Some(Host::Http(_)) => false,
            None => ctx.local_http.is_none() && ctx.run_dir.join(SOCKET_FILE) == its,
        };
        let installed = matches!(ctx.platform, Platform::Linux) && ctx.system.path(SERVICE_PATH).exists();
        (reached && installed).then(|| Service(ctx.runner.clone()))
    }

    /// What it ended with and what to do about it, if it ended by itself and isn't back.
    pub fn failure(&self) -> Option<String> {
        let ask = |argv: &[&str]| self.0.output(&[&["timeout", ASK], argv].concat()).ok();
        let shown = ask(&[
            "systemctl",
            "show",
            "-p",
            "ActiveState,Result,InvocationID",
            SERVICE_UNIT,
        ])?;
        let of = |key: &str| {
            let value = shown
                .lines()
                .find_map(|l| l.trim().strip_prefix(key)?.strip_prefix('='));
            value.filter(|v| !v.is_empty())
        };
        let result = of("Result").filter(|r| *r != "success")?;
        if of("ActiveState")? == "active" {
            return None;
        }
        // One that was killed didn't say why.
        let run = of("InvocationID").filter(|_| result == "exit-code");
        let said = run.and_then(|run| {
            let unit = format!("_SYSTEMD_UNIT={SERVICE_UNIT}");
            let run = format!("_SYSTEMD_INVOCATION_ID={run}");
            let log = [
                "journalctl",
                "-q",
                "--no-pager",
                "-o",
                "cat",
                "-n",
                "50",
                &unit,
                &run,
            ];
            after_error(&ask(&log)?)
        });
        let log = format!("`sudo journalctl -u {SERVICE_UNIT}`");
        let why = match said {
            Some(said) => format!("the daemon failed: {said} (its log: {log})"),
            None => format!("the daemon failed ({SERVICE_UNIT}: {result}); {log} shows why"),
        };
        Some(format!(
            "{why}. Once that is fixed, start it with `sudo systemctl start {SOCKET_UNIT}`"
        ))
    }
}

#[cfg(all(test, unix))]
mod tests;
