//! What runs inside the `propel` distro: the daemon's install and its idle timeout, the holder that
//! keeps the distro up, and how a daemon that doesn't come up is looked into. Each is a shell
//! script that [`super::WslBridge`] runs there as root.

use propel_core::duration::HumanDuration;
use std::time::Duration;

/// Where the daemon's binary goes (the systemd unit runs it).
const BIN: &str = "/usr/local/bin/propel-engine";
/// Where an upload waits for [`INSTALL_SCRIPT`].
const STAGING: &str = "/tmp/propel-engine.new";
/// The daemon's API token.
pub const TOKEN: &str = "/var/lib/propel/api-token";

/// How long an unused distro stays up by default: across a short break, yet all of its memory is
/// Windows' again soon after walking away. The distro keeps what it once used until it stops, and
/// its daemon has dropped the idle hot tiers by then ([`propel_core::daemon::keeper::IDLE_FOR`]), so
/// a longer one would save little more than the distro's own start.
pub const DEFAULT_IDLE_TIMEOUT: HumanDuration = HumanDuration::from_secs(15 * 60);
/// The shortest idle timeout `propel-engine vm config` accepts: below it the distro would stop
/// between two commands.
pub const MIN_IDLE_TIMEOUT: HumanDuration = HumanDuration::from_secs(60);

/// How long the daemon waits, unused, before it shuts down (and the distro with it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleTimeout {
    /// Never: the distro runs until `propel-engine vm stop`.
    Off,
    After(HumanDuration),
}

impl Default for IdleTimeout {
    fn default() -> Self {
        IdleTimeout::After(DEFAULT_IDLE_TIMEOUT)
    }
}

impl std::fmt::Display for IdleTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IdleTimeout::Off => f.write_str("off"),
            IdleTimeout::After(d) => d.fmt(f),
        }
    }
}

impl std::str::FromStr for IdleTimeout {
    type Err = String;

    /// `off` (or `0`), else a duration of at least [`MIN_IDLE_TIMEOUT`] (`15m`, `2h`).
    fn from_str(s: &str) -> std::result::Result<Self, String> {
        if s.eq_ignore_ascii_case("off") || s == "0" {
            return Ok(IdleTimeout::Off);
        }
        let d: HumanDuration = s.parse().map_err(|e| format!("{e} (or `off`)"))?;
        if d.as_millis() == 0 {
            return Ok(IdleTimeout::Off);
        }
        if d < MIN_IDLE_TIMEOUT {
            return Err(format!(
                "{s:?}: at least {MIN_IDLE_TIMEOUT} (or `off`), so the distro stays up between commands"
            ));
        }
        Ok(IdleTimeout::After(d))
    }
}

/// The distro's `/etc/wsl.conf`: systemd as PID 1 (the daemon is a systemd service), and no
/// Windows `PATH` in Linux processes (the daemon runs Linux tools only).
pub const WSL_CONF: &str = "[boot]\nsystemd=true\n\n[interop]\nappendWindowsPath=false\n";

/// The systemd drop-in that sets the daemon's idle timeout ([`idle_dropin`]).
pub const IDLE_DROPIN: &str = "/etc/systemd/system/propel.service.d/wsl-idle.conf";

/// The [`IDLE_DROPIN`] for `t`: it overrides the unit's `ExecStart` to add `--idle-exit T`, or
/// (`off`) records that there is no timeout, so an upgrade, which writes the default only where no
/// drop-in exists (or an earlier default does), keeps it. The distro stops by itself once the daemon
/// (and so its holder) ends. No `'` or backtick: it travels in single quotes.
pub fn idle_dropin(t: IdleTimeout) -> String {
    let head =
        "# Written by propel on Windows; change it with: propel-engine vm config --idle-timeout DUR|off\n";
    match t {
        IdleTimeout::Off => {
            format!("{head}# Idle timeout off: the propel distro runs until propel-engine vm stop.\n")
        }
        IdleTimeout::After(d) => format!(
            "{head}\
             # After {d} with no instance, build, disk tier or request, the daemon shuts down\n\
             # cleanly and the propel distro stops; the next command starts it again.\n\
             [Service]\nExecStart=\nExecStart={BIN} serve --idle-exit {d}\n"
        ),
    }
}

/// Shell that writes [`idle_dropin`] in place, atomically.
pub fn write_idle(t: IdleTimeout) -> String {
    let lines: Vec<String> = idle_dropin(t).lines().map(|l| format!("'{l}'")).collect();
    format!(
        "mkdir -p {dir}; printf '%s\\n' {lines} > {IDLE_DROPIN}.new; mv {IDLE_DROPIN}.new {IDLE_DROPIN}",
        dir = propel_core::fsx::parent_dir(std::path::Path::new(IDLE_DROPIN)).display(),
        lines = lines.join(" ")
    )
}

/// What `propel-engine vm config --idle-timeout` runs: the drop-in, then the daemon restarted on it.
/// With a timeout the daemon starts at boot (so a distro booted by anything stops again when unused),
/// without one only on demand.
pub fn idle_script(t: IdleTimeout) -> String {
    let at_boot = match t {
        IdleTimeout::Off => "disable",
        IdleTimeout::After(_) => "enable",
    };
    format!(
        "set -e; {}; systemctl daemon-reload; systemctl {at_boot} --quiet propel.service; systemctl restart propel.service",
        write_idle(t)
    )
}

/// What runs once the binary is at [`STAGING`]. Without systemd, whose service the daemon is, it
/// refuses: WSL boots it from 0.67.6 on, if `/etc/wsl.conf` says so. Then the binary goes in place,
/// with the default idle drop-in where there is none, `propel-engine setup` installs its runtime, and
/// the daemon restarts on both.
pub const INSTALL_SCRIPT: &str = include_str!("../../../../wsl/install.sh");

/// What a holder session runs ([`super::WslBridge`]'s `start_distro`): start the daemon, then stay as long
/// as it runs (one holder at a time, by a lock in `/run`), so WSL keeps the distro up exactly
/// that long. Every holder starts the daemon first, lock or not: one spawned while the last
/// holder is still in its `sleep` after an idle exit would otherwise leave nothing started. It
/// then waits for the lock longer than a holder's poll, so a holder that saw the daemon gone
/// hands over, and one that sees it back keeps holding (the newcomer leaves). Only a state that
/// means the daemon runs or is getting there holds: anything else (`inactive`, `failed`, an
/// empty answer from a systemd that isn't up) ends the holder, never keeps the distro up for
/// nothing.
pub const HOLD_SCRIPT: &str = "systemctl start propel.service; \
     exec 9>/run/propel-hold.lock; flock -w 10 9 || exit 0; \
     while :; do case $(systemctl is-active propel.service) in active|activating|deactivating|reloading|refreshing) ;; *) exit 0;; esac; sleep 5; done";

/// What receives the daemon's binary on stdin: written to [`STAGING`], then checked against the
/// payload's `sha256`, so a pipe cut short never installs a truncated binary.
pub fn stage_script(sha256: &str) -> String {
    format!("cat > {STAGING} && echo '{sha256}  {STAGING}' | sha256sum -c --quiet -")
}

/// What reads the distro's `/etc/wsl.conf` against [`WSL_CONF`] and writes it if it differs,
/// printing `changed` then (WSL reads it when the distro starts).
pub fn wsl_conf_script() -> String {
    let lines: Vec<String> = WSL_CONF.lines().map(|l| format!("'{l}'")).collect();
    format!(
        "want=$(printf '%s\\n' {l}); [ \"$(cat /etc/wsl.conf 2>/dev/null)\" = \"$want\" ] || {{ printf '%s\\n' {l} > /etc/wsl.conf.new; mv /etc/wsl.conf.new /etc/wsl.conf; echo changed; }}",
        l = lines.join(" ")
    )
}

/// The daemon's units' states, then the last lines of its log, behind [`JOURNAL_MARK`]. Read-only.
pub const DIAGNOSE_SCRIPT: &str = "systemctl show -p Id -p ActiveState -p Result propel.service propel.socket; \
     echo '--- journal'; journalctl -q -u propel.service -n 10 --no-pager -o cat";
/// How long [`DIAGNOSE_SCRIPT`]'s session may take: a stalled distro never answers it.
pub const DIAGNOSE_LIMIT: Duration = Duration::from_secs(15);
/// The line between [`DIAGNOSE_SCRIPT`]'s unit states and its log lines.
pub const JOURNAL_MARK: &str = "--- journal";

/// A systemd unit as `systemctl show -p Id -p ActiveState -p Result` prints it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnitState {
    pub id: String,
    /// `active`, `activating`, `failed`, …
    pub active: String,
    /// `success`, `exit-code`, `start-limit-hit`, `service-start-limit-hit`, …
    pub result: String,
}

/// [`DIAGNOSE_SCRIPT`]'s output: the units (blank-line separated `KEY=value` blocks), and the
/// log lines after [`JOURNAL_MARK`].
pub fn parse_diagnosis(text: &str) -> (Vec<UnitState>, Vec<String>) {
    let (units, journal) = text.split_once(JOURNAL_MARK).unwrap_or((text, ""));
    let mut v: Vec<UnitState> = Vec::new();
    let mut cur = UnitState::default();
    for l in units.lines().map(str::trim).chain([""]) {
        match l.split_once('=') {
            Some(("Id", x)) => cur.id = x.to_owned(),
            Some(("ActiveState", x)) => cur.active = x.to_owned(),
            Some(("Result", x)) => cur.result = x.to_owned(),
            _ if l.is_empty() && cur != UnitState::default() => v.push(std::mem::take(&mut cur)),
            _ => {}
        }
    }
    let journal = journal
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .map(str::to_owned)
        .collect();
    (v, journal)
}

/// Why the daemon will not answer, if systemd says so: every failed unit with its result, and the
/// log's last lines. `None` while nothing failed (it may be starting up, or restarting), or while
/// `propel.socket` still listens: the next connection starts the service again, and a service systemd
/// gave up on fails the socket then.
pub fn failure_message(units: &[UnitState], journal: &[String]) -> Option<String> {
    if units
        .iter()
        .any(|u| u.id == "propel.socket" && u.active == "active")
    {
        return None;
    }
    let failed: Vec<String> = units
        .iter()
        .filter(|u| u.active == "failed")
        .map(|u| format!("{} failed ({})", u.id, u.result))
        .collect();
    if failed.is_empty() {
        return None;
    }
    let mut m = format!("{} in {}", failed.join(", "), super::DISTRO);
    if journal.is_empty() {
        m.push_str("; it logged nothing");
    } else {
        m.push_str("; its last log lines:");
        for l in journal {
            m.push_str("\n    ");
            m.push_str(l);
        }
    }
    Some(m)
}

#[cfg(test)]
mod tests;
