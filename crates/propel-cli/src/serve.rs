//! `propel-engine serve` (spec §3.2, §5.2): decides the memory backing once, starts the supervisor
//! (reconcile, slot pool, background disk tiers) and serves the API until SIGTERM/SIGINT or
//! `--idle-exit` — after which `--idle-poweroff` powers the machine off (spec §5.5: the Lima VM
//! sleeps when unused).

use crate::cli::{BackendArg, HttpListen, MemoryBackingArg, ServeArgs};
use crate::ctx::{Ctx, HostSnapshot, ProbeDepth};
use propel_core::backing::{self, BackingDecision, BackingInput, BackingRequest};
use propel_core::daemon::listen::ExitReason;
use propel_core::probe::{self, HostFacts};
use propel_core::setup::Runner;
use propel_core::store::{CLAIM_WAIT, Daemon, DaemonLock};
use propel_core::{PropelError, Result};
use propel_proto::api::{BackendId, HostSummary};
use std::path::{Path, PathBuf};

pub fn backing_request(a: MemoryBackingArg) -> BackingRequest {
    match a {
        MemoryBackingArg::Auto => BackingRequest::Auto,
        MemoryBackingArg::Hugetlb => BackingRequest::Hugetlb,
        MemoryBackingArg::Uffd => BackingRequest::Uffd,
        MemoryBackingArg::File4k => BackingRequest::File4k,
    }
}

/// Takes the daemon's locks, and says in them whose they are: from here on what this process finds in its
/// directories, and on Linux on the host (whose lock is in `host`), is an earlier daemon's. `in_use` while
/// another one runs.
fn claim(ctx: &Ctx, a: &ServeArgs, host: Option<&Path>) -> Result<DaemonLock> {
    let store = ctx.store();
    let mut lock = match host {
        Some(host) => store.claim_host(host, CLAIM_WAIT)?,
        None => store.claim(CLAIM_WAIT)?,
    };
    lock.sign(&Daemon::new(std::process::id(), &store, &socket(ctx, a)?));
    Ok(lock)
}

/// What [`decide`] found.
#[derive(Debug)]
pub struct Decided {
    pub facts: Box<HostFacts>,
    pub backing: BackingDecision,
    pub backend: BackendId,
    /// This host is this daemon's. `None` without root, which it needs.
    pub lock: Option<DaemonLock>,
}

/// The host, the backend and the backing every restore will use, decided before anything
/// starts: a host or request with no safe backing is refused (spec §6.2, IT-12). `--backend
/// auto` runs Firecracker where KVM works, else gVisor when `propel-engine setup` installed it.
/// As root it takes the daemon's locks once the backend is known: trying out how far the huge page pool
/// grows, and making room in it, is for the host's one daemon alone.
pub fn decide(ctx: &Ctx, a: &ServeArgs) -> Result<Decided> {
    let req = backing_request(a.memory_backing);
    let not_linux = || PropelError::EnvUnsupported {
        message: "`propel-engine serve` runs Firecracker microVMs or gVisor sandboxes, which need Linux"
            .into(),
        remedy: Some("on macOS the Lima bridge runs the daemon (`propel-engine vm start`)".into()),
    };
    let HostSnapshot::Linux(quick) = ctx.probe(ProbeDepth::Quick) else {
        return Err(not_linux());
    };
    let gvisor_installed = || {
        propel_core::assets::installed::InstalledAssets::read_for(
            &propel_core::assets::AssetStore::new(&ctx.propel_home),
            BackendId::Gvisor,
        )
        .is_some()
    };
    let backend = match (a.backend, crate::host::choose_backend(a.backend, &quick)) {
        (BackendArg::Auto, Ok(BackendId::Gvisor)) if !gvisor_installed() => {
            // Neither works here: KVM's own reason, and how to get the other.
            return Err(
                match crate::host::choose_backend(BackendArg::Firecracker, &quick) {
                    Err(PropelError::EnvUnsupported { message, .. }) => PropelError::EnvUnsupported {
                        message: format!("{message}, and gVisor (the backend without KVM) is not installed"),
                        remedy: Some(
                            "sudo propel-engine setup (it installs gVisor on a host without KVM)".into(),
                        ),
                    },
                    other => other
                        .err()
                        .unwrap_or_else(|| PropelError::Internal("no backend".into())),
                },
            );
        }
        (_, r) => r?,
    };
    let lock = || {
        ctx.is_root
            .then(|| claim(ctx, a, Some(&ctx.host_run())))
            .transpose()
    };
    if backend == BackendId::Gvisor {
        if req != BackingRequest::Auto {
            return Err(PropelError::InvalidArgument(
                "--memory-backing chooses Firecracker's backing; gVisor's is always memfd".into(),
            ));
        }
        let reason = match a.backend {
            BackendArg::Gvisor => propel_core::gvisor::FORCED,
            _ => propel_core::gvisor::SUMMARY,
        };
        let d = BackingDecision {
            mode: propel_proto::api::MemoryBacking::Memfd,
            reason: reason.to_owned(),
            warnings: Vec::new(),
        };
        return Ok(Decided {
            facts: quick,
            backing: d,
            backend,
            lock: lock()?,
        });
    }
    // Only hugetlb-2m depends on the pool's size, so only it pays for the trial.
    let depth = match req {
        BackingRequest::Auto | BackingRequest::Hugetlb => ProbeDepth::Backing,
        BackingRequest::Uffd | BackingRequest::File4k => ProbeDepth::Quick,
    };
    let lock = lock()?;
    let HostSnapshot::Linux(mut f) = ctx.probe(depth) else {
        return Err(not_linux());
    };
    if depth == ProbeDepth::Backing
        && let Some(held) = &lock
        && let Some((free, want)) = headroom_short(&f)
        && !make_headroom(ctx, held, free, want).is_empty()
        && let HostSnapshot::Linux(again) = ctx.probe(depth)
    {
        f = again;
    }
    let c = probe::classify(&f);
    let d = backing::decide(req, &BackingInput::from_facts(&f, &c))?;
    Ok(Decided {
        facts: f,
        backing: d,
        backend,
        lock,
    })
}

/// `(free, want)` when the probe's trial could free fewer pages than one instance needs
/// ([`backing::instance_pool_pages`]) beyond what Propel's hot snapshots hold, though the host
/// passes counting them: a restart with hot snapshots in place, on a host whose memory they
/// fill. `None` without a trial or hot pages, or on a host short anyway.
pub fn headroom_short(f: &HostFacts) -> Option<(u64, u64)> {
    let h = &f.hugetlb;
    let t = h.trial.as_ref().filter(|_| h.trial_error.is_none())?;
    let want = backing::instance_pool_pages();
    let hot = h.propel_hot_pages.unwrap_or(0);
    // A host short even counting its hot snapshots is refused either way: evicting them
    // wouldn't change that, only cost their hot tiers.
    let enough = t.free_after + hot >= backing::min_pool_pages();
    (hot > 0 && enough && t.free_after < want).then_some((t.free_after, want))
}

/// Evicts the oldest hot tiers that have a ready disk tier until `want` pages are free
/// ([`propel_core::snapshots::make_hot_headroom`]), so Propel's own hot cache never keeps the
/// daemon (or an instance) from starting; each is re-warmed from its disk tier on demand.
/// For the daemon that holds the host alone; best effort: a start still short after it is logged.
pub fn make_headroom(
    ctx: &Ctx,
    _: &DaemonLock,
    free: u64,
    want: u64,
) -> Vec<propel_core::snapshots::Evictable> {
    let store = ctx.store();
    #[cfg(target_os = "linux")]
    // Eviction only removes: no hot file is created through it.
    let env = propel_core::snapshots::hot::SystemHot {
        store: store.clone(),
        admit_ram: false,
        evict: true,
        lingering: false,
    };
    #[cfg(not(target_os = "linux"))]
    let env = propel_core::snapshots::hot::PlainDirs;
    match propel_core::snapshots::make_hot_headroom(&store, free, want, &env) {
        Ok(evicted) => {
            for e in &evicted {
                propel_core::logln!(
                    "propel-engine serve: evicted the hot tier of {} ({} 2 MiB pages; re-warmed from its disk tier on demand): only {free} of the {want} pages an instance needs were free",
                    e.id,
                    e.pages
                );
            }
            let have = free + evicted.iter().map(|e| e.pages).sum::<u64>();
            if have < want {
                propel_core::logln!(
                    "propel-engine serve: warning: only {have} of the {want} 2 MiB pages an instance needs are free; the rest is held by hot tiers that can't be evicted (memory-only, in use, or without a ready disk tier): spawns are refused until `propel-engine snapshots rm` frees them"
                );
            }
            evicted
        }
        Err(e) => {
            propel_core::logln!("propel-engine serve: warning: no hot tier evicted ({e})");
            Vec::new()
        }
    }
}

/// The `Health.host` summary of probed facts.
pub fn summary(f: &HostFacts) -> HostSummary {
    HostSummary {
        arch: f.arch.to_string(),
        env: probe::classify(f).env,
        kernel: f.kernel_release.clone(),
        cpu: f.cpu_model.clone().unwrap_or_default(),
        kvm: f.kvm.access == probe::KvmAccess::Ok,
    }
}

/// The instance cap when `--max-instances` isn't given (spec §3.3: `min(slots, 8)`; ≤ 6 ×
/// 2-vCPU Paper VMs were clean on both clouds).
#[cfg_attr(not(unix), allow(dead_code))]
pub const DEFAULT_MAX_INSTANCES: u32 = 8;

/// The daemon's instance cap: `--max-instances`, else `min(--slots, 8)`.
#[cfg_attr(not(unix), allow(dead_code))]
pub fn max_instances(a: &ServeArgs) -> u32 {
    a.max_instances
        .unwrap_or_else(|| a.slots.min(DEFAULT_MAX_INSTANCES))
}

/// The Unix socket it listens on.
fn socket(ctx: &Ctx, a: &ServeArgs) -> Result<PathBuf> {
    match &a.listen {
        None => Ok(ctx.run_dir.join(propel_core::daemon::listen::SOCKET_FILE)),
        Some(crate::cli::Host::Unix(p)) => Ok(p.clone()),
        Some(_) => Err(PropelError::InvalidArgument("--listen takes unix:PATH".into())),
    }
}

/// Where the daemon listens.
pub fn listen_config(
    ctx: &Ctx,
    a: &ServeArgs,
    group: Option<u32>,
) -> Result<propel_core::daemon::listen::ListenConfig> {
    Ok(propel_core::daemon::listen::ListenConfig {
        unix: socket(ctx, a)?,
        http: match a.http {
            HttpListen::Off => None,
            HttpListen::On(addr) => Some(addr),
        },
        token_path: ctx.propel_home.join(propel_core::daemon::listen::TOKEN_FILE),
        group,
        idle_exit: a
            .idle_exit
            .map(|d| std::time::Duration::from_millis(d.as_millis())),
        activation: !a.session,
    })
}

/// What a daemon starts with, decided before anything that runs here is touched.
#[cfg_attr(not(unix), allow(dead_code))]
pub struct Plan {
    pub backend: BackendId,
    pub decision: BackingDecision,
    /// userfaultfd works here: durable wakes page their memory from the disk tier's chunks.
    pub uffd: bool,
    pub summary: HostSummary,
    pub assets: propel_core::assets::installed::InstalledAssets,
    pub listen: propel_core::daemon::listen::ListenConfig,
    pub lock: DaemonLock,
}

/// Every check that needs no VM, in order: arguments, the backing guard (which takes the daemon's
/// locks), root, the runtime assets.
pub fn plan(ctx: &Ctx, a: &ServeArgs) -> Result<Plan> {
    a.validate().map_err(PropelError::InvalidArgument)?;
    socket(ctx, a)?;
    // A store URL or credentials that can't work are refused before anything starts.
    let remote = remote_config(a, &|k| std::env::var(k).ok())?;
    if let HostSnapshot::Macos(m) = ctx.probe(ProbeDepth::Quick) {
        return plan_mac(ctx, a, &m, remote.is_some());
    }
    let Decided {
        facts,
        backing: decision,
        backend,
        lock,
    } = decide(ctx, a)?;
    if backend == BackendId::Gvisor && remote.is_some() {
        return Err(PropelError::EnvUnsupported {
            message: "remote tiers (--remote-url) are not supported on the gVisor backend".into(),
            remedy: Some(
                "run the daemon on a host with KVM (the Firecracker backend), or drop --remote-url".into(),
            ),
        });
    }
    let Some(lock) = lock else {
        return Err(PropelError::EnvUnsupported {
            message: "`propel-engine serve` needs root (it runs microVMs or sandboxes in network namespaces)"
                .into(),
            remedy: Some(
                "sudo systemctl start propel.socket (installed by `sudo propel-engine setup`)".into(),
            ),
        });
    };
    let uffd = backend == BackendId::Firecracker
        && BackingInput::from_facts(&facts, &probe::classify(&facts)).uffd != backing::UffdUse::Unavailable;
    Ok(Plan {
        backend,
        uffd,
        assets: crate::snapshots::installed_assets_for(ctx, backend)?,
        summary: summary(&facts),
        listen: listen_config(ctx, a, propel_core::daemon::listen::propel_gid())?,
        decision,
        lock,
    })
}

/// [`plan`] on macOS: Propel's own VMs, as the user who starts it. A clone maps its snapshot's memory
/// file: that is the only backing, and a volume's wake maps the one its hibernate kept.
fn plan_mac(ctx: &Ctx, a: &ServeArgs, m: &propel_core::macos::MacFacts, remote: bool) -> Result<Plan> {
    let refused = |message: &str, remedy: &str| {
        Err(PropelError::EnvUnsupported {
            message: message.into(),
            remedy: Some(remedy.into()),
        })
    };
    if !matches!(a.backend, BackendArg::Auto | BackendArg::Hvf) {
        return refused(
            "Firecracker and gVisor need Linux; on macOS Propel runs its own microVMs",
            "leave --backend out, or use hvf",
        );
    }
    propel_core::doctor::require_native(m, propel_core::macos::hypervisor())?;
    crate::native::usable(ctx)?;
    if backing_request(a.memory_backing) != BackingRequest::Auto {
        return Err(PropelError::InvalidArgument(
            "--memory-backing chooses Firecracker's backing; on macOS a clone always maps its snapshot's file"
                .into(),
        ));
    }
    if remote {
        return refused(
            "remote tiers (--remote-url) are not supported on macOS",
            "run the daemon on a Linux host with KVM, or drop --remote-url",
        );
    }
    let backend = BackendId::Hvf;
    Ok(Plan {
        backend,
        decision: BackingDecision {
            mode: propel_proto::api::MemoryBacking::File4k,
            reason: "clones map their snapshot's memory file, copy on write".into(),
            warnings: Vec::new(),
        },
        uffd: false,
        summary: HostSummary {
            arch: std::env::consts::ARCH.to_owned(),
            env: propel_proto::api::EnvClass::BareMetal,
            kernel: format!("macOS {}", m.macos_version.as_deref().unwrap_or_default()),
            cpu: m.chip.clone().unwrap_or_default(),
            kvm: false,
        },
        assets: crate::snapshots::installed_assets_for(ctx, backend)?,
        listen: listen_config(ctx, a, None)?,
        lock: claim(ctx, a, None)?,
    })
}

/// What `--idle-poweroff` runs: asynchronous, so the daemon exits before systemd stops it.
#[cfg_attr(not(unix), allow(dead_code))]
pub const POWEROFF: &[&str] = &["systemctl", "poweroff", "--no-block"];

/// What follows the daemon's run: its error as is; after an idle exit with `--idle-poweroff`,
/// [`POWEROFF`] through `runner`. [`propel_core::daemon::listen::run`] returns only once the
/// backend's shutdown finished (instances reaped, hugepages handed back, slots and the socket
/// gone), and an idle exit happens only while nothing runs — so nothing is cut short. A signal
/// (`systemctl stop`, Ctrl-C) or an error never powers off.
#[cfg_attr(not(unix), allow(dead_code))]
pub fn after_exit(ended: Result<ExitReason>, a: &ServeArgs, runner: &dyn Runner) -> Result<()> {
    match ended? {
        ExitReason::Idle if a.idle_poweroff => {
            propel_core::logln!("propel-engine serve: idle; powering off (--idle-poweroff)");
            runner.run(POWEROFF)
        }
        ExitReason::Idle | ExitReason::Signal => Ok(()),
    }
}

/// The daemon's object store from `--remote-url` (or `PROPEL_REMOTE_URL`) and the
/// environment's credentials; `None` without a URL.
pub fn remote_config(
    a: &ServeArgs,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<propel_core::remote::RemoteConfig>> {
    let Some(url) = a.remote_url.as_deref().filter(|u| !u.is_empty()) else {
        return Ok(None);
    };
    let addressing: propel_core::remote::Addressing = a.remote_addressing.parse()?;
    propel_core::remote::RemoteConfig::from_env(url, addressing, a.remote_region.as_deref(), env).map(Some)
}

/// The daemon's [`propel_core::daemon::remote::Remote`]: the store over HTTP, this host's lease
/// name from `$PROPEL_HOME`.
#[cfg_attr(not(unix), allow(dead_code))]
fn remote(
    ctx: &Ctx,
    a: &ServeArgs,
    store: &propel_core::store::Store,
) -> Result<Option<std::sync::Arc<propel_core::daemon::remote::Remote>>> {
    let Some(cfg) = remote_config(a, &|k| std::env::var(k).ok())? else {
        return Ok(None);
    };
    let policy = propel_core::remote::chunks::FetchPolicy::default();
    let os = std::sync::Arc::new(propel_core::remote::http::HttpStore::new(
        cfg.clone(),
        policy.timeout,
    ));
    let host = propel_core::remote::host_id(&ctx.propel_home)?;
    Ok(Some(propel_core::daemon::remote::Remote::new(
        store,
        cfg,
        os,
        host,
        policy,
        a.remote_push_hibernate,
    )))
}

pub fn serve(ctx: &Ctx, a: &ServeArgs) -> Result<()> {
    // Before the supervisor's threads start talking to VMs (reconcile re-binds gateways).
    propel_core::daemon::listen::ignore_sigpipe();
    let p = plan(ctx, a)?;
    for w in &p.decision.warnings {
        propel_core::logln!("propel-engine serve: warning: {w}");
    }
    run(ctx, a, p)
}

#[cfg(not(unix))]
fn run(_: &Ctx, _: &ServeArgs, _: Plan) -> Result<()> {
    Err(PropelError::EnvUnsupported {
        message: "`propel-engine serve` runs Firecracker microVMs or gVisor sandboxes, which need Linux"
            .into(),
        remedy: Some("run it on a Linux host (`propel-engine doctor` checks one)".into()),
    })
}

#[cfg(unix)]
fn run(ctx: &Ctx, a: &ServeArgs, p: Plan) -> Result<()> {
    use propel_core::daemon::supervisor::{DaemonConfig, Supervisor};
    use std::sync::Arc;
    #[cfg(target_os = "macos")]
    propel_vmhost::more_files();
    let host = propel_core::hostfp::current(&p.assets)?;
    propel_core::logln!(
        "propel-engine serve: {} backend, {} memory backing ({})",
        p.backend,
        p.decision.mode,
        p.decision.reason
    );
    let gvisor = propel_core::gvisor::Runtime::from_installed(
        &p.assets,
        &propel_core::assets::AssetStore::new(&ctx.propel_home),
    );
    let store = ctx.store();
    let remote = remote(ctx, a, &store)?;
    let store = store.with_remote(remote.as_ref().map(|r| r.cfg.store_id()));
    let cfg = DaemonConfig {
        store,
        backend: p.backend,
        vmm: match p.backend {
            BackendId::Hvf => ctx.exe.clone(),
            _ => p.assets.firecracker_path(),
        },
        assets: p.assets,
        gvisor,
        host,
        summary: p.summary,
        backing: p.decision,
        static_hugepages: a.hugepages == crate::cli::HugepagesArg::Static,
        max_instances: max_instances(a),
        max_asleep: a.max_asleep,
        net: propel_core::net::slots::SlotNet {
            port_base: a.port_base,
            link: propel_core::net::slots::GuestLink::of(p.backend),
            ..propel_core::net::slots::SlotNet::default()
        },
        transport: ctx.transport.clone(),
        version: propel_core::VERSION.to_owned(),
        build_id: env!("PROPEL_BUILD_ID_RESOLVED").to_owned(),
        cgroup: cfg!(target_os = "linux"),
        uffd: p.uffd,
        remote,
        prewarm: !a.no_prewarm,
    };
    let sup = Supervisor::start(cfg, p.lock)?;
    after_exit(
        propel_core::daemon::listen::run(Arc::new(sup), &p.listen),
        a,
        ctx.runner.as_ref(),
    )
}
