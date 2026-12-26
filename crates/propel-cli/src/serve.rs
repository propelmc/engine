//! `propel-engine serve` (spec §3.2, §5.2): decides the memory backing once, starts the supervisor
//! (reconcile, slot pool, background disk tiers) and serves the API until SIGTERM/SIGINT or
//! `--idle-exit`.

use crate::cli::{BackendArg, HttpListen, MemoryBackingArg, ServeArgs};
use crate::ctx::{Ctx, HostSnapshot, ProbeDepth};
use propel_core::backing::{self, BackingDecision, BackingInput, BackingRequest};
use propel_core::probe::{self, HostFacts};
use propel_core::store::{CLAIM_WAIT, Daemon, DaemonLock};
use propel_core::{PropelError, Result};
use propel_proto::api::{BackendId, HostSummary, RoomPolicy};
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
        remedy: Some("on Windows the daemon runs in WSL2: `propel-engine setup`".into()),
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
        let d = BackingDecision::only(propel_proto::api::MemoryBacking::Memfd, reason);
        return Ok(Decided {
            facts: quick,
            backing: d,
            backend,
            lock: lock()?,
        });
    }
    let input = |f: &HostFacts| {
        BackingInput::from_facts(f, &probe::classify(f))
            .set_aside(a.hugepages == crate::cli::HugepagesArg::Static)
    };
    // Only hugetlb-2m depends on the pool's size, so only it pays for the trial.
    let depth = match req {
        BackingRequest::Auto if input(&quick).auto_takes_file_4k() => ProbeDepth::Quick,
        BackingRequest::Auto | BackingRequest::Hugetlb => ProbeDepth::Backing,
        BackingRequest::Uffd | BackingRequest::File4k => ProbeDepth::Quick,
    };
    let lock = lock()?;
    // What a daemon that died left in RAM isn't the pool's to have.
    let mut kept = 0;
    if depth == ProbeDepth::Backing
        && let Some(held) = &lock
    {
        propel_core::daemon::sweep::dumps(&ctx.store());
        // Not for `auto`: short of the pool it takes a backing that goes on using them.
        if req == BackingRequest::Hugetlb {
            kept = drop_unmapped(ctx, held);
        }
    }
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
    let mut input = input(&f);
    input.hot_pages += kept;
    let d = backing::decide(req, &input)?;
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

/// Drops the hot tiers that servers on the 2 MiB pool can't map, before it is tried how far that grows: a
/// daemon that died on another backing left them, and Propel's own cache never keeps one from starting.
/// Best effort, as the daemon does it again. How many of the pool's pages those take that have to stay, as
/// they are all there is of a memory so far: they go to the pool, once it is written to disk or restored.
fn drop_unmapped(ctx: &Ctx, _: &DaemonLock) -> u64 {
    use propel_core::manifest::HotKind;
    let store = ctx.store();
    let env = evicting(&store);
    if let Ok(_store) = store.try_lock_shared() {
        propel_core::snapshots::evict_other_kinds(&store, &HotKind::Hugetlbfs, &env);
    }
    propel_core::hugepool::files_pages(&store.hot_dir(&HotKind::Tmpfs))
}

/// Removes hot files, and creates none.
#[cfg(target_os = "linux")]
fn evicting(store: &propel_core::store::Store) -> propel_core::snapshots::hot::SystemHot {
    propel_core::snapshots::hot::SystemHot {
        store: store.clone(),
        admit_ram: false,
        evict: true,
        lingering: false,
        falls_back: false,
    }
}

#[cfg(not(target_os = "linux"))]
fn evicting(_: &propel_core::store::Store) -> propel_core::snapshots::hot::PlainDirs {
    propel_core::snapshots::hot::PlainDirs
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
    let env = evicting(&store);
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

/// The instance cap when `--max-instances` isn't given (spec §3.3: `min(slots, 8)`; 4 × 4-vCPU Paper VMs
/// that all generate chunks are clean on a runner with 4 CPUs, IT-5). It is about CPUs and network slots:
/// how many the memory holds is each admission's to say, `propel_core::room`.
#[cfg_attr(not(unix), allow(dead_code))]
pub const DEFAULT_MAX_INSTANCES: u32 = 8;

/// The daemon's instance cap: `--max-instances`, else `min(--slots, 8)`.
#[cfg_attr(not(unix), allow(dead_code))]
pub fn max_instances(a: &ServeArgs) -> u32 {
    a.max_instances
        .unwrap_or_else(|| a.slots.min(DEFAULT_MAX_INSTANCES))
}

/// How its servers are counted (`--room`).
#[cfg_attr(not(unix), allow(dead_code))]
pub fn room(a: &ServeArgs) -> RoomPolicy {
    match a.room {
        crate::cli::RoomArg::Expected => RoomPolicy::Expected,
        crate::cli::RoomArg::Full => RoomPolicy::Full,
    }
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
    /// [`DaemonConfig::huge_blocks`](propel_core::daemon::supervisor::DaemonConfig::huge_blocks).
    pub huge_blocks: bool,
    pub summary: HostSummary,
    pub assets: propel_core::assets::installed::InstalledAssets,
    /// [`crate::host::outdated_note`]. On a Mac each command sees to that before it uses the daemon.
    pub assets_note: Option<String>,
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
    let input = BackingInput::from_facts(&facts, &probe::classify(&facts));
    let uffd = backend == BackendId::Firecracker && input.uffd != backing::UffdUse::Unavailable;
    let assets = crate::snapshots::installed_assets_for(ctx, backend)?;
    Ok(Plan {
        backend,
        uffd,
        huge_blocks: uffd && input.huge_blocks(),
        assets_note: crate::host::outdated_note(ctx, &assets),
        assets,
        summary: summary(&facts),
        listen: listen_config(ctx, a, propel_core::daemon::listen::propel_gid())?,
        decision,
        lock,
    })
}

/// [`plan`] on macOS: a VM for each server, as the user who starts it. A clone maps its snapshot's memory
/// file: that is the only backing, and a volume's wake maps the one its hibernate kept.
fn plan_mac(ctx: &Ctx, a: &ServeArgs, m: &propel_core::macos::MacFacts, remote: bool) -> Result<Plan> {
    crate::mac::has_backend(a.backend)?;
    propel_core::doctor::require_mac(m, propel_core::macos::hypervisor())?;
    crate::mac::usable(ctx)?;
    if backing_request(a.memory_backing) != BackingRequest::Auto {
        return Err(PropelError::InvalidArgument(
            "--memory-backing chooses Firecracker's backing; on macOS a clone always maps its snapshot's file"
                .into(),
        ));
    }
    if remote {
        return Err(PropelError::EnvUnsupported {
            message: "remote tiers (--remote-url) are not supported on macOS".into(),
            remedy: Some("run the daemon on a Linux host with KVM, or drop --remote-url".into()),
        });
    }
    let backend = BackendId::Hvf;
    Ok(Plan {
        backend,
        decision: BackingDecision::only(
            propel_proto::api::MemoryBacking::File4k,
            "clones map their snapshot's memory file, copy on write",
        ),
        uffd: false,
        huge_blocks: false,
        summary: HostSummary {
            arch: std::env::consts::ARCH.to_owned(),
            env: propel_proto::api::EnvClass::BareMetal,
            kernel: format!("macOS {}", m.macos_version.as_deref().unwrap_or_default()),
            cpu: m.chip.clone().unwrap_or_default(),
            kvm: false,
        },
        assets: crate::snapshots::installed_assets_for(ctx, backend)?,
        assets_note: None,
        listen: listen_config(ctx, a, None)?,
        lock: claim(ctx, a, None)?,
    })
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
    // A stop from here on is an orderly one: `run` sees one that came before it listened.
    propel_core::boot::install_stop_signals();
    let p = plan(ctx, a)?;
    for w in p.decision.warnings.iter().chain(&p.assets_note) {
        propel_core::logln!("propel-engine serve: warning: {w}");
    }
    if ctx.fake_probe.is_some() {
        propel_core::logln!(
            "propel-engine serve: warning: what this host can do is read from {} instead of the host: that is \
             for tests only",
            crate::ctx::FAKE_PROBE_ENV
        );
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
        assets_note: p.assets_note,
        gvisor,
        host,
        summary: p.summary,
        backing: p.decision,
        room: room(a),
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
        huge_blocks: p.huge_blocks,
        remote,
        prewarm: !a.no_prewarm,
    };
    let sup = Supervisor::start(cfg, p.lock)?;
    propel_core::daemon::listen::run(Arc::new(sup), &p.listen)
}
