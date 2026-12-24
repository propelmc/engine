//! `propel-engine uninstall [--force] [--purge]` (docs/api-v1.md, "Machine CLI"): the reverse of
//! `propel-engine setup` on this host. It removes this host's daemon, never the one `--host` /
//! `PROPEL_HOST` names: one naming another is refused (`invalid_argument`), not ignored.
//!
//! `--purge` means the same everywhere: the daemon's data (snapshots, images, volumes) goes too.
//! Without it, what holds that data stays — on macOS and Windows, the VM.
//!
//! - **Linux** (root): refused while the daemon is busy (its own answer, `Health.busy`) unless
//!   `--force`, asked without waking it ([`crate::connect::awake_local`]; one that can't be asked
//!   is `daemon_unreachable`, hinting `--force`). Then [`propel_core::setup::remove`]: the units stopped, disabled and removed,
//!   `/usr/local/lib/propel`, the udev rule and the modprobe option. The daemon's own
//!   directories (`/var/lib/propel`, `/run/propel`: [`propel_core::setup::STATE_DIR`] and
//!   [`propel_core::setup::RUNTIME_DIR`], never a `PROPEL_HOME` or `PROPEL_RUN_DIR` of the
//!   caller's environment) stay unless `--purge`, which refuses storage that isn't Propel's.
//! - **macOS, Windows** (a [`VmBridge`]): the VM holds every snapshot, image and volume, so an
//!   existing one is deleted only with `--purge` (`invalid_argument` without it), and while its
//!   daemon is busy, or can't be asked whether it is (`daemon_unreachable`: a daemon timing out
//!   mid-build is no idle one), only with `--force` too. Its daemon is asked even when the VM
//!   isn't listed as running (a listing that failed says so), and only a VM listed as running
//!   must answer: a sleeping VM runs nothing. It is deleted as `vm destroy --force` deletes
//!   it, with the mirrored token and the bridge's files, and the bridge's own state goes
//!   ([`VmBridge::purge_state`]: Lima's own state in its home; the rootfs download, and the
//!   distro's and cache directories when that empties them). With no VM
//!   (never set up, or its tool no longer installed: [`VmBridge::machine_if_tool`]) the
//!   leftovers go without `--purge`. The bridge's lock is held throughout and never unlinked
//!   after (a waiter would lock a removed file); a host never set up gets no directory for it,
//!   and is asked for a VM only where one outlives the bridge's home
//!   ([`VmBridge::vm_outlives_home`]: a WSL distro is registered machine-wide).
//!
//! - **macOS, the daemon on the Mac itself** ([`crate::native`]): refused while it is busy, as on
//!   Linux. The daemon is ended, its worlds saved, and its runtime assets and what it keeps in its run
//!   directory removed; its data in `~/.propel` stays unless `--purge`. Everything goes by name: what
//!   somebody else has put in the same directories stays. A Lima VM of an earlier setup is a part of
//!   Propel here as well: it goes with `--purge`, in the same run, and stays without. Whatever refuses
//!   either does so before any of the two goes.
//!
//! Each run removes what is there, so a second one finds nothing and succeeds.

use crate::bridge::VmBridge;
use crate::cli::{Host, UninstallArgs};
use crate::ctx::Ctx;
use crate::native::Left;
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Uninstalled {
    pub schema: &'static str,
    /// The bridge's VM (macOS, Windows); `null` where the daemon ran on the host itself.
    pub vm: Option<VmRemoved>,
    /// The systemd units stopped, disabled and removed (Linux).
    pub units: Vec<String>,
    /// Every file and directory removed.
    pub removed: Vec<PathBuf>,
    /// What `--purge` removed: the daemon's directories (Linux), the bridge's state.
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
    let own = |h: &Host| ctx.bridge.is_none() && *h == Host::Unix(DAEMON_SOCKET.into());
    if let Some(h) = host.filter(|h| !own(h)) {
        return Err(PropelError::InvalidArgument(format!(
            "propel-engine uninstall removes this host's own daemon, not the one --host / PROPEL_HOST names ({h}): unset PROPEL_HOST, or run it on that host"
        )));
    }
    let left = crate::native::left(ctx);
    let r = if ctx.bridge.is_none() && left == Left::default() {
        linux(ctx, a)?
    } else {
        let mut sp = crate::ui::Spinner::transient(o.ui, o.quiet || o.json, std::time::Duration::ZERO);
        crate::vm::with_progress(&mut sp, o, err, |say| client(ctx, left, a, say))?
    };
    // The data stays without --purge: said only when there is some.
    let kept = if a.purge {
        None
    } else if left.data {
        Some((ctx.propel_home.clone(), again(false, a, false, true)))
    } else {
        (ctx.bridge.is_none() && ctx.system.path(STATE_DIR).exists())
            .then(|| (Path::new("/").join(STATE_DIR), again(true, a, false, true)))
    };
    show(&r, kept.as_ref(), o, out)?;
    let vm_stays = r.vm.is_none() && ctx.bridge_home().is_some_and(|d| d.is_dir());
    if vm_stays && !a.purge && !o.json && !o.quiet {
        line(
            out,
            format!(
                "The Lima VM an earlier setup made stays, if it wasn't deleted since: `{}` deletes it too, with every snapshot and world in it.",
                again(false, a, false, true)
            ),
        )?;
    }
    Ok(())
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

/// Refuses while the daemon of this host itself (`on_mac`, or on Linux) is busy, or can't be asked,
/// unless `--force`.
fn idle(ctx: &Ctx, a: &UninstallArgs, on_mac: bool) -> Result<()> {
    let name = "the propel daemon";
    let force = again(!on_mac, a, true, false);
    if a.force {
        return Ok(());
    }
    let awake = if on_mac {
        crate::native::awake(ctx)
    } else {
        crate::connect::awake_local(ctx, None)
    };
    if let Some((h, c)) = awake.map_err(|e| unasked(name, &e, &force))?
        && let Some(what) = crate::vm::busy_of(&h, &c.with_timeout(crate::connect::PROBE_TIMEOUT))
    {
        return Err(busy(name, &what, &force));
    }
    Ok(())
}

/// macOS and Windows: what a daemon on the Mac itself `left`, and the bridge's VM.
fn client(ctx: &Ctx, left: Left, a: &UninstallArgs, say: &mut dyn FnMut(&str)) -> Result<Uninstalled> {
    let mut r = Uninstalled {
        schema: SCHEMA,
        vm: None,
        units: Vec::new(),
        removed: Vec::new(),
        purged: Vec::new(),
    };
    // Its data alone is something to remove only with --purge.
    let native = left.set_up || (left.data && a.purge);
    if native {
        crate::native::for_us(ctx)?;
        idle(ctx, a, true)?;
    }
    // An existing VM only goes with --purge: a run with something else to do leaves it.
    let vm = match ctx.bridge.as_deref().filter(|_| a.purge || !native) {
        Some(b) => Some((b, Doomed::find(b, a, &ctx.propel_home, left.data)?)),
        None => None,
    };
    if native {
        (r.removed, r.purged) = crate::native::remove(ctx, a.force, a.purge, &|| idle(ctx, a, true))?;
    }
    if let Some((b, vm)) = vm {
        let removed = crate::vm::delete(b, vm.exists, say)?;
        // Of a Mac that never had one there is nothing to say.
        r.vm = (!native || vm.exists).then(|| VmRemoved {
            name: b.name(),
            deleted: vm.exists,
        });
        r.removed.extend(removed);
        if a.purge {
            r.purged.extend(b.purge_state()?);
        }
    }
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
    idle(ctx, a, false)?;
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
        vm: None,
        units,
        removed,
        purged,
    })
}

/// The bridge's VM, which may go: nothing refuses it any more, and the bridge's lock is held until it
/// has.
struct Doomed {
    exists: bool,
    _lock: Option<propel_core::fsx::FileLock>,
}

impl Doomed {
    /// Refuses the VM's removal without `--purge`, and while it is busy without `--force`. `beside`:
    /// servers that ran without it left data in `home`, which goes with it.
    fn find(b: &dyn VmBridge, a: &UninstallArgs, home: &Path, beside: bool) -> Result<Doomed> {
        // Never set up here: no directory to lock in, none made for it, and no VM to ask about but
        // one registered machine-wide.
        let set_up = b.lock_path().parent().is_some_and(Path::is_dir);
        let lock = if set_up { Some(b.lock()?) } else { None };
        let vm = if set_up || b.vm_outlives_home() {
            b.machine_if_tool()?
        } else {
            None
        };
        if let Some(m) = &vm {
            if !a.purge {
                let beside = if beside {
                    format!(", but for those in {}", home.display())
                } else {
                    String::new()
                };
                return Err(crate::hinted(
                    ErrorCode::InvalidArgument,
                    format!(
                        "{} holds every snapshot, image and volume (the worlds) of this host{beside}: uninstalling deletes all of them, with no undo",
                        b.name()
                    ),
                    &again(false, a, false, true),
                    serde_json::json!({ "kind": "vm", "id": b.name() }),
                ));
            }
            if !a.force
                && let Some(what) = bridged_busy(b, m.running, a)?
            {
                return Err(busy(b.name(), &what, &again(false, a, true, false)));
            }
        }
        Ok(Doomed {
            exists: vm.is_some(),
            _lock: lock,
        })
    }
}

/// What the VM's daemon is busy with. It is asked whether or not the VM is listed as `running`
/// (a listing that failed reads as stopped); one that can't be asked in a VM listed as running
/// is no idle one (`daemon_unreachable`, which `--force` overrides), in any other nothing runs.
fn bridged_busy(b: &dyn VmBridge, running: bool, a: &UninstallArgs) -> Result<Option<String>> {
    match b.health() {
        Ok(h) => Ok(crate::vm::busy_of(&h, &b.client().with_timeout(b.timing().probe))),
        Err(e) if running => Err(unasked(
            &format!("the daemon in {}", b.name()),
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
