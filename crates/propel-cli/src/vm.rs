//! `propel-engine vm start|stop|status|shell|destroy|config|upgrade` (spec §5.1, §5.6): managing the
//! WSL2 distro the daemon runs in on Windows ([`WslBridge`]); plus its rows of `propel-engine doctor`
//! and the rendering of `propel-engine setup` there.

use crate::cli::VmCmd;
use crate::handshake::{Policy, busy_of};
use crate::mac::old_vm::OldVm;
use crate::ui::Spinner;
use crate::wsl::guest::IdleTimeout;
use crate::wsl::{DIST_TARGET, DISTRO, Distro, SetupReport, VmStatus, WslBridge};
use crate::{Out, emit_json, line};
use propel_core::doctor::{Check, Status};
use propel_core::{PropelError, Result};
use propel_proto::api::Health;
use std::io::Write;
use std::time::Duration;

/// The refusal of `c` where the daemon runs on the computer itself.
pub fn not_here(ctx: &crate::ctx::Ctx, c: &VmCmd) -> PropelError {
    let what = "`propel-engine vm` manages the WSL2 distro the daemon runs in on Windows; here it runs on the computer itself";
    let Some(old) = OldVm::find(&ctx.propel_home) else {
        return PropelError::EnvUnsupported {
            message: what.into(),
            remedy: None,
        };
    };
    let what = format!(
        "{what}. The Lima VM of earlier versions is not used any more, but still holds its worlds and snapshots"
    );
    let doctor = "`propel-engine doctor` says how to stop it and how to save a world";
    match c {
        // The command last, so that nothing is copied along with it.
        VmCmd::Destroy { .. } => PropelError::EnvUnsupported {
            message: format!(
                "{what}; {doctor}. This deletes it, with every world and snapshot in it: {}",
                old.delete
            ),
            remedy: None,
        },
        _ => PropelError::EnvUnsupported {
            message: what,
            remedy: Some(doctor.into()),
        },
    }
}

pub fn run(b: &WslBridge, c: &VmCmd, o: Out, out: &mut dyn Write, err: &mut dyn Write) -> Result<()> {
    // On a terminal, what takes a while (starting the distro, an upgrade's `propel-engine --quiet
    // setup` and restart) is a live spinner phase with a timer; elsewhere, one line per message.
    // `vm shell` hands the terminal over: no spinner there.
    let shell = matches!(c, VmCmd::Shell { .. });
    let mut sp = Spinner::transient(o.ui, o.quiet || o.json || shell, Duration::ZERO);
    run_on(&mut sp, b, c, o, out, err)
}

/// [`run`] on spinner `sp` (tests inject a live one drawing into a buffer).
pub(crate) fn run_on(
    sp: &mut Spinner<'_>,
    b: &WslBridge,
    c: &VmCmd,
    o: Out,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    match with_progress(sp, o, err, |say| run_with(b, c, say))? {
        Done::Status(s) => show(&s, o, out),
        Done::Destroyed(d) => show_destroyed(&d, o, out),
        Done::Rendered => Ok(()),
    }
}

/// What [`run_with`] leaves to render once the spinner is gone.
enum Done {
    /// The distro's status once the command is done.
    Status(Box<VmStatus>),
    Destroyed(Destroyed),
    /// `vm shell`: rendered by the shell itself.
    Rendered,
}

/// `f` with its progress lines on `sp` when it is live (a terminal), else as lines on `err`
/// (none when quiet); the spinner cleared after, its phase shown done only when `f` succeeded
/// (a failed one's error follows it). `vm`, `uninstall`.
pub(crate) fn with_progress<T>(
    sp: &mut Spinner<'_>,
    o: Out,
    err: &mut dyn Write,
    f: impl FnOnce(&mut dyn FnMut(&str)) -> Result<T>,
) -> Result<T> {
    let r = f(&mut |m: &str| {
        if sp.is_live() {
            progress(sp, m);
        } else if !o.quiet {
            let _ = writeln!(err, "{m}");
        }
    });
    if r.is_ok() {
        sp.finish_phase(None);
    }
    sp.clear();
    r
}

/// A `say` message on a live spinner: one ending in `…` is the next phase (the previous one
/// finished), a `✓ …` or `warning: …` line is printed as it is, anything else is printed above
/// the spinner (and ends the phase it reports on).
fn progress(sp: &mut Spinner<'_>, m: &str) {
    if m.ends_with('…') || m.starts_with("✓ ") || m.starts_with("warning: ") {
        sp.step(m);
    } else {
        sp.finish_phase(None);
        sp.println(m);
    }
}

/// [`run`] without the rendering ([`Done`]).
fn run_with(b: &WslBridge, c: &VmCmd, say: &mut dyn FnMut(&str)) -> Result<Done> {
    // What changes the distro waits for any start, upgrade or setup in flight (`vm start` locks
    // inside `ensure`; `status` changes nothing).
    let _lock = match c {
        VmCmd::Stop { .. } | VmCmd::Destroy { .. } | VmCmd::Config { .. } | VmCmd::Upgrade { .. } => {
            Some(b.lock()?)
        }
        VmCmd::Start | VmCmd::Status | VmCmd::Shell { .. } => None,
    };
    match c {
        VmCmd::Start => {
            b.ensure(Policy::Strict, say)?;
        }
        VmCmd::Stop { force } => stop(b, *force, say)?,
        VmCmd::Status => {}
        VmCmd::Shell { command } => return shell(b, command, say).map(|()| Done::Rendered),
        VmCmd::Destroy { force } => return destroy(b, *force, say).map(Done::Destroyed),
        VmCmd::Config { size, .. } if !size.is_empty() => {
            return Err(PropelError::InvalidArgument(SIZE_IS_WSLS.into()));
        }
        VmCmd::Config {
            idle_timeout: Some(t),
            ..
        } => set_idle(b, *t, say)?,
        // To show, as to set, there has to be one.
        VmCmd::Config { .. } => drop(existing(b)?),
        VmCmd::Upgrade { force } => upgrade(b, *force, say)?,
    }
    b.status().map(|s| Done::Status(Box::new(s)))
}

fn existing(b: &WslBridge) -> Result<Distro> {
    b.distro()?.ok_or_else(|| PropelError::NotFound {
        kind: "WSL distro".into(),
        id: format!("{DISTRO} (run `propel-engine setup` to create it)"),
    })
}

/// Starts the distro if it is stopped.
fn awake(b: &WslBridge, say: &mut dyn FnMut(&str)) -> Result<()> {
    if !existing(b)?.running {
        say(&format!("Starting {DISTRO}…"));
        b.start_distro()?;
    }
    Ok(())
}

/// What a running daemon is busy with ([`busy_of`]).
fn busy(b: &WslBridge) -> Option<String> {
    let h = b.health().ok()?;
    busy_of(&h, &b.client().with_timeout(b.timing.probe))
}

fn stop(b: &WslBridge, force: bool, say: &mut dyn FnMut(&str)) -> Result<()> {
    if !existing(b)?.running {
        return Ok(());
    }
    if !force && let Some(what) = busy(b) {
        return Err(PropelError::InvalidArgument(format!(
            "{DISTRO} runs {what}; stopping it ends them: `propel-engine vm stop --force`"
        )));
    }
    let failed = b.health().ok().and_then(|h| h.disk_tiers_failed).unwrap_or(0);
    if !force && failed > 0 {
        return Err(PropelError::InvalidArgument(format!(
            "{failed} snapshot(s) in {DISTRO} couldn't be copied to its disk, and stopping it loses them: \
             `propel-engine snapshots ls` says why; `propel-engine vm stop --force` stops it anyway"
        )));
    }
    say(&format!("Stopping {DISTRO}…"));
    b.stop_distro()
}

fn shell(b: &WslBridge, command: &[String], say: &mut dyn FnMut(&str)) -> Result<()> {
    // Held while starting only: the session itself may last for hours.
    let lock = b.lock()?;
    awake(b, say)?;
    drop(lock);
    b.shell(command)
}

#[derive(Debug, serde::Serialize)]
struct Destroyed {
    name: &'static str,
    deleted: bool,
}

fn destroy(b: &WslBridge, force: bool, say: &mut dyn FnMut(&str)) -> Result<Destroyed> {
    if !force {
        return Err(PropelError::InvalidArgument(format!(
            "this deletes {DISTRO} with every snapshot, image and instance in it, with no undo: `propel-engine vm destroy --force`"
        )));
    }
    let deleted = b.distro()?.is_some();
    b.delete(deleted, say)?;
    Ok(Destroyed {
        name: DISTRO,
        deleted,
    })
}

fn show_destroyed(d: &Destroyed, o: Out, out: &mut dyn Write) -> Result<()> {
    if o.json {
        return emit_json(out, d);
    }
    if o.quiet {
        return Ok(());
    }
    line(
        out,
        if d.deleted {
            format!("Deleted {}. `propel-engine setup` creates it again.", d.name)
        } else {
            format!("{} doesn't exist; nothing to delete.", d.name)
        },
    )
}

/// Writes the idle timeout into the distro (started for it) and restarts its daemon on it: refused
/// while instances or builds run, as the restart would end them. A daemon of another build is
/// upgraded first ([`Policy::Strict`]).
fn set_idle(b: &WslBridge, t: IdleTimeout, say: &mut dyn FnMut(&str)) -> Result<()> {
    awake(b, say)?;
    // The drop-in names this build's daemon binary, which a daemon of another build may predate
    // (`propel-engine` replaced `propel`): it is upgraded first when idle and refused when busy,
    // as under any daemon command (the handshake alone: `run_with` holds the bridge's lock), so
    // the restart never runs a binary the distro doesn't have.
    if let Ok(h) = b.health()
        && !b.current(&h)
    {
        b.handshake(h, Policy::Strict, say)?;
    }
    if let Some(what) = busy(b) {
        return Err(PropelError::InvalidArgument(format!(
            "{DISTRO} runs {what}; a new idle timeout restarts its daemon and ends them: let them finish or `propel-engine kill --all`, then this again"
        )));
    }
    say(&match t {
        IdleTimeout::Off => {
            format!("Turning {DISTRO}'s idle timeout off (it runs until `propel-engine vm stop`)…")
        }
        IdleTimeout::After(d) => format!("Setting {DISTRO} to stop after {d} unused…"),
    });
    b.set_idle_timeout(t)
}

/// `vm upgrade`: this build's daemon, installed and restarted. Without `--force` the daemon must
/// answer first (a stopped distro is started, a crashed daemon is reported within seconds, see
/// [`WslBridge::reach`]) and be idle. `--force` is also the repair: it never waits on a daemon
/// that doesn't answer — a stopped distro is started, then this build is reinstalled at once, which
/// resets systemd's failed units and restarts the daemon.
fn upgrade(b: &WslBridge, force: bool, say: &mut dyn FnMut(&str)) -> Result<()> {
    b.require_payload()?;
    let current = |h: &Health| b.current(h);
    let from = if force {
        awake(b, say)?;
        match b.health() {
            Ok(h) if current(&h) => None,
            Ok(h) => Some(Some(h.build_id)),
            Err(_) => Some(None),
        }
    } else {
        let h = b.reach(say)?;
        if current(&h) {
            None
        } else if let Some(what) = busy(b) {
            return Err(PropelError::VersionMismatch {
                client: b.build_id.clone(),
                daemon: h.build_id,
                remedy: Some(format!(
                    "{DISTRO} runs {what}; upgrading restarts the daemon and ends them: `propel-engine vm upgrade --force`"
                )),
            });
        } else {
            Some(Some(h.build_id))
        }
    };
    let Some(from) = from else {
        say(&format!(
            "The daemon in {DISTRO} already runs build {}.",
            b.build_id
        ));
        return Ok(());
    };
    b.upgrade(from.as_deref(), say).map(drop)
}

/// `vm status` (and what the other `vm` commands print when done).
pub fn status_lines(s: &VmStatus) -> Vec<String> {
    if s.status == "absent" {
        return vec![format!(
            "{} is not set up: `propel-engine setup` creates it.",
            s.name
        )];
    }
    let mut v = vec![format!("{}  {}", s.name, s.status)];
    match (&s.daemon, &s.daemon_error) {
        (Some(d), _) => v.push(format!(
            "  daemon  propel-engine {} (build {}{}), {} instance(s), {} build(s) running",
            d.version,
            d.build_id,
            if d.current { "" } else { ", not this build's" },
            d.instances,
            d.prepares_in_flight
        )),
        (None, Some(e)) => v.push(format!("  daemon  not answering: {e}")),
        (None, None) => v.push("  daemon  starts with the distro (any propel command starts it)".into()),
    }
    if let Some(d) = &s.daemon {
        v.push(format!("  backend {}", backend_line(&d.backend)));
    }
    v.push(format!("  api     {}", s.api));
    v
}

/// What runs instances in a WSL2 distro, for humans: KVM there means Windows gave WSL2 nested
/// virtualization.
pub fn backend_line(b: &str) -> String {
    match b {
        "firecracker" => "firecracker (KVM in WSL2: nested virtualization is on)".into(),
        "gvisor" => format!("gvisor (no /dev/kvm in WSL2; {NESTED_HINT} for Firecracker)"),
        other => other.to_owned(),
    }
}

/// Where the distro's size is set.
const SIZE_IS_WSLS: &str = "WSL2 sizes the VM its distros share: set processors= and memory= under [wsl2] in %UserProfile%\\.wslconfig, then `wsl --shutdown` (the disk grows by itself)";

/// How Windows gives WSL2 `/dev/kvm`.
pub const NESTED_HINT: &str =
    "set `nestedVirtualization=true` under [wsl2] in %UserProfile%\\.wslconfig, then `wsl --shutdown`";

fn show(s: &VmStatus, o: Out, out: &mut dyn Write) -> Result<()> {
    if o.json {
        return emit_json(out, s);
    }
    if o.quiet {
        return Ok(());
    }
    status_lines(s).into_iter().try_for_each(|l| line(out, l))
}

/// The bridge's rows of `propel-engine doctor` on Windows: the embedded daemon, the distro, its
/// daemon and the backend that one chose. No side effects: nothing is started.
pub fn doctor_checks(b: &WslBridge, wsl_ok: bool) -> Vec<Check> {
    let distro = |s, summary: String| Check::new(DISTRO, "WSL distro", s, summary);
    let daemon = |s, summary: String| Check::new("daemon", "Daemon", s, summary);
    let embedded = |s, summary: String| Check::new("linux_daemon", "Linux daemon", s, summary);
    let mut v = vec![match b.payload.sha256 {
        Some(sha) if b.payload.present() => embedded(
            Status::Pass,
            format!("embedded (sha256 {})", &sha[..12.min(sha.len())]),
        ),
        _ if b.payload.present() => embedded(Status::Pass, "embedded".into()),
        _ => embedded(
            Status::Warn,
            "dev build: no x86_64 daemon embedded, so setup and upgrades can't install one".into(),
        )
        .fix(format!("cargo xtask dist --target {DIST_TARGET}")),
    }];
    if !wsl_ok {
        v.push(distro(Status::Skip, "needs WSL (above)".into()));
        v.push(daemon(Status::Skip, "needs the WSL distro".into()));
        return v;
    }
    let s = match b.status() {
        Ok(s) => s,
        Err(e) => {
            v.push(distro(Status::Fail, e.to_string()));
            return v;
        }
    };
    v.push(match s.status.as_str() {
        "absent" => distro(Status::Warn, format!("{DISTRO} is not set up")).fix("propel-engine setup"),
        "running" => distro(Status::Pass, status_lines(&s)[0].clone()),
        "stopped" => distro(
            Status::Pass,
            format!("{} (asleep: the next command starts it)", status_lines(&s)[0]),
        ),
        other => distro(Status::Fail, format!("{DISTRO} is {other}"))
            .fix("propel-engine vm stop --force && propel-engine vm start"),
    });
    v.push(match (&s.daemon, &s.daemon_error) {
        (Some(d), _) if d.current => daemon(
            Status::Pass,
            format!("build {}, {} instance(s)", d.build_id, d.instances),
        ),
        (Some(d), _) => daemon(
            Status::Warn,
            format!(
                "build {}, not this propel-engine's {} (upgraded automatically once idle)",
                d.build_id, b.build_id
            ),
        )
        .fix("propel-engine vm upgrade"),
        (None, Some(e)) => daemon(Status::Fail, format!("not answering: {e}"))
            .fix("propel-engine vm stop --force && propel-engine vm start"),
        (None, None) => daemon(Status::Skip, "starts with the distro".into()),
    });
    match s.daemon.as_ref().map(|d| d.backend.as_str()) {
        Some("gvisor") => v.push(
            Check::new("backend", "Backend", Status::Warn, backend_line("gvisor"))
                .detail("gVisor has no page sharing (~1.5 GiB per Paper instance, each admitted at its whole memory) and restores in ~230–400 ms; Firecracker needs /dev/kvm in the distro.")
                .fix(NESTED_HINT),
        ),
        Some(other) => v.push(Check::new("backend", "Backend", Status::Pass, backend_line(other))),
        None => {}
    }
    v
}

/// `propel-engine setup` on Windows, for humans.
pub fn setup_lines(r: &SetupReport, st: crate::ui::Style) -> Vec<String> {
    let distro = match (r.created, r.started) {
        (true, _) => "created and started",
        (false, true) => "started",
        (false, false) => "already running",
    };
    let mut rows = vec![
        (r.vm.name, distro.to_owned()),
        (
            "Daemon",
            if r.installed {
                format!("build {} installed and running", r.build_id)
            } else {
                format!("already build {}", r.build_id)
            },
        ),
    ];
    if let Some(d) = &r.vm.daemon {
        rows.push(("Backend", backend_line(&d.backend)));
    }
    rows.push(("API token", format!("{} (for {})", r.token.display(), r.vm.api)));
    let width = rows.iter().map(|(t, _)| t.chars().count()).max().unwrap_or(0);
    let mut v: Vec<String> = rows
        .iter()
        .map(|(t, s)| format!("{} {t:<width$}  {s}", st.ok("✓")))
        .collect();
    v.push(String::new());
    v.push(format!(
        "{} in {}  {} {}",
        st.ok("Setup complete"),
        st.ok(format!("{:.1}s", r.elapsed_ms as f64 / 1e3)),
        st.dim("next:"),
        st.accent("propel-engine init --accept-eula && propel-engine build && propel-engine spawn")
    ));
    v
}

#[cfg(test)]
mod tests;
