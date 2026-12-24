//! `propel-engine doctor` and `propel-engine setup`: the host-facing commands.
//! Human output is a checklist with one plain-English line per item and the exact fix command
//! under anything that failed; `--json` prints the core report types verbatim.

use crate::Out;
use crate::cli::SetupArgs;
use crate::ctx::{Ctx, HostSnapshot, ProbeDepth};
use crate::ui::{Spinner, Style};
use propel_core::assets::installed::InstalledAssets;
use propel_core::assets::{
    AssetLock, AssetPlan, AssetStore, DownloadStats, Progress, ProviderKind, RuntimeAssets, provider_for,
};
use propel_core::digest::Digest;
use propel_core::doctor::{self, AssetsStatus, Check, DoctorReport, Os, Status};
use propel_core::manifest::Arch;
use propel_core::probe::{self, HostFacts, KvmVerdict};
use propel_core::setup::{self, IntegrateOptions, SystemReport};
use propel_core::{PropelError, Result};
use propel_proto::api::BackendId;
use serde::Serialize;
use std::cell::RefCell;
use std::io::Write;
use std::path::Path;
use std::time::Instant;

fn w(out: &mut dyn Write, s: impl AsRef<str>) -> Result<()> {
    writeln!(out, "{}", s.as_ref()).map_err(PropelError::internal)
}

fn mark(st: Status, s: Style) -> String {
    match st {
        Status::Pass => s.ok("✓"),
        Status::Warn => s.warn("!"),
        Status::Fail => s.error("✗"),
        Status::Skip => s.dim("–"),
    }
}

/// `propel-engine 0.1.0 · macOS arm64 · Apple M3 Pro`: the one header `doctor` and `setup` print.
pub fn header(os: Os, arch: &str, cpu: Option<&str>, env: Option<&str>, s: Style) -> String {
    let (os, arch) = match (os, arch) {
        (Os::Macos, "aarch64") => ("macOS", "arm64"),
        (Os::Macos, a) => ("macOS", a),
        (Os::Linux, a) => ("Linux", a),
        (Os::Windows, "x86_64") => ("Windows", "x64"),
        (Os::Windows, a) => ("Windows", a),
    };
    let mut h = format!(
        "{} {}",
        s.accent(s.paint(crate::ui::Paint::Strong, "propel-engine")),
        env!("CARGO_PKG_VERSION")
    );
    h.push_str(&s.dim(format!(" · {os} {arch}")));
    if let Some(c) = cpu {
        h.push_str(&s.dim(format!(" · {c}")));
    }
    if let Some(e) = env {
        h.push_str(&s.dim(format!(" · {e}")));
    }
    h
}

/// The checklist, aligned, with a `hint:` (the command that fixes it) under anything that
/// didn't pass. `verbose` adds each check's internals.
pub fn render_checks(out: &mut dyn Write, checks: &[Check], s: Style, verbose: bool) -> Result<()> {
    let width = checks.iter().map(|c| c.title.chars().count()).max().unwrap_or(0);
    // Under the summary column: mark, space, title, two spaces.
    let pad = " ".repeat(width + 4);
    for c in checks {
        w(
            out,
            format!(
                "{} {}  {}",
                mark(c.status, s),
                s.pad(crate::ui::Paint::Plain, &c.title, width),
                c.summary
            ),
        )?;
        if let Some(f) = &c.fix
            && matches!(c.status, Status::Fail | Status::Warn | Status::Skip)
        {
            w(out, format!("{pad}{} {}", s.dim("hint:"), s.accent(f)))?;
        }
        if verbose && let Some(d) = &c.detail {
            w(out, format!("{pad}{}", s.dim(d)))?;
        }
    }
    Ok(())
}

pub fn render_doctor(out: &mut dyn Write, r: &DoctorReport, s: Style, verbose: bool) -> Result<()> {
    let h = &r.host;
    let env = h.env.map(|e| e.to_string());
    w(out, header(h.os, &h.arch, h.cpu.as_deref(), env.as_deref(), s))?;
    w(out, "")?;
    render_checks(out, &r.checks, s, verbose)?;
    w(out, "")?;
    let fails = r.checks.iter().filter(|c| c.status == Status::Fail).count();
    if fails == 0 && r.backend == Some(BackendId::Hvf) {
        w(
            out,
            format!(
                "{} this Mac can run Propel (its daemon starts on demand and ends when unused).",
                s.ok("Ready:")
            ),
        )
    } else if fails == 0 && h.os == Os::Macos {
        w(
            out,
            format!(
                "{} this Mac can run Propel (its Linux VM, propel-vm, starts on demand and sleeps when unused).",
                s.ok("Ready:")
            ),
        )
    } else if fails == 0 && h.os == Os::Windows {
        w(
            out,
            format!(
                "{} this PC can run Propel (its WSL2 distro, propel, starts on demand and stops when unused).",
                s.ok("Ready:")
            ),
        )
    } else if fails == 0 {
        let backing = r
            .memory_backing
            .as_ref()
            .map(|b| format!(" (memory backing: {})", b.mode.as_str()))
            .unwrap_or_default();
        w(
            out,
            format!("{} this host can run Propel{backing}.", s.ok("Ready:")),
        )
    } else {
        let p = if fails == 1 { "problem" } else { "problems" };
        w(
            out,
            format!(
                "{}: run the hints above, then {} again.",
                s.error(format!("{fails} {p}")),
                s.accent("propel-engine doctor")
            ),
        )
    }
}

pub fn assets_status(ctx: &Ctx, arch: Arch, backend: BackendId) -> AssetsStatus {
    AssetsStatus::evaluate_for(
        &AssetStore::new(&ctx.propel_home),
        &AssetLock::embedded(),
        arch,
        (ctx.payload)(),
        backend,
    )
}

pub fn doctor(ctx: &Ctx, a: &crate::cli::DoctorArgs, o: Out, out: &mut dyn Write) -> Result<()> {
    use crate::cli::BackendArg;
    // Propel's own VMs need no Lima, so its programs aren't run to look at one.
    let depth = match native_wanted(ctx, a.backend) {
        Ok(true) if cfg!(target_os = "macos") => ProbeDepth::Quick,
        _ => ProbeDepth::Full,
    };
    let report = match ctx.probe(depth) {
        HostSnapshot::Linux(f) => {
            // Doctor reports on the backend asked for, even where it can't run.
            let backend = match a.backend {
                BackendArg::Auto => doctor::auto_backend(&f),
                BackendArg::Firecracker => BackendId::Firecracker,
                BackendArg::Gvisor => BackendId::Gvisor,
                BackendArg::Hvf => return Err(hvf_needs_a_mac()),
            };
            doctor::linux_report_for(&f, assets_status(ctx, f.arch, backend), backend)
        }
        HostSnapshot::Macos(m) if native_wanted(ctx, a.backend)? => crate::native::doctor(ctx, &m),
        HostSnapshot::Macos(m) => {
            let mut r = doctor::macos_report(&m);
            if let Some(b) = &ctx.bridge {
                let lima_ok = r
                    .checks
                    .iter()
                    .any(|c| c.id == "lima" && c.status == Status::Pass);
                r.extend(crate::vm::doctor_checks(b.as_ref(), lima_ok));
            }
            r
        }
        HostSnapshot::Windows(wf) => {
            let mut r = doctor::windows_report(&wf);
            if let Some(b) = &ctx.bridge {
                let wsl_ok = r.checks.iter().any(|c| c.id == "wsl" && c.status == Status::Pass);
                r.extend(crate::vm::doctor_checks(b.as_ref(), wsl_ok));
            }
            r
        }
    };
    if o.json {
        crate::emit_json(out, &report)?;
    } else if !o.quiet {
        render_doctor(out, &report, o.style(), o.verbose > 0)?;
    }
    match report.failure() {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Setup progress: each step a phase of the spinner on stderr.
struct SpinnerProgress<'a, 'w> {
    sp: &'a RefCell<Spinner<'w>>,
}

impl Progress for SpinnerProgress<'_, '_> {
    fn step(&self, msg: &str) {
        self.sp.borrow_mut().step(msg);
    }
}

#[derive(Debug, Serialize)]
pub struct SetupResult {
    pub schema: &'static str,
    /// Assets were (re)installed by this run; `false` = already installed, nothing downloaded.
    pub fresh: bool,
    pub provider: ProviderKind,
    /// The runtime installed: what `propel-engine serve --backend auto` runs here.
    pub backend: BackendId,
    pub arch: Arch,
    pub assets_hash: Digest,
    pub summary: String,
    pub downloads: DownloadStats,
    pub elapsed_ms: u64,
    pub runtime: RuntimeAssets,
    /// What of the system was set up for the daemon; absent on macOS, where nothing is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<SystemReport>,
}

/// Whether `--backend` means Propel's own VMs on this Mac: asked for (`hvf`), or `auto` where they are
/// set up ([`crate::native`]); else the Lima VM, which they take the place of: naming what runs in it
/// is refused then.
fn native_wanted(ctx: &Ctx, arg: crate::cli::BackendArg) -> Result<bool> {
    use crate::cli::BackendArg;
    match arg {
        BackendArg::Hvf => Ok(true),
        BackendArg::Auto => Ok(ctx.native),
        BackendArg::Firecracker | BackendArg::Gvisor if ctx.native => Err(PropelError::EnvUnsupported {
            message: "this Mac runs Propel's own VMs; Firecracker and gVisor run in the Lima VM instead"
                .into(),
            remedy: Some("propel-engine uninstall, then propel-engine setup".into()),
        }),
        BackendArg::Firecracker | BackendArg::Gvisor => Ok(false),
    }
}

/// The client's machine and its checks, as `doctor` shows them; fails if one of them did.
fn show_host(out: &mut dyn Write, r: &DoctorReport, o: Out) -> Result<()> {
    if !o.json && !o.quiet {
        let s = o.style();
        w(
            out,
            header(r.host.os, &r.host.arch, r.host.cpu.as_deref(), None, s),
        )?;
        w(out, "")?;
        render_checks(out, &r.checks, s, o.verbose > 0)?;
    }
    r.failure().map_or(Ok(()), Err)
}

/// `propel-engine setup` on macOS and Windows: the host checked (`r`, doctor's report), then the
/// bridge's VM set up with this build's daemon ([`crate::bridge::VmBridge::setup`]). `missing`
/// is the error (and remedy) without a bridge: a fake probe of the other platform.
#[allow(clippy::too_many_arguments)]
fn bridge_setup(
    ctx: &Ctx,
    r: &DoctorReport,
    shape: propel_core::macos::VmShape,
    missing: (&str, &str),
    a: &SetupArgs,
    o: Out,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    show_host(out, r, o)?;
    if !o.json && !o.quiet {
        w(out, "")?;
    }
    let b = ctx.bridge.as_ref().ok_or_else(|| PropelError::EnvUnsupported {
        message: missing.0.into(),
        remedy: Some(missing.1.into()),
    })?;
    let mut sp = Spinner::new(o.ui, o.quiet || o.json, err);
    let report = b.setup(shape, a.force, &mut |msg| {
        sp.step(msg);
    })?;
    sp.finish_phase(None);
    drop(sp);
    if o.json {
        return crate::emit_json(out, &report);
    }
    if o.quiet {
        return Ok(());
    }
    crate::vm::setup_lines(&report, o.style())
        .iter()
        .try_for_each(|l| w(out, l))
}

fn macos_setup(
    ctx: &Ctx,
    m: &propel_core::macos::MacFacts,
    a: &SetupArgs,
    o: Out,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    let r = doctor::macos_report(m);
    let shape = propel_core::macos::VmShape::default_for(m);
    let missing = (
        "the Lima bridge is part of the macOS build of propel-engine",
        "run `propel-engine setup` on the Mac itself",
    );
    bridge_setup(ctx, &r, shape, missing, a, o, out, err)
}

/// WSL2 sizes its VM from `.wslconfig`: the shape is unused there.
fn windows_setup(
    ctx: &Ctx,
    wf: &propel_core::windows::WinFacts,
    a: &SetupArgs,
    o: Out,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    let r = doctor::windows_report(wf);
    let shape = propel_core::macos::VmShape {
        cpus: wf.cpus.unwrap_or(0),
        memory_gib: 0,
        disk_gib: 0,
        nested: true,
    };
    let missing = (
        "the WSL2 bridge is part of the Windows build of propel-engine",
        "run `propel-engine setup` on the Windows PC itself",
    );
    bridge_setup(ctx, &r, shape, missing, a, o, out, err)
}

/// The backend `--backend` names on this host: `auto` is Firecracker where KVM works (or works
/// for root), else gVisor; `firecracker` needs KVM (refused with doctor's reason otherwise).
pub fn choose_backend(arg: crate::cli::BackendArg, f: &HostFacts) -> Result<BackendId> {
    use crate::cli::BackendArg;
    match arg {
        BackendArg::Gvisor => Ok(BackendId::Gvisor),
        BackendArg::Hvf => Err(hvf_needs_a_mac()),
        BackendArg::Firecracker => require_kvm(f).map(|()| BackendId::Firecracker),
        BackendArg::Auto => Ok(match require_kvm(f) {
            Ok(()) => BackendId::Firecracker,
            Err(_) => BackendId::Gvisor,
        }),
    }
}

fn hvf_needs_a_mac() -> PropelError {
    PropelError::EnvUnsupported {
        message: "--backend hvf (Hypervisor.framework) needs macOS".into(),
        remedy: Some("leave --backend out, or use firecracker or gvisor".into()),
    }
}

/// Setup refuses a host doctor would fail on KVM: the assets would never run there.
fn require_kvm(f: &HostFacts) -> Result<()> {
    match probe::kvm_verdict(f, Some(probe::classify(f).env)) {
        KvmVerdict::Usable | KvmVerdict::RootOnly => Ok(()),
        KvmVerdict::Unusable { summary, fix } => Err(PropelError::EnvUnsupported {
            message: summary,
            remedy: fix,
        }),
    }
}

/// The runtime assets `setup` is to install.
pub struct Assets {
    lock: AssetLock,
    plan: AssetPlan,
    store: AssetStore,
}

/// What [`Assets::ensure`] found or installed.
pub struct Ensured {
    runtime: RuntimeAssets,
    downloads: DownloadStats,
    fresh: bool,
    provider: ProviderKind,
}

impl Assets {
    /// `backend`'s, from the embedded lock or that in the file `lock` (`--assets-lock`). Fails before
    /// anything is downloaded: a dev build can't produce a bootable rootfs.
    pub fn plan(ctx: &Ctx, lock: Option<&Path>, arch: Arch, backend: BackendId) -> Result<Assets> {
        let payload = (ctx.payload)()?;
        let lock = match lock {
            Some(p) => AssetLock::from_file(p)?,
            None => AssetLock::embedded(),
        };
        Ok(Assets {
            plan: AssetPlan::for_backend(&lock, arch, payload, backend)?,
            store: AssetStore::new(&ctx.propel_home),
            lock,
        })
    }

    pub fn summary(&self) -> String {
        self.plan.summary()
    }

    /// Whether what is installed is of another build than this one, or damaged.
    pub fn outdated(&self) -> bool {
        InstalledAssets::read_for(&self.store, self.plan.backend).is_none_or(|i| i.outdated(&self.plan))
    }

    /// Whether others stand in for Propel's own e2fsprogs, which couldn't be had when they were to be
    /// installed.
    fn lacks_e2fsprogs(&self) -> bool {
        InstalledAssets::read_for(&self.store, self.plan.backend)
            .and_then(|i| i.e2fsprogs)
            .is_some_and(|e| e.missing.is_some())
    }

    /// Installs them unless they are there (or `force`); `starts` is called before the first of
    /// `progress`.
    pub fn ensure(
        &self,
        ctx: &Ctx,
        force: bool,
        progress: &dyn Progress,
        starts: impl FnOnce(),
    ) -> Result<Ensured> {
        let Assets { lock, plan, store } = self;
        let installed = (!force)
            .then(|| InstalledAssets::read_for(store, plan.backend))
            .flatten()
            .filter(|i| i.mismatch(plan).is_none() && !i.outdated(plan));
        if let Some(i) = installed {
            return Ok(Ensured {
                runtime: i.runtime(),
                downloads: DownloadStats::default(),
                fresh: false,
                provider: i.provider,
            });
        }
        starts();
        let fallback;
        let provider = match &ctx.provider {
            Some(p) => p.as_ref(),
            None => {
                fallback = provider_for(lock.provider, ctx.transport.clone());
                fallback.as_ref()
            }
        };
        let (runtime, downloads) = provider.ensure(plan, store, progress)?;
        InstalledAssets::new(plan, provider.kind(), &runtime).write(store)?;
        Ok(Ensured {
            runtime,
            downloads,
            fresh: true,
            provider: provider.kind(),
        })
    }

    /// [`Assets::ensure`] as `setup` does it, the progress on `err`. The result says nothing yet of the
    /// system, nor how long all of the setup took.
    fn install(&self, ctx: &Ctx, a: &SetupArgs, o: Out, err: &mut dyn Write) -> Result<SetupResult> {
        let sp = RefCell::new(Spinner::new(o.ui, o.quiet || o.json, err));
        let starts = || {
            sp.borrow_mut()
                .set_phase("Installing runtime assets", &self.summary())
        };
        let force = a.force || self.lacks_e2fsprogs();
        let done = self.ensure(ctx, force, &SpinnerProgress { sp: &sp }, starts)?;
        sp.borrow_mut().finish_phase(None);
        Ok(SetupResult {
            schema: "propel.setup/v1",
            fresh: done.fresh,
            provider: done.provider,
            backend: self.plan.backend,
            arch: self.plan.arch,
            assets_hash: done.runtime.assets_hash,
            summary: self.summary(),
            downloads: done.downloads,
            elapsed_ms: 0,
            runtime: done.runtime,
            system: None,
        })
    }
}

/// `propel-engine setup --backend hvf`: the assets of Propel's own VMs. Nothing of the system is
/// touched: with them in place the next command starts the daemon by itself ([`crate::native`]). One
/// that runs is replaced if it is idle.
fn native_setup(
    ctx: &Ctx,
    m: &propel_core::macos::MacFacts,
    a: &SetupArgs,
    t0: Instant,
    o: Out,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    crate::native::usable(ctx)?;
    // Before anything else makes them: they are to be this user's alone.
    ctx.store().make_dirs()?;
    let mut r = crate::native::doctor(ctx, m);
    // What this installs, and brings up to date.
    r.checks
        .retain(|c| c.status != Status::Skip && !matches!(c.id.as_str(), "e2fsprogs" | "assets" | "daemon"));
    show_host(out, &r, o)?;
    let mut result = Assets::plan(ctx, a.assets_lock.as_deref(), Arch::Aarch64, BackendId::Hvf)?
        .install(ctx, a, o, err)?;
    let assets_secs = t0.elapsed().as_secs_f64();
    let daemon = crate::native::refresh(ctx)?;
    let elapsed = t0.elapsed();
    result.elapsed_ms = elapsed.as_millis() as u64;
    if o.json {
        return crate::emit_json(out, &result);
    }
    if o.quiet {
        return Ok(());
    }
    let mut rows = vec![("Runtime assets", assets_row(&result, assets_secs))];
    if let Some(e) = &result.runtime.e2fsprogs {
        let which = propel_core::tool::Source::find().map(|s| s.to_string());
        let which = which.unwrap_or_else(|| format!("Propel's own ({})", e.version));
        rows.push(match &e.missing {
            None => ("e2fsprogs", which),
            Some(why) => (
                "e2fsprogs",
                format!("{which}, not Propel's own {}: {why}", e.version),
            ),
        });
    }
    rows.push(("Daemon", daemon));
    render_rows(
        out,
        &rows,
        &result,
        elapsed.as_secs_f64(),
        o.style(),
        o.verbose > 0,
    )?;
    if ctx.bridge_home().is_some_and(|d| d.is_dir()) {
        w(
            out,
            "The Lima VM an earlier setup made is no longer used. It still holds its own snapshots and worlds: `propel-engine vm status` shows it, `propel-engine vm destroy --force` deletes it with them.",
        )?;
    }
    Ok(())
}

pub fn setup(ctx: &Ctx, a: &SetupArgs, o: Out, out: &mut dyn Write, err: &mut dyn Write) -> Result<()> {
    let t0 = Instant::now();
    let native = native_wanted(ctx, a.backend);
    // A Mac's Lima, looked for only where its VM is to be set up.
    let depth = match native {
        Ok(false) if cfg!(target_os = "macos") => ProbeDepth::Full,
        _ => ProbeDepth::Quick,
    };
    let facts = match ctx.probe(depth) {
        HostSnapshot::Macos(m) => {
            return if native? {
                native_setup(ctx, &m, a, t0, o, out, err)
            } else {
                macos_setup(ctx, &m, a, o, out, err)
            };
        }
        HostSnapshot::Windows(_) if a.backend == crate::cli::BackendArg::Hvf => {
            return Err(hvf_needs_a_mac());
        }
        HostSnapshot::Windows(wf) => return windows_setup(ctx, &wf, a, o, out, err),
        HostSnapshot::Linux(f) => f,
    };
    if !ctx.is_root {
        return Err(PropelError::EnvUnsupported {
            message: format!(
                "propel-engine setup installs into {} and /etc, so it needs root",
                ctx.propel_home.display()
            ),
            remedy: Some(format!(
                "sudo propel-engine setup{}",
                if a.ci { " --ci" } else { "" }
            )),
        });
    }
    let backend = choose_backend(a.backend, &facts)?;
    let assets = Assets::plan(ctx, a.assets_lock.as_deref(), facts.arch, backend)?;
    if !o.json && !o.quiet {
        let env = probe::classify(&facts).env.to_string();
        w(
            out,
            header(
                Os::Linux,
                facts.arch.as_str(),
                facts.cpu_model.as_deref(),
                Some(&env),
                o.style(),
            ),
        )?;
        w(out, "")?;
    }
    let mut result = assets.install(ctx, a, o, err)?;
    let assets_secs = t0.elapsed().as_secs_f64();

    // Asked, never woken: one running another build is restarted onto this one, unless it has
    // work or can't be asked — then it keeps running what it runs until its next restart.
    let daemon = || match crate::connect::awake_local(ctx, None) {
        Ok(None) => setup::RunningDaemon::Stopped,
        Ok(Some((h, _))) => setup::RunningDaemon::Running {
            busy: h.is_busy(),
            build_id: h.build_id,
        },
        Err(_) => setup::RunningDaemon::Unknown,
    };
    result.system = Some(setup::integrate(
        &ctx.system,
        ctx.runner.as_ref(),
        &IntegrateOptions {
            // The udev rule opens /dev/kvm to everyone; a host without one gets none.
            ci: a.ci && backend == BackendId::Firecracker,
            exe: &ctx.exe,
            member: ctx.sudo_user.as_deref(),
            force_gvisor: a.backend == crate::cli::BackendArg::Gvisor,
            build_id: env!("PROPEL_BUILD_ID_RESOLVED"),
            daemon: &daemon,
        },
    )?);
    let elapsed = t0.elapsed();
    result.elapsed_ms = elapsed.as_millis() as u64;
    if o.json {
        return crate::emit_json(out, &result);
    }
    let Some(system) = result.system.as_ref().filter(|_| !o.quiet) else {
        return Ok(());
    };
    render_setup(
        out,
        &result,
        system,
        assets_secs,
        elapsed.as_secs_f64(),
        o.style(),
        o.verbose > 0,
    )
}

fn change_word(c: setup::Change) -> &'static str {
    match c {
        setup::Change::Unchanged => "already in place",
        setup::Change::Created => "installed",
        setup::Change::Updated => "updated",
    }
}

/// What became of the runtime assets.
fn assets_row(r: &SetupResult, secs: f64) -> String {
    if r.fresh {
        let mib = r.downloads.bytes as f64 / (1 << 20) as f64;
        format!(
            "installed in {secs:.1} s ({} downloads, {mib:.0} MiB) — {}",
            r.downloads.downloads, r.summary
        )
    } else {
        format!("already installed — {}", r.summary)
    }
}

/// What `setup` did on Linux.
fn render_setup(
    out: &mut dyn Write,
    r: &SetupResult,
    system: &SystemReport,
    assets_secs: f64,
    total_secs: f64,
    s: Style,
    verbose: bool,
) -> Result<()> {
    let group = match (&system.group, &system.member_added) {
        (g, Some(u)) => format!(
            "{}; added {u} (log out and back in to use propel-engine without sudo)",
            if *g == setup::Change::Created {
                "created"
            } else {
                "exists"
            }
        ),
        (setup::Change::Created, None) => "created".into(),
        _ => "already in place".into(),
    };
    let backend = match r.backend {
        BackendId::Firecracker => "Firecracker microVMs".to_owned(),
        BackendId::Gvisor => propel_core::gvisor::SUMMARY.replace("no KVM: gVisor", "gVisor sandboxes"),
        BackendId::Hvf => "Hypervisor.framework VMs".to_owned(),
    };
    let mut rows = vec![
        ("Backend", backend),
        ("Runtime assets", assets_row(r, assets_secs)),
        ("propel group", group),
    ];
    if let Some(u) = system.udev_rule {
        rows.push((
            "KVM access",
            format!("udev rule {} (every user can open /dev/kvm)", change_word(u)),
        ));
    }
    if let Some(m) = system.kvm_msr_reports {
        rows.push((
            "KVM MSR reports",
            format!(
                "{}; modprobe.d option {} (keeps restores off a busy console)",
                match m.runtime {
                    setup::Change::Unchanged => "already off",
                    _ => "turned off",
                },
                change_word(m.persisted)
            ),
        ));
    }
    rows.push((
        "Daemon",
        format!(
            "systemd units {}; {}",
            change_word(system.units),
            if system.socket_started {
                "propel.socket enabled and listening"
            } else {
                "propel.socket listening"
            }
        ),
    ));
    if let Some(c) = system.daemon_copy {
        rows.push((
            "Daemon binary",
            format!(
                "root-owned copy {} at {}",
                change_word(c),
                system.daemon_exe.display()
            ),
        ));
    }
    if system.restart_pending {
        rows.push((
            "Restart",
            format!(
                "pending: the daemon is busy (or can't be asked) and keeps running its old unit or build until `sudo systemctl restart {}` (once idle)",
                setup::SERVICE_UNIT
            ),
        ));
    }
    render_rows(out, &rows, r, total_secs, s, verbose)
}

/// The end of `setup`: a line for each of `rows`, with `verbose` the runtime's files, and what comes
/// next.
fn render_rows(
    out: &mut dyn Write,
    rows: &[(&str, String)],
    r: &SetupResult,
    total_secs: f64,
    s: Style,
    verbose: bool,
) -> Result<()> {
    let width = rows.iter().map(|(t, _)| t.len()).max().unwrap_or(0);
    for (t, text) in rows {
        w(out, format!("{} {t:<width$}  {text}", s.ok("✓")))?;
    }
    if verbose {
        let pad = " ".repeat(width + 4);
        w(out, s.dim(format!("{pad}assets_hash {}", r.assets_hash)))?;
        for (role, f) in [
            ("firecracker", r.runtime.firecracker.as_ref()),
            ("kernel", r.runtime.kernel.as_ref()),
            ("runsc", r.runtime.runsc.as_ref()),
            ("rootfs", Some(&r.runtime.rootfs)),
        ]
        .into_iter()
        .filter_map(|(role, f)| Some((role, f?)))
        {
            w(
                out,
                s.dim(format!(
                    "{pad}{role:<11} {} ({} bytes)",
                    f.path.display(),
                    f.bytes
                )),
            )?;
        }
    }
    w(out, "")?;
    w(
        out,
        format!(
            "{} in {}  {} {}",
            s.ok("Setup complete"),
            s.ok(format!("{total_secs:.1}s")),
            s.dim("next:"),
            s.accent("propel-engine doctor")
        ),
    )
}

#[cfg(test)]
mod tests;
