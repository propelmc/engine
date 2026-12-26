//! `propel-engine debug …` (hidden): developer tools. `boot` cold-boots a server in a microVM
//! (Linux, root); the rest talk to a running guest through its instance directory's `v.sock`.

use crate::cli::{
    DebugBootArgs, DebugCmd, DebugControlArgs, DebugExecArgs, DebugLogsArgs, DebugStepArgs, EgressArg,
    ExecOpts, InstanceArg,
};
use crate::ctx::Ctx;
use crate::{Out, line};
use propel_core::boot;
use propel_core::fc::config::VSOCK_UDS;
use propel_core::vsock::{self, Control};
use propel_core::{PropelError, Result};
use propel_proto::api::{BackendId, ClockFrom};
use propel_proto::control::Op;
#[cfg(target_os = "linux")]
use propel_proto::control::{RENEW_TIMEOUT, RenewRandomResult};
use propel_proto::guest::{DEFAULT_NAT_DNS, GuestServer, LaunchConfig, LaunchEgress, LaunchNetwork};
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub fn run(ctx: &Ctx, cmd: &DebugCmd, o: Out, out: &mut dyn Write, err: &mut dyn Write) -> Result<()> {
    match cmd {
        DebugCmd::Boot(a) => boot_cmd(ctx, a, o, out, err),
        DebugCmd::Step(a) => step(ctx, a, o, out),
        DebugCmd::Exec(a) => exec(ctx, a, o, out, err),
        DebugCmd::Logs(a) => logs(ctx, a, out),
        DebugCmd::Control(a) => control(ctx, a, out),
        DebugCmd::Compress(a) => propel_core::daemon::disk::compress_file(&a.src, &a.out, &a.index),
    }
}

fn uds(ctx: &Ctx, a: &InstanceArg) -> Result<PathBuf> {
    Ok(boot::find_instance_dir(&ctx.instances_dir(), a.instance.as_deref())?.join(VSOCK_UDS))
}

fn dur(d: propel_core::duration::HumanDuration) -> Duration {
    Duration::from_millis(d.as_millis().max(1))
}

fn step(ctx: &Ctx, a: &DebugStepArgs, o: Out, out: &mut dyn Write) -> Result<()> {
    // A non-zero `rc` is already a `step_failed` error.
    let r = vsock::step_clock(
        &uds(ctx, &a.instance)?,
        vsock::GuestClock::new(ClockFrom::Host, a.offset.as_millis()),
        !a.no_inject,
        dur(a.timeout),
    )?;
    let moved_ns = r.last.rt_after - r.first.rt_before;
    if o.json {
        return crate::emit_json(
            out,
            &json!({
                "rc": r.last.rc,
                "steps": r.steps,
                "offset_ms": a.offset.as_millis(),
                "target_ns": r.target_ns,
                "guest_wall_delta_ms": r.guest_wall_delta_ns as f64 / 1e6,
                "guest_wall_moved_ms": moved_ns as f64 / 1e6,
                "rng_injected": r.rng_injected,
                "inject_err": r.first.inject_err,
                "rt_before": r.first.rt_before,
                "rt_after": r.last.rt_after,
                "mono_before": r.first.mono_before,
                "mono_after": r.last.mono_after,
                "rng_changed": r.first.ur0 != r.last.ur1,
            }),
        );
    }
    line(
        out,
        format!(
            "READY rc={} steps={} offset={} guest wall moved {:.3} s, {:+.3} ms from target, {} entropy bytes injected",
            r.last.rc,
            r.steps,
            a.offset,
            moved_ns as f64 / 1e9,
            r.guest_wall_delta_ns as f64 / 1e6,
            r.rng_injected
        ),
    )
}

fn exec(ctx: &Ctx, a: &DebugExecArgs, o: Out, out: &mut dyn Write, err: &mut dyn Write) -> Result<()> {
    exec_at(&uds(ctx, &a.instance)?, &a.run, o, out, err)
}

/// `exec` against the guest behind `uds`.
pub fn exec_at(uds: &Path, opts: &ExecOpts, o: Out, out: &mut dyn Write, err: &mut dyn Write) -> Result<()> {
    let a = &opts.flags;
    if a.shell {
        let r = vsock::shell_exec(uds, &a.argv, dur(a.timeout))?;
        if o.json {
            crate::emit_json(out, &r)?;
        } else {
            write!(out, "{}", r.stdout).map_err(PropelError::internal)?;
            write!(err, "{}", r.stderr).map_err(PropelError::internal)?;
        }
        crate::exit_with(r.status);
        return Ok(());
    }
    let expect = a
        .expect
        .as_deref()
        .map(regex::Regex::new)
        .transpose()
        .map_err(|e| PropelError::InvalidArgument(format!("--expect: {e}")))?;
    let line_text = opts
        .line
        .as_deref()
        .expect("clap requires a line without --shell");
    let r = vsock::console_exec(uds, line_text, expect.as_ref(), dur(a.idle), dur(a.timeout))?;
    if o.json {
        return crate::emit_json(out, &r);
    }
    // Already ANSI-stripped.
    for l in &r.lines {
        line(out, l)?;
    }
    Ok(())
}

fn logs(ctx: &Ctx, a: &DebugLogsArgs, out: &mut dyn Write) -> Result<()> {
    logs_at(&uds(ctx, &a.instance)?, a.from, a.follow, out)
}

/// The Paper log of the guest behind `uds` from `from`, followed until SIGINT with `follow`.
pub fn logs_at(uds: &Path, from: u64, follow: bool, out: &mut dyn Write) -> Result<()> {
    let timeout = Duration::from_secs(10);
    let (mut c, _) = Control::connect(uds, timeout)?;
    if !follow {
        c.drain_logs(from, timeout, |l| line(out, &l.text))?;
        return Ok(());
    }
    boot::install_stop_signals();
    let mut failed = None;
    c.follow(
        from,
        || (!boot::stop_requested()).then_some(Duration::from_millis(250)),
        |l, _| match writeln!(out, "{}", l.text).and_then(|()| out.flush()) {
            Ok(()) => true,
            Err(e) => {
                failed = Some(e);
                false
            }
        },
    )?;
    failed.map_or(Ok(()), |e| Err(PropelError::internal(e)))
}

fn control(ctx: &Ctx, a: &DebugControlArgs, out: &mut dyn Write) -> Result<()> {
    let op: Op = serde_json::from_str(&a.request).map_err(|e| {
        PropelError::InvalidArgument(format!("{:?} is not a control request: {e}", a.request))
    })?;
    if op.is_stream() {
        return Err(PropelError::InvalidArgument(match op {
            Op::LogsFollow { .. } => "logs.follow streams: use `propel-engine debug logs --follow`".into(),
            op => format!(
                "{} takes more than one line: it is part of the API only",
                op.name()
            ),
        }));
    }
    let (mut c, _) = Control::connect(&uds(ctx, &a.instance)?, dur(a.timeout))?;
    let v: Value = c.call(op, dur(a.timeout))?;
    crate::emit_json(out, &v)
}

/// What `debug boot` boots, from its arguments alone.
#[derive(Debug, Clone, PartialEq)]
enum Server {
    /// A server directory, built into an image (at `out`, else in the instance dir) with this
    /// launch config.
    Dir {
        launch: Box<LaunchConfig>,
        out: Option<PathBuf>,
    },
    /// A built server image, which carries its own launch config.
    Image,
}

/// Checks `debug boot`'s arguments before anything touches the host, so a bad invocation fails
/// the same way everywhere (and before the root check).
fn boot_plan(a: &DebugBootArgs) -> Result<Server> {
    let invalid = |m: &str| Err(PropelError::InvalidArgument(m.into()));
    boot::check_extra_ports(&a.ports)?;
    if a.server.is_file() {
        if a.heap_mib.is_some()
            || !a.java_args.is_empty()
            || !a.dns.is_empty()
            || a.image.is_some()
            || a.egress.is_some()
        {
            return invalid(
                "--heap-mib, --java-arg, --egress, --dns and --image apply to a server directory; an image carries its launch config",
            );
        }
        return Ok(Server::Image);
    }
    if !a.server.is_dir() {
        return Err(PropelError::NotFound {
            kind: "server".into(),
            id: a.server.display().to_string(),
        });
    }
    if a.bake && a.image.is_none() {
        return invalid("--bake of a directory needs --image OUT (the baked image)");
    }
    boot::check_java_args(&a.java_args)?;
    let heap = a
        .heap_mib
        .unwrap_or_else(|| propel_core::recipe::default_heap_mib(GuestServer::Paper, a.memory_mib));
    if heap >= a.memory_mib {
        return Err(PropelError::InvalidArgument(format!(
            "--heap-mib {heap} must be smaller than --memory-mib {}",
            a.memory_mib
        )));
    }
    let network = match a.egress.unwrap_or(EgressArg::None) {
        EgressArg::None if !a.dns.is_empty() => return invalid("--dns needs --egress nat"),
        EgressArg::None => LaunchNetwork::default(),
        EgressArg::Nat => LaunchNetwork {
            egress: LaunchEgress::Nat,
            dns: if a.dns.is_empty() {
                DEFAULT_NAT_DNS.to_vec()
            } else {
                a.dns.clone()
            },
            ..LaunchNetwork::default()
        },
    };
    let mut launch = LaunchConfig::new(propel_core::resolved::jvm_args(
        GuestServer::Paper,
        BackendId::Firecracker,
        a.memory_mib,
        a.vcpus,
        heap,
        &a.java_args,
    ));
    launch.debug_exec = true;
    launch.network = network;
    launch
        .validate()
        .map_err(|e| PropelError::InvalidArgument(e.to_string()))?;
    Ok(Server::Dir {
        launch: Box::new(launch),
        out: a.image.clone(),
    })
}

#[cfg(not(target_os = "linux"))]
fn boot_cmd(_: &Ctx, a: &DebugBootArgs, _: Out, _: &mut dyn Write, _: &mut dyn Write) -> Result<()> {
    boot_plan(a)?;
    Err(PropelError::EnvUnsupported {
        message: "`propel-engine debug boot` runs Firecracker, which needs Linux with KVM".into(),
        remedy: Some("run it on a Linux host".into()),
    })
}

#[cfg(target_os = "linux")]
fn boot_cmd(ctx: &Ctx, a: &DebugBootArgs, o: Out, out: &mut dyn Write, err: &mut dyn Write) -> Result<()> {
    let server = boot_plan(a)?;
    if !ctx.is_root {
        return Err(PropelError::EnvUnsupported {
            message: "`propel-engine debug boot` needs root (netns slots, iptables, setns)".into(),
            remedy: Some("run it with sudo".into()),
        });
    }
    let id = boot::debug_instance_id();
    let dir = ctx.instances_dir().join(&id);
    std::fs::create_dir_all(&dir).map_err(|e| PropelError::io("create", &dir, e))?;
    let result = hold(ctx, a, server, &id, &dir, o, out, err);
    if !a.keep {
        let _ = std::fs::remove_dir_all(&dir);
    }
    result
}

/// Builds or reads the server image, boots it, and holds it until SIGINT/SIGTERM (or ready,
/// with `--exit-when-ready`; a bake shuts down and fscks).
#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
fn hold(
    ctx: &Ctx,
    a: &DebugBootArgs,
    server: Server,
    id: &str,
    dir: &std::path::Path,
    o: Out,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    use propel_core::assets::AssetStore;
    use propel_core::assets::installed::InstalledAssets;
    use propel_core::boot::host::{BootSpec, Instance};
    use propel_core::net::slots::SlotNet;
    use propel_proto::guest::GuestMode;

    let mode = if a.bake { GuestMode::Bake } else { GuestMode::Run };
    let store = AssetStore::new(&ctx.propel_home);
    let assets = InstalledAssets::read(&store).ok_or_else(|| PropelError::EnvUnsupported {
        message: format!("no runtime assets under {}", store.runtime.display()),
        remedy: Some("sudo propel-engine setup".into()),
    })?;
    let progress = |err: &mut dyn Write, s: String| {
        if !o.quiet {
            let _ = writeln!(err, "{s}");
        }
    };
    let (image, run_network) = match server {
        Server::Dir { launch, out: img } => {
            let img = img.unwrap_or_else(|| dir.join("server.ext4"));
            progress(
                err,
                format!("Building {} from {}", img.display(), a.server.display()),
            );
            let mib = boot::build_server_image(&a.server, &img, mode, &launch)?;
            progress(err, format!("  {mib} MiB ext4"));
            (img, launch.network)
        }
        Server::Image => (a.server.clone(), boot::read_launch(&a.server)?.network),
    };
    let spec = BootSpec {
        program: assets.firecracker_path(),
        kernel: assets.kernel_path(),
        rootfs: assets.rootfs.path.clone(),
        server_image: std::path::absolute(&image).map_err(|e| PropelError::io("resolve", &image, e))?,
        mode,
        vcpus: a.vcpus,
        mem_mib: a.memory_mib,
        fast_boot: false,
        net: SlotNet::default(),
        slot: a.slot,
        // The image's launch config records the egress, which the slot must match.
        egress: LaunchEgress::for_mode(mode, &run_network),
        extra_ports: a.ports.clone(),
        dir: dir.to_path_buf(),
        id: id.to_owned(),
        cgroup: !a.no_cgroup,
        behind: None,
        ready_timeout: dur(a.timeout),
        forward: true,
        ready_log: None,
        fail_on_log: Default::default(),
        started: Default::default(),
        noted: Default::default(),
        // A debug boot is Firecracker's (its STEP and image tooling are).
        gvisor: None,
    };
    progress(err, format!("Booting {id} ({mode:?}) in slot {} …", a.slot));
    boot::install_stop_signals();
    let mut inst = Instance::boot(&spec, &mut |line| progress(err, line))?;
    let b = inst.booted.clone();
    progress(
        err,
        format!(
            "Ready in {:.0} ms{}: direct {}{}",
            b.timings_ms.boot_ms,
            b.paper_done_secs
                .map_or_else(String::new, |s| format!(" (Paper Done {s:.3} s)")),
            b.direct,
            b.host.map(|h| format!(", host {h}")).unwrap_or_default()
        ),
    );
    if mode == GuestMode::Bake {
        let (exit_code, _) = inst.finish_bake(dur(a.timeout))?;
        let fsck = boot::fsck(&image)?;
        let report =
            json!({ "booted": b, "bake": { "image": image, "paper_exit_code": exit_code, "fsck": fsck } });
        return if o.json {
            crate::emit_json(out, &report)
        } else {
            line(
                out,
                format!(
                    "Baked {} (Paper exit {exit_code}, e2fsck {fsck})",
                    image.display()
                ),
            )
        };
    }
    if o.json {
        crate::emit_json(out, &b)?;
    } else {
        line(out, format!("{}  {}", b.id, b.dir.display()))?;
    }
    out.flush().map_err(PropelError::internal)?;
    if a.exit_when_ready {
        return Ok(());
    }
    // As a build's last question, it ends the guest's watch over a server that starts.
    if let Ok((mut c, _)) = Control::connect(&b.dir.join(VSOCK_UDS), dur(a.timeout)) {
        let _ = c.call::<RenewRandomResult>(Op::RenewRandom, RENEW_TIMEOUT);
    }
    loop {
        if boot::stop_requested() {
            progress(err, "Stopping".into());
            return Ok(());
        }
        if let Some(st) = inst.exited() {
            return Err(inst.crashed(st));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(all(test, unix))]
mod tests;
