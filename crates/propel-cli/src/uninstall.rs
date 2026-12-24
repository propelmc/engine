//! `propel-engine uninstall [--force] [--purge]` (docs/api-v1.md, "Machine CLI"): the reverse of
//! `propel-engine setup` on this host. It removes this host's daemon, never the one `--host` /
//! `PROPEL_HOST` names: one naming another is refused (`invalid_argument`), not ignored.
//!
//! `--purge` means the same everywhere: the daemon's data (snapshots, images, volumes) goes too.
//! Without it, what holds that data stays — on Windows, the WSL2 distro.
//!
//! - **Linux** (root): refused while the daemon is busy (its own answer, `Health.busy`) unless
//!   `--force`, asked without waking it ([`crate::connect::awake_local`]; one that can't be asked
//!   is `daemon_unreachable`, hinting `--force`). Then [`propel_core::setup::remove`]: the units stopped, disabled and removed,
//!   `/usr/local/lib/propel`, the udev rule and the modprobe option. The daemon's own
//!   directories (`/var/lib/propel`, `/run/propel`: [`propel_core::setup::STATE_DIR`] and
//!   [`propel_core::setup::RUNTIME_DIR`], never a `PROPEL_HOME` or `PROPEL_RUN_DIR` of the
//!   caller's environment) stay unless `--purge`, which refuses storage that isn't Propel's.
//! - **macOS** ([`crate::mac`]): refused while the daemon is busy, as on Linux. It is ended, its worlds
//!   saved, and its runtime assets and what it keeps in its run directory removed; its data in
//!   `~/.propel` stays unless `--purge`. Everything goes by name: what somebody else has put in the
//!   same directories stays, and so does the Lima VM of earlier versions, which it says ([`OldVm`]). What
//!   they left beside it goes once it is gone.
//! - **Windows** ([`WslBridge`]): the distro holds every snapshot, image and volume, so an
//!   existing one is deleted only with `--purge` (`invalid_argument` without it), and while its
//!   daemon is busy, or can't be asked whether it is (`daemon_unreachable`: a daemon timing out
//!   mid-build is no idle one), only with `--force` too. Its daemon is asked even when the distro
//!   isn't listed as running (a listing that failed says so), and only a distro listed as running
//!   must answer: a sleeping one runs nothing. It is deleted as `vm destroy --force` deletes
//!   it, with the mirrored token, and then the rootfs download, and the distro's and cache
//!   directories when that empties them ([`WslBridge::purge`]). With no distro
//!   (never set up, or WSL no longer installed: [`WslBridge::distro_if_wsl`]) the
//!   leftovers go without `--purge`. The bridge's lock is held throughout and never unlinked
//!   after (a waiter would lock a removed file); a PC never set up gets no directory for it, but is
//!   asked for a distro all the same: it is registered with Windows, whatever became of the directory.
//!
//! Each run removes what is there, so a second one finds nothing and succeeds.

use crate::cli::{Host, UninstallArgs};
use crate::ctx::{Ctx, Platform};
use crate::handshake::busy_of;
use crate::mac::Left;
use crate::mac::old_vm::{self, OldVm};
use crate::wsl::{DISTRO, WslBridge};
use crate::{Out, emit_json, line};
use propel_core::setup::{DAEMON_SOCKET, RemoveOptions, RemoveReport, STATE_DIR};
use propel_core::{PropelError, Result};
use propel_proto::ErrorCode;
use serde::Serialize;
use std::io::Write;
use std::path::{Path, PathBuf};

/// [`Uninstalled::schema`].
const SCHEMA: &str = "propel.uninstall/v1";

/// What `propel-engine uninstall --json` prints.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Uninstalled {
    pub schema: &'static str,
    /// The WSL2 distro (Windows); `null` where the daemon ran on the host itself.
    pub vm: Option<VmRemoved>,
    /// The Lima VM of earlier versions, which stays (a Mac that has one).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_vm: Option<OldVm>,
    /// The systemd units stopped, disabled and removed (Linux).
    pub units: Vec<String>,
    /// Every file and directory removed.
    pub removed: Vec<PathBuf>,
    /// What `--purge` removed.
    pub purged: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VmRemoved {
    pub name: &'static str,
    /// It existed and was deleted.
    pub deleted: bool,
}

pub fn run(
    ctx: &Ctx,
    a: &UninstallArgs,
    host: Option<&Host>,
    o: Out,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    // Only Linux's own daemon socket names this host's daemon; anything else is another's.
    let own = |h: &Host| matches!(ctx.platform, Platform::Linux) && *h == Host::Unix(DAEMON_SOCKET.into());
    if let Some(h) = host.filter(|h| !own(h)) {
        return Err(PropelError::InvalidArgument(format!(
            "propel-engine uninstall removes this host's own daemon, not the one --host / PROPEL_HOST names ({h}): unset PROPEL_HOST, or run it on that host"
        )));
    }
    // The data stays without --purge: said only when there is some.
    let stays = |dir: PathBuf, there: bool, sudo: bool| {
        (there && !a.purge).then(|| (dir, again(sudo, a, false, true)))
    };
    let (r, kept) = match &ctx.platform {
        Platform::Linux => {
            let r = linux(ctx, a)?;
            let there = ctx.system.path(STATE_DIR).exists();
            (r, stays(Path::new("/").join(STATE_DIR), there, true))
        }
        Platform::Mac => {
            let left = crate::mac::left(ctx);
            let r = mac(ctx, left, a)?;
            (r, stays(ctx.propel_home.clone(), left.data, false))
        }
        Platform::Wsl(b) => {
            let mut sp = crate::ui::Spinner::transient(o.ui, o.quiet || o.json, std::time::Duration::ZERO);
            (
                crate::vm::with_progress(&mut sp, o, err, |say| wsl(b, a, say))?,
                None,
            )
        }
    };
    show(&r, kept.as_ref(), o, out)
}

/// `propel-engine uninstall` with `a`'s flags, and `--force` / `--purge` when `force` / `purge`
/// (`sudo` first on Linux): what a refusal suggests.
fn again(sudo: bool, a: &UninstallArgs, force: bool, purge: bool) -> String {
    format!(
        "{}propel-engine uninstall{}{}",
        if sudo { "sudo " } else { "" },
        if force || a.force { " --force" } else { "" },
        if purge || a.purge { " --purge" } else { "" }
    )
}

/// The `daemon_unreachable` refusal of an uninstall that can't ask `name` whether it is busy
/// (`e`): no idle one, as far as anyone knows; `hint` forces it.
fn unasked(name: &str, e: &PropelError, hint: &str) -> PropelError {
    crate::hinted(
        ErrorCode::DaemonUnreachable,
        format!("can't tell whether {name} is busy ({e}); uninstalling ends whatever it runs"),
        hint,
        serde_json::json!({ "kind": "daemon", "id": name }),
    )
}

/// The `in_use` refusal of an uninstall that would end what `what` runs; `hint` forces it.
fn busy(name: &str, what: &str, hint: &str) -> PropelError {
    crate::hinted(
        ErrorCode::InUse,
        format!("{name} runs {what}; uninstalling ends them"),
        hint,
        serde_json::json!({ "kind": "daemon", "id": name }),
    )
}

/// Refuses while the daemon of this host itself (Linux, a Mac) is busy, or can't be asked, unless
/// `--force`.
fn idle(ctx: &Ctx, a: &UninstallArgs) -> Result<()> {
    let on_mac = matches!(ctx.platform, Platform::Mac);
    let name = "the propel daemon";
    let force = again(!on_mac, a, true, false);
    if a.force {
        return Ok(());
    }
    let awake = if on_mac {
        crate::mac::awake(ctx)
    } else {
        crate::connect::awake_local(ctx, None)
    };
    if let Some((h, c)) = awake.map_err(|e| unasked(name, &e, &force))?
        && let Some(what) = busy_of(&h, &c.with_timeout(crate::connect::PROBE_TIMEOUT))
    {
        return Err(busy(name, &what, &force));
    }
    Ok(())
}

fn mac(ctx: &Ctx, left: Left, a: &UninstallArgs) -> Result<Uninstalled> {
    let mut r = Uninstalled {
        schema: SCHEMA,
        old_vm: OldVm::find(&ctx.propel_home),
        ..Uninstalled::default()
    };
    // What it keeps is something to remove only with --purge.
    if left.set_up || (left.kept && a.purge) {
        (r.removed, r.purged) = crate::mac::remove(ctx, a.force, a.purge, &|| idle(ctx, a))?;
    }
    r.removed.extend(old_vm::tidy(&ctx.propel_home)?);
    Ok(r)
}

fn linux(ctx: &Ctx, a: &UninstallArgs) -> Result<Uninstalled> {
    if !ctx.is_root {
        return Err(PropelError::EnvUnsupported {
            message: "propel-engine uninstall removes systemd units and files under /etc, so it needs root"
                .into(),
            remedy: Some(again(true, a, false, false)),
        });
    }
    idle(ctx, a)?;
    let RemoveReport {
        units,
        removed,
        purged,
    } = propel_core::setup::remove(
        &ctx.system,
        ctx.runner.as_ref(),
        &RemoveOptions { purge: a.purge },
    )?;
    Ok(Uninstalled {
        schema: SCHEMA,
        units,
        removed,
        purged,
        ..Uninstalled::default()
    })
}

fn wsl(b: &WslBridge, a: &UninstallArgs, say: &mut dyn FnMut(&str)) -> Result<Uninstalled> {
    let _lock = if b.home.is_dir() { Some(b.lock()?) } else { None };
    let distro = b.distro_if_wsl()?;
    if let Some(d) = &distro {
        if !a.purge {
            return Err(crate::hinted(
                ErrorCode::InvalidArgument,
                format!(
                    "{DISTRO} holds every snapshot, image and volume (the worlds) of this host: uninstalling deletes all of them, with no undo"
                ),
                &again(false, a, false, true),
                serde_json::json!({ "kind": "vm", "id": DISTRO }),
            ));
        }
        if !a.force
            && let Some(what) = distro_busy(b, d.running, a)?
        {
            return Err(busy(DISTRO, &what, &again(false, a, true, false)));
        }
    }
    let deleted = distro.is_some();
    let mut r = Uninstalled {
        schema: SCHEMA,
        vm: Some(VmRemoved {
            name: DISTRO,
            deleted,
        }),
        ..Uninstalled::default()
    };
    if b.delete(deleted, say)? {
        r.removed.push(b.token_path());
    }
    if a.purge {
        r.purged = b.purge()?;
    }
    Ok(r)
}

/// What the distro's daemon is busy with. It is asked whether or not the distro is listed as
/// `running` (a listing that failed reads as stopped); one that can't be asked in a distro listed as
/// running is no idle one (`daemon_unreachable`, which `--force` overrides), in any other nothing runs.
fn distro_busy(b: &WslBridge, running: bool, a: &UninstallArgs) -> Result<Option<String>> {
    match b.health() {
        Ok(h) => Ok(busy_of(&h, &b.client().with_timeout(b.timing.probe))),
        Err(e) if running => Err(unasked(
            &format!("the daemon in {DISTRO}"),
            &e,
            &again(false, a, true, false),
        )),
        Err(_) => Ok(None),
    }
}

/// `kept`: where the daemon's data stayed (without `--purge`), if there is some, and what removes it.
fn show(r: &Uninstalled, kept: Option<&(PathBuf, String)>, o: Out, out: &mut dyn Write) -> Result<()> {
    if o.json {
        return emit_json(out, r);
    }
    if o.quiet {
        return Ok(());
    }
    if let Some(vm) = &r.vm {
        line(
            out,
            if vm.deleted {
                format!("Deleted {} with everything in it.", vm.name)
            } else {
                format!("{} doesn't exist; nothing to delete.", vm.name)
            },
        )?;
    }
    if !r.units.is_empty() {
        line(out, format!("Stopped and disabled {}.", r.units.join(", ")))?;
    }
    for p in &r.removed {
        line(out, format!("  removed {}", p.display()))?;
    }
    for p in &r.purged {
        line(out, format!("  purged  {}", p.display()))?;
    }
    if r.vm.is_none() && r.units.is_empty() && r.removed.is_empty() && r.purged.is_empty() {
        line(out, "Nothing to remove: propel isn't set up here.")?;
    }
    if let Some(old) = &r.old_vm {
        line(
            out,
            format!(
                "The Lima VM of earlier versions is still there: {}",
                old.says().join("\n  ")
            ),
        )?;
    }
    if let Some((dir, purge)) = kept {
        line(
            out,
            format!(
                "Kept the daemon's data (snapshots, images, volumes) in {}: `{purge}` removes it.",
                dir.display()
            ),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
