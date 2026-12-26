//! The daemon backend on Linux and macOS (spec §3.2): it owns every instance, each held on a thread of its
//! own, and runs builds, the snapshot lifecycle and the background disk tiers.
//!
//! **Instances.** A spawn plans its snapshot once (the store held shared until every restore has
//! reported, the hot tier made usable), then starts one thread per instance and lets the hot tier
//! go: a request waiting in the gate holds nothing the head of the queue needs
//! ([`super::gate`]), its record [`Record::queued`] until admitted. A thread admits under a
//! [`Turn`] of the capacity gate ([`Order::WithRoom`] when room is held for it) — its hot tier pinned
//! again (re-warmed if it was evicted meanwhile), a slot leased from the pre-built [`SlotPool`]
//! (on macOS an address and its ports), then the hugepage or RAM reservation — restores (the pin held until the VM has mapped its
//! memory), waits for the first SLP answer and holds the VM until it is killed or exits. A
//! `KVM_EXIT_FAIL_ENTRY` (runner-images #15441) is retried once. An exited instance (`crashed`, or
//! `failed` before it was ready) stays listed in a ring of the last [`EXITED_KEPT`]; a killed one
//! is gone.
//!
//! **Builds** run on their request's thread. Each VM's RAM is admitted under a turn of the same
//! gate ([`BuildAdmission`]: waiting for room until the request's `wait_capacity_ms`), short of
//! room evicting idle hot tiers as a spawn does ([`EvictingHot`]).
//!
//! **The store lock:** requests share it, waiting for a removal, prune or warm
//! ([`Store::lock_shared`]); those take it alone with one try, once the memory keeper let it go
//! ([`Inner::lock_alone`]); the pre-warm and evictions never wait for it
//! ([`Store::try_lock_shared`]). A request with a
//! budget (reset, checkpoint) takes it before its clock starts.
//!
//! **The memory keeper** ([`super::keeper`]) runs on a thread of its own: it drops the hot tiers and
//! hands back the hugepages that nothing uses, when they have idled long enough or the host needs
//! their RAM. Every few hours it also prunes the store of what expired long ago
//! ([`Inner::prune_unasked`]).
//!
//! **Kill** sets the instance's stop flag (checked by every restore step, the gate and the
//! monitor loop) and joins its thread: when `kill` returns, the VM is reaped and its slot and
//! reservation released. **Reset** reserves the instance's slot for its successor and takes a
//! [`Order::WithRoom`] turn before it kills the old one, so the same slot and host ports go to nobody else.
//! With players connected it is zero-kick ([`super::handoff`]): they are sent `/transfer`, and
//! their reconnects held on the slot's gate across the kill and spliced into the new instance.
//!
//! **Shutdown** (SIGTERM/SIGINT): the gate and pool close, builds are cancelled, disk-tier jobs
//! stop, every instance is killed and reaped, the slots are torn down, the hot tiers that a disk
//! tier can re-warm are dropped (nothing would free them once the daemon is gone; the next start
//! pre-warms the last used) and the hugepage pool goes back to its baseline.

mod bases;
mod checkpoint;
mod durable;
mod memory;
mod plugins;
mod reconcile;
mod remote;
#[cfg(target_os = "macos")]
mod slept;

use super::convert;
use super::disk::DiskJobs;
use super::ending;
use super::gate::{BuildAdmission, Gate, Order, Turn, deadline};
use super::handoff;
use super::keeper::{self, Keeper, Limits, Memory, Resource, Why};
use super::pool::{LeaseRequest, PoolConfig, Reserved, SlotPool};
use super::remote::Stop;
use super::{Backend, OpenBlob};
use crate::assets::installed::InstalledAssets;
use crate::backing::{BackingDecision, For, On};
use crate::bell;
use crate::boot::{request_stop, with_cancel};
use crate::build::Built;
use crate::digest::Sha256Hex;
use crate::eligibility::HostFacts;
use crate::first::First;
use crate::instance::host::{Ended, Placeholder, Prepared, admit_over, hold_lock, release_pool, restore};
use crate::instance::{self, Listed, Record, Recorder, SpawnSpec};
use crate::manifest::{HotKind, Manifest};
use crate::net::groups::Groups;
use crate::net::slots::{SlotNet, lock_dir};
use crate::pagesource::PageSource;
use crate::room::{self, Loads};
use crate::snapshots::{self, HotReady, hot::SystemHot};
use crate::store::{Store, StoreLock};
use crate::vm::StagingDir;
use crate::{PropelError, Result};
use propel_proto::ErrorCode;
use propel_proto::api::{
    AssetsInfo, BlobCreated, BuildPhase, CheckpointRequest, CheckpointResponse, ClockFrom, CoolResponse,
    CooledHot, CreateInstanceRequest, CreateNetworkRequest, CreateSnapshotRequest, CreateVolumeRequest,
    DeleteInstanceResponse, DeleteVolumeResponse, ExecKind, Health, HealthStatus, HibernatePhase,
    HibernateRequest, HostSummary, HugepageInfo, HugepagePolicy, Instance, InstanceState, LoadPluginsRequest,
    LoadPluginsResponse, LogEvent, MemoryBacking, MemoryBackingInfo, MetadataVersion, Network, PruneRequest,
    PruneResponse, PullRequest, PushRequest, ReconcileReport, ResetRequest, ResolvePluginsRequest,
    ResolvePluginsResponse, RoomPolicy, SlotInfo, Snapshot, Volume, WaitMode, WakePolicy, WakeRequest,
    features,
};
use propel_proto::guest::LaunchEgress;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::Read;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Exited instances kept for `ls --all` (spec §3.2).
pub const EXITED_KEPT: usize = 100;
/// How long a shutdown waits for cancelled builds to stop.
const BUILD_STOP_WAIT: Duration = Duration::from_secs(10);
/// A control connection's timeout (exec, logs).
const CONTROL_TIMEOUT: Duration = Duration::from_secs(10);

/// What `propel-engine serve` decided before the daemon starts.
pub struct DaemonConfig {
    pub store: Store,
    /// What runs instances (§5.1 of v0.2: decided once, at startup).
    pub backend: propel_proto::api::BackendId,
    pub assets: InstalledAssets,
    /// What to say of those where a server failed to start, if they aren't this build's.
    pub assets_note: Option<String>,
    /// The gVisor runtime (`backend: gvisor`).
    pub gvisor: Option<crate::gvisor::Runtime>,
    /// The program that runs one VM (gVisor's is in its runtime), before [`crate::vmm::settle`].
    pub vmm: PathBuf,
    /// This host's side of the snapshot fingerprint.
    pub host: HostFacts,
    pub summary: HostSummary,
    /// The memory backing every restore uses (§6.2: decided once, at startup).
    pub backing: BackingDecision,
    /// `--room`: how servers in ordinary memory are counted ([`crate::room`]).
    pub room: RoomPolicy,
    /// `--hugepages static`: never grow or shrink the pool.
    pub static_hugepages: bool,
    /// The instance cap (`--max-instances`): the slot pool's size.
    pub max_instances: u32,
    /// The most asleep instances that keep their slot as a wake-on-join gateway
    /// (`--max-asleep`).
    pub max_asleep: u32,
    pub net: SlotNet,
    pub transport: Arc<dyn crate::assets::download::Transport>,
    pub version: String,
    pub build_id: String,
    /// Place each VM in a cgroup of its own.
    pub cgroup: bool,
    /// userfaultfd works here: a durable wake restores straight from its snapshot's chunks
    /// (without it, wakes cold-boot the volume).
    pub uffd: bool,
    /// A restore through userfaultfd gets its memory in whole 2 MiB blocks, for the guest to have huge
    /// pages ([`BackingInput::huge_blocks`](crate::backing::BackingInput::huge_blocks)).
    pub huge_blocks: bool,
    /// The object store (`--remote-url`): push, pull, lazy remote restores, leases, remote GC.
    pub remote: Option<Arc<super::remote::Remote>>,
    /// Pre-warm the snapshot last restored from at start, when it fits (`--no-prewarm` off).
    pub prewarm: bool,
}

/// `e` of a server that didn't start, with `note` ([`DaemonConfig::assets_note`]) unless a lack of memory is known
/// to be why.
fn noting_assets(note: Option<&str>, mut e: PropelError) -> PropelError {
    let is_known = crate::boot::asks_for_memory(&e);
    if let (Some(note), PropelError::BootFailed { message, .. }) = (note, &mut e)
        && !is_known
        && !message.starts_with(crate::oom::ENDED)
    {
        message.push_str(&format!(" ({note})"));
    }
    e
}

impl std::fmt::Debug for DaemonConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonConfig")
            .field("store", &self.store)
            .field("backend", &self.backend)
            .field("backing", &self.backing)
            .field("max_instances", &self.max_instances)
            .finish_non_exhaustive()
    }
}

/// A live instance: its record and the thread that holds it.
struct Live {
    recorder: Recorder,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    /// A volume-backed instance's control block.
    durable: Option<Arc<durable::Ctl>>,
    /// An instance without a volume: where a checkpoint hands its thread the job.
    ckpt: Option<checkpoint::Slot>,
    /// A reset or checkpoint is replacing it: its metadata is what its successor gets, so a
    /// `PUT …/metadata` is refused (`in_use`) rather than lost. Set under `Inner::mds`.
    mds_frozen: bool,
    /// Whether plugins or a checkpoint have its server.
    server: plugins::ServerUse,
}

#[derive(Default)]
struct Table {
    live: BTreeMap<String, Live>,
    /// The last exited instances, oldest first.
    exited: VecDeque<Instance>,
    /// Volume-backed instances without a VM (`asleep`, `stopped`), as in `instances.d`.
    sleeping: BTreeMap<String, Record>,
    /// Instances the user killed, newest last (at most [`KILLED_KEPT`]): a reset or checkpoint
    /// in flight never brings up a successor to one of them.
    killed: VecDeque<String>,
    /// Instances a reset or checkpoint is replacing, by id: still found by `kill` (which
    /// tombstones them) once their VM is gone and before their successor is listed.
    replacing: BTreeMap<String, Listed>,
}

/// How many killed instance ids [`Table::killed`] remembers: far more than resets and
/// checkpoints can have in flight.
const KILLED_KEPT: usize = 1024;

impl Table {
    /// Every instance as `instance::find` resolves arguments: live ones and exited ones.
    fn listed(&self, run: &Path) -> Vec<Listed> {
        let dir = |id: &str| instance::dir_of(run, id);
        let mut v: Vec<Listed> = self
            .live
            .iter()
            .map(|(id, l)| Listed {
                id: id.clone(),
                dir: dir(id),
                record: Some({
                    let mut r = l.recorder.get();
                    if let Some(c) = &l.durable {
                        c.overlay(&mut r);
                    }
                    r
                }),
                live: true,
            })
            .chain(self.exited.iter().map(|i| Listed {
                id: i.id.clone(),
                dir: dir(&i.id),
                record: Some(Record {
                    instance: i.clone(),
                    holder_pid: 0,
                    clock_offset_ms: 0,
                    clock_from: ClockFrom::Host,
                    inject_entropy: true,
                    gateway_status: None,
                    metadata: None,
                    metadata_version: 0,
                    queued: false,
                    cold_boot: false,
                }),
                live: false,
            }))
            .chain(self.sleeping.iter().map(|(id, r)| Listed {
                id: id.clone(),
                dir: dir(id),
                record: Some(r.clone()),
                live: false,
            }))
            .collect();
        v.sort_by(|a, b| a.id.cmp(&b.id));
        v
    }

    /// Removes live entry `id` if it is still the one `stop` belongs to (each [`Live`] has its
    /// own stop flag): a newer one under the same id stays.
    fn remove_live(&mut self, id: &str, stop: &Arc<AtomicBool>) -> Option<Live> {
        if self.live.get(id).is_some_and(|l| Arc::ptr_eq(&l.stop, stop)) {
            self.live.remove(id)
        } else {
            None
        }
    }

    /// Takes back one tombstone of `id` (a kill that was refused): the instance lives on.
    fn untombstone(&mut self, id: &str) {
        if let Some(i) = self.killed.iter().rposition(|k| k == id) {
            self.killed.remove(i);
        }
    }

    /// The instance `arg` names, killed from now on: found and tombstoned in one step (under the
    /// table lock), one being replaced included, even once its VM is gone and before its
    /// successor is listed — a reset or checkpoint replacing it never brings that successor up.
    fn tombstone(&mut self, run: &Path, arg: &str) -> Result<Listed> {
        let mut all = self.listed(run);
        all.extend(
            self.replacing
                .values()
                .filter(|r| !self.live.contains_key(&r.id))
                .cloned(),
        );
        let l = instance::find(&all, arg).cloned()?;
        self.killed.push_back(l.id.clone());
        while self.killed.len() > KILLED_KEPT {
            self.killed.pop_front();
        }
        Ok(l)
    }
}

/// Everything the daemon's threads share.
struct Inner {
    cfg: DaemonConfig,
    gate: Arc<Gate>,
    pool: Arc<SlotPool>,
    disk: Arc<DiskJobs>,
    table: Mutex<Table>,
    /// Auto-generated names of spawns not yet in the table (see [`Inner::claim_names`]).
    claimed: Mutex<BTreeSet<String>>,
    /// Auto-generated names of checkpoints not yet committed: two checkpoints of one parent
    /// never pick the same one.
    snap_names: Mutex<BTreeSet<String>>,
    builds: Mutex<BTreeMap<u64, Arc<AtomicBool>>>,
    builds_done: Condvar,
    next_build: AtomicU64,
    reconcile: ReconcileReport,
    /// Volume records already logged as unreadable (once each, however often volumes are listed).
    broken_volumes: Mutex<BTreeSet<String>>,
    /// The pool's pages (surplus ones aside) once the reconcile handed back what a previous
    /// daemon grew.
    baseline: u64,
    /// `Health.features`: decided with the backend, once ([`super::features`]).
    features: Vec<String>,
    shut: AtomicBool,
    /// Wakes on join whose thread runs ([`durable`]'s `WakeInFlight`): `busy`.
    wakes_in_flight: AtomicUsize,
    /// `snapshots push` and `snapshots pull` running inside their request ([`Transfer`]):
    /// `busy`, like a background push.
    transfers_in_flight: AtomicUsize,
    public_stores: super::remote::PublicStores,
    /// Instances whose metadata push is on the wire. Only held briefly: never across a guest
    /// call, so one slow guest can't stall another instance's metadata, reset or snap.
    mds: super::inflight::InFlight,
    /// Network groups (docs/api-v1.md): their links follow their members' VMs.
    groups: Arc<Groups>,
    /// The start's pre-warm while it runs ([`Inner::start_prewarm`]).
    prewarm: Mutex<Option<PrewarmJob>>,
    /// The bases to make, and the thread that does ([`Inner::start_base_maker`]).
    bases: super::bases::Queue<crate::build::layered::WantedBase>,
    base_maker: Mutex<Option<JoinHandle<()>>>,
    /// Held by the memory keeper while it holds the store, and by [`Inner::lock_alone`].
    tending: Mutex<()>,
    /// The hot tiers to drop once their disk tier is written ([`keeper::unwanted`]).
    unwanted: Mutex<BTreeMap<String, jiff::Timestamp>>,
    /// The memory keeper's thread, and what ends it ([`Inner::start_keeper`]).
    keeper: Mutex<Option<JoinHandle<()>>>,
    keeper_stop: Stop,
    /// Whether the host is nearly out of memory ([`Inner::start_watch`]).
    watch: Mutex<crate::room::Watch>,
    /// `MemoryInfo.uncounted`.
    uncounted: Option<String>,
    /// When an instance or a build last ended ([`Inner::quiet`]).
    last_work_ended: Mutex<Instant>,
    _daemon_lock: crate::store::DaemonLock,
}

/// The start's pre-warm of one snapshot.
struct PrewarmJob {
    id: String,
    cancel: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

/// The Linux [`Backend`].
pub struct Supervisor {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Supervisor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Supervisor")
            .field("cfg", &self.inner.cfg)
            .finish_non_exhaustive()
    }
}

/// The snapshot a spawn restores, planned once for all its instances: the store held (shared)
/// until every restore has reported, the hot tier made usable and pinned until its instances
/// are launched ([`Plan::unpin`]: each pins it again under its turn) — or, for a snapshot whose
/// memory is only in the object store, none: each restore pages it in lazily ([`Inner::pages`]).
struct Plan {
    m: Manifest,
    /// [`Instance::older_snapshot_reason`].
    older: Option<String>,
    hot: Option<HotReady>,
    /// How its servers get their memory.
    on: On,
    /// How long it waited for the hot tier's room.
    queued: Duration,
    /// Woken when the pin goes: a blocked head may need the tier's room.
    gate: Arc<Gate>,
    /// gVisor: what its restores run (each gets its own `image_dir`).
    gvisor: Option<instance::GvisorRestore>,
    _store: StoreLock,
    /// Background compression waits while it lives.
    _restoring: super::disk::Restoring,
}

impl Plan {
    /// Lets the hot tier go once the instances restoring it are launched (each pins it again
    /// under its turn, [`Inner::pin_for`]): a request waiting in the gate holds nothing the head
    /// of the queue needs. A head blocked on the room it held retries.
    fn unpin(&mut self) {
        if self.hot.as_mut().is_some_and(HotReady::unpin) {
            self.gate.released();
        }
    }
}

impl Drop for Plan {
    fn drop(&mut self) {
        self.unpin();
    }
}

/// A build's hot tier, and a hibernate's staging: the daemon's [`SystemHot`], but short of room for
/// a VM, a dump or the new hot file it evicts as a spawn does ([`Inner::evict_idle_hot`]: an idle
/// hot tier whose disk tier is still being written is finished first), so Propel's own cache never
/// refuses these either.
struct EvictingHot<'a>(&'a Inner);

impl snapshots::hot::HotEnv for EvictingHot<'_> {
    fn mount(&self, kind: &HotKind) -> Result<()> {
        self.0.hot_env().mount(kind)
    }
    fn check(&self, kind: &HotKind) -> Result<()> {
        self.0.hot_env().check(kind)
    }
    fn create(
        &self,
        kind: &HotKind,
        path: &Path,
        bytes: u64,
        over: &mut Option<snapshots::hot::Hold>,
    ) -> Result<snapshots::hot::HotFile> {
        self.0
            .hot_env()
            .create_evicting(kind, path, bytes, over, &mut |e| self.0.evict_idle_hot(&[], e))
    }
    fn settle(&self, kind: &HotKind, path: &Path, id: &str, waits: bool) {
        self.0.hot_env().settle(kind, path, id, waits);
    }
    fn release(&self, kind: &HotKind, bytes: u64) {
        self.0.hot_env().release(kind, bytes);
    }
    fn stage(&self, to: &StagingDir, bytes: u64) -> Result<bool> {
        self.0
            .hot_env()
            .stage_evicting(to, bytes, &mut |e| self.0.evict_idle_hot(&[], e))
    }
    fn prepare(&self, to: &StagingDir) {
        self.0.hot_env().prepare(to);
    }
    fn stage_ahead(
        &self,
        to: &StagingDir,
        bytes: u64,
        room: Option<snapshots::hot::Hold>,
        becomes_hot: bool,
    ) -> snapshots::hot::Staging {
        self.0.hot_env().stage_ahead(to, bytes, room, becomes_hot)
    }
    fn room(&self, parts: &[u64], what: instance::RamUse) -> Result<Vec<snapshots::hot::Hold>> {
        self.0
            .hot_env()
            .room_evicting(parts, what, &mut |e| self.0.evict_idle_hot(&[], e))
    }
}

/// Whom a [`Plan`] is for.
#[derive(Clone, Copy)]
enum Whose<'a> {
    /// So many new servers.
    New(u32),
    /// So many, in the place of others (`spawn --replace`), of which one is on this.
    InPlaceOf(u32, &'a On),
    /// Those for which room is held on this backing, or is before the server ends that has it: no check
    /// beforehand.
    Held(&'a On),
}

/// What the servers a plan is for are tried on first ([`BackingDecision::first`]): `whose` they are, their
/// snapshot, its hot file if there is one, everything listed now, and whether so many fit on a backing beside that.
fn first_on(
    backing: &BackingDecision,
    whose: Whose<'_>,
    (snapshot, hot): (&str, Option<&HotKind>),
    all: &[Listed],
    fits: &mut dyn FnMut(MemoryBacking, u32) -> Result<()>,
) -> Result<On> {
    let of = match whose {
        Whose::Held(on) => For::Held(on),
        Whose::New(_) | Whose::InPlaceOf(..) => For::New {
            in_use: instance::dependents_in(all, snapshot).next().is_some(),
        },
    };
    let first = backing.first(hot, of);
    match whose {
        Whose::InPlaceOf(n, was) => backing.in_place_of(was, first, &mut |on| fits(on, n)),
        _ => Ok(first),
    }
}

/// The per-instance knobs of a spawn or reset.
#[derive(Debug, Clone, Copy)]
struct Knobs {
    clock_offset_ms: i64,
    clock_from: ClockFrom,
    inject_entropy: bool,
    wait_ready: bool,
    timeout_ms: u64,
    started_mono_ns: i64,
    /// `wait_capacity_ms`: until when a capacity refusal is waited out.
    deadline: Option<Instant>,
}

/// What an instance thread is handed besides its spec.
struct Start {
    spec: SpawnSpec,
    recorder: Recorder,
    lock: crate::fsx::FileLock,
    turn: Option<Turn>,
    reserved: Option<Reserved>,
    /// The room of the instance it replaces, held for it ([`Inner::hold_for_successor`]).
    held: Option<Placeholder>,
    deadline: Option<Instant>,
    report: mpsc::Sender<Result<Instance>>,
    ckpt: checkpoint::Slot,
}

/// A successor's start refused: the user killed its predecessor while it was being replaced.
fn killed_meanwhile(pred: &str) -> PropelError {
    PropelError::NotFound {
        kind: "instance".into(),
        id: format!("{pred} (killed while it was being replaced)"),
    }
}

fn guard<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Auto-generated names held by a spawn until it returns: by then its instances are in the
/// table (or were killed), so the names are either listed or free again.
struct Claim<'a> {
    set: &'a Mutex<BTreeSet<String>>,
    names: Vec<String>,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        let mut c = guard(self.set);
        for n in &self.names {
            c.remove(n);
        }
    }
}

/// How many of the players that were sent to `i`, whose clients speak `protocols`, it doesn't let in
/// ([`handoff::strangers`]).
fn strangers(i: &Instance, protocols: &[i32]) -> u32 {
    let Some(at) = i.ports.first().and_then(|p| p.host.as_deref()?.parse().ok()) else {
        return 0;
    };
    let offers = |p| crate::mc::slp::protocol_for(at, p, crate::mc::slp::ANSWER_TIMEOUT).ok();
    u32::try_from(handoff::strangers(protocols, offers)).unwrap_or(u32::MAX)
}

/// An instance being replaced ([`Inner::replacing`]); dropping it ends that.
struct Replacing<'a> {
    inner: &'a Inner,
    id: String,
}

impl Drop for Replacing<'_> {
    fn drop(&mut self) {
        guard(&self.inner.table).replacing.remove(&self.id);
    }
}

fn not_running(l: &Listed) -> PropelError {
    PropelError::NotFound {
        kind: "running instance".into(),
        id: format!("{} ({})", l.id, l.state()),
    }
}

impl Supervisor {
    /// Reconciles what a previous daemon left (spec §3.2), opens the slot pool and starts
    /// building its slots, and resumes pending disk tiers. What runs in its directories is ended, so
    /// they are its own by then: `daemon_lock` says so.
    pub fn start(mut cfg: DaemonConfig, daemon_lock: crate::store::DaemonLock) -> Result<Supervisor> {
        #[cfg(target_os = "linux")]
        if let Err(e) = crate::oom::protect_daemon() {
            crate::logln!(
                "propel-engine serve: out of memory, the kernel may end this daemon, and all servers with it: it may \
                 not ask to be spared ({e})"
            );
        }
        crate::hugepool::set_policy(crate::hugepool::Policy::of(cfg.static_hugepages, &cfg.backing));
        let hot_kind = cfg.backing.hot_kind();
        // On macOS servers map a file on disk, which needs none of what one in RAM does.
        let maps_tmpfs = cfg.backing.mode == MemoryBacking::File4k && hot_kind == HotKind::Tmpfs;
        snapshots::hot::set_mapped(maps_tmpfs);
        cfg.vmm = crate::vmm::settle(&cfg.vmm, &cfg.store.run)?;
        #[cfg(target_os = "macos")]
        leave_out_of_backups(&cfg.store);
        let disk = DiskJobs::new(cfg.store.clone(), super::disk::Placement::for_daemon(cfg.cgroup));
        if let Some(rt) = &cfg.gvisor {
            // A previous daemon's sandboxes: their `null-netns` mounts and netns, and roots
            // whose image is gone. The control port stays root's while this daemon runs.
            let swept = crate::gvisor::host::sweep(&cfg.store.instances())
                + crate::gvisor::host::sweep_roots(&rt.roots)
                + crate::gvisor::host::sweep_images(&cfg.store.shm().join(crate::gvisor::IMAGES_DIR));
            if swept > 0 {
                crate::logln!("propel-engine serve: reconcile: {swept} gVisor leftover(s) removed");
            }
            crate::gvisor::host::guard_control(&cfg.net.cidr(), true)?;
        }
        let mut report = reconcile::run(&cfg.store, cfg.net);
        #[cfg(target_os = "linux")]
        crate::thp::tidying::may_be_stopped(&cfg.store.run);
        let hot_env = SystemHot {
            evict: false,
            ..SystemHot::of_daemon(&cfg.store, &cfg.backing)
        };
        // What servers of this daemon can't map goes, and its 2 MiB pages with it: nothing runs yet, so
        // nothing maps it. The UFFD handler reads either kind. What has to stay for now goes later.
        let mut left = crate::backing::hot_need(cfg.backing.mode)
            .filter(HotKind::takes_ram)
            .map(|kind| snapshots::Leftovers::new(kind, hot_env.clone()));
        let of = cfg.store.clone();
        let mut evict_others = move || {
            if let Some(left) = &mut left
                && let Ok(_store) = of.try_lock_shared()
            {
                left.evict(&of);
            }
        };
        evict_others();
        // After the sweep (a mount would hide a previous daemon's leftovers under it): a daemon
        // started over an older one's mounts (an upgrade) has its dump tmpfs before any
        // checkpoint stages a dump there, and 2 MiB pages before any hot file is written.
        if cfg.gvisor.is_none() && (hot_kind == HotKind::Hugetlbfs || maps_tmpfs) {
            use crate::snapshots::hot::HotEnv;
            if let Err(e) = hot_env.mount(&hot_kind) {
                crate::logln!("propel-engine serve: the hot tier's filesystems: {e}");
            }
        }
        let (sleeping, released, stopped) = durable::reconcile(&cfg.store);
        report.leases_released = released;
        report.instances_stopped = stopped;
        let gate = Gate::new();
        // A disk tier written lets its idle hot tier go: at once when it is of the kind nothing here
        // maps, else a request waiting for room tries again.
        let g = gate.clone();
        disk.on_written(Box::new(move || {
            evict_others();
            g.released();
        }));
        report.disk_tiers_resumed = disk.resume();
        let baseline = crate::hugepool::Pool::host(&cfg.store.run)
            .persistent()
            .unwrap_or(0);
        let runner: Arc<dyn crate::setup::Runner + Send + Sync> = Arc::new(crate::setup::RealRunner);
        // Networks live as long as the daemon: what a previous one's left on the host goes (its slots'
        // netns are rebuilt by the pool).
        let groups = Arc::new(Groups::new(cfg.net, runner.clone()));
        groups.clear();
        let g = gate.clone();
        let pool = SlotPool::open(
            PoolConfig {
                net: cfg.net,
                size: cfg.max_instances as usize,
                max_asleep: cfg.max_asleep as usize,
                lock_dir: lock_dir(),
                netns_dir: PathBuf::from(crate::net::slots::NETNS_DIR),
                bind: Ipv4Addr::LOCALHOST,
                ports_ahead: crate::probe::is_wsl(&cfg.summary.kernel),
                runner,
            },
            Box::new(move || g.released()),
        )?;
        let gr = groups.clone();
        pool.before_release(Box::new(move |n| gr.detach_slot(n)));
        if pool.size() == 0 {
            return Err(PropelError::CapacityExhausted {
                unit: "slots".into(),
                resource: "network slots: every slot is locked or its host ports are taken".into(),
                need: 1,
                available: 0,
                retry_after_s: propel_proto::error::DEFAULT_RETRY_AFTER_S,
            });
        }
        let warm = pool.clone();
        std::thread::Builder::new()
            .name("slot-warm".into())
            .spawn(move || warm.warm())
            .map_err(PropelError::internal)?;
        crate::logln!(
            "propel-engine serve: reconcile: {} orphan(s) killed, {} instance dir(s), {} staging, {} scratch, {} slot(s), {} hot file(s) removed; {} disk tier(s) resumed; {} volume lease(s) released, {} instance(s) stopped, {} asleep or stopped kept",
            report.orphans_killed,
            report.instances_removed,
            report.staging_removed,
            report.scratch_removed,
            report.slots_torn_down,
            report.hot_files_removed,
            report.disk_tiers_resumed,
            report.leases_released,
            report.instances_stopped,
            sleeping.len()
        );
        #[cfg(target_os = "linux")]
        let uncounted = cfg
            .cgroup
            .then(|| crate::fc::cgroup::memory_uncounted(Path::new(crate::fc::cgroup::CGROUP_ROOT)))
            .flatten()
            .inspect(|why| crate::logln!("propel-engine serve: {} ({why})", crate::doctor::UNCOUNTED));
        #[cfg(not(target_os = "linux"))]
        let uncounted = None;
        let table = Table {
            sleeping: sleeping.into_iter().map(|r| (r.instance.id.clone(), r)).collect(),
            ..Table::default()
        };
        let inner = Arc::new(Inner {
            table: Mutex::new(table),
            reconcile: report,
            baseline,
            uncounted,
            ..Inner::new(cfg, gate, pool, disk, groups, daemon_lock)
        });
        if let Some(r) = &inner.cfg.remote {
            r.start_renewer();
            crate::logln!(
                "propel-engine serve: object store {} (prefix {:?}, {}), host {}",
                r.cfg.store_id(),
                r.cfg.prefix,
                if r.cfg.credentials.is_some() {
                    "signed"
                } else {
                    "anonymous"
                },
                r.leases.host()
            );
            let committed = crate::volume::list(&inner.cfg.store)
                .into_iter()
                .filter_map(|v| v.committed_snapshot);
            let resumed = r.resume_pushes(committed);
            if resumed > 0 {
                crate::logln!("propel-engine serve: reconcile: {resumed} hibernate push(es) resumed");
            }
        }
        let gateways = inner.reconcile_gateways();
        if gateways > 0 {
            crate::logln!(
                "propel-engine serve: reconcile: {gateways} wake-on-join gateway(s) back on their slots"
            );
        }
        if inner.cfg.prewarm {
            inner.start_prewarm();
        }
        inner.start_keeper();
        inner.start_base_maker();
        #[cfg(target_os = "linux")]
        inner.start_watch();
        #[cfg(target_os = "macos")]
        inner.start_clocks();
        Ok(Supervisor { inner })
    }
}

/// Gigabytes that change by the minute, and which a build makes again, stay out of the user's backups:
/// the snapshots' memory, the snapshots and images themselves, and what runs. The volumes' worlds are
/// backed up.
#[cfg(target_os = "macos")]
fn leave_out_of_backups(store: &Store) {
    for dir in [
        store.run.clone(),
        store.disk_hot_dir(),
        store.snapshots_dir(),
        store.images_dir(),
        crate::assets::AssetStore::new(&store.home).runtime,
    ] {
        let _ = std::fs::create_dir_all(&dir);
        if let Err(e) = crate::macos::leave_out_of_backups(&dir) {
            crate::logln!("propel-engine serve: {} stays in the backups: {e}", dir.display());
        }
    }
}

/// What hot tiers of `kind` take up, as the host has it now, and what its size allows Propel's cache
/// ([`super::keeper`]): its memory, or the space on `store`'s disk for those on it. `None` when the
/// system doesn't say.
fn cache_room(kind: &HotKind, store: &Store) -> Option<(Limits, Memory)> {
    if !kind.takes_ram() {
        let s = snapshots::hot::fs_space(&store.home)?;
        let free = Memory {
            available: s.free,
            stalled: 0.0,
        };
        return Some((Limits::of_disk(s.total), free));
    }
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    let pressure = std::fs::read_to_string("/proc/pressure/memory").ok();
    let total = crate::probe::meminfo_value(&meminfo, "MemTotal")? << 10;
    Some((Limits::of(total), Memory::parse(&meminfo, pressure.as_deref())?))
}

/// The remedy of what only the Firecracker backend offers.
const ON_FIRECRACKER: &str = "run the daemon on a host with KVM (the Firecracker backend)";

/// A push or pull running inside its request, counted by `busy` until it returns: a restart,
/// an upgrade or an uninstall would cut it off.
struct Transfer<'a>(&'a AtomicUsize);

impl<'a> Transfer<'a> {
    fn new(count: &'a AtomicUsize) -> Transfer<'a> {
        count.fetch_add(1, Ordering::SeqCst);
        Transfer(count)
    }
}

impl Drop for Transfer<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Inner {
    fn run(&self) -> &Path {
        &self.cfg.store.run
    }

    /// `i` with its wake-on-join gateway's counters (kept by its slot's forwarder; none once it
    /// let the slot go, which another instance may hold now).
    fn with_stats(&self, mut i: Instance) -> Instance {
        if let (Some(w), Some(n)) = (i.wake.as_mut(), i.slot.and_then(|s| u16::try_from(s).ok()))
            && let Some(g) = self.pool.kept_gate(n, &i.id)
        {
            w.stats = g.wake_stats();
        }
        i
    }

    fn hot_env(&self) -> SystemHot {
        SystemHot::of_daemon(&self.cfg.store, &self.cfg.backing)
    }

    /// [`Inner::hot_env`] for the daemon's own cleanup: the pages nothing holds stay in the pool as a
    /// hot file goes, for the next instance, where instances take any.
    fn lingering_env(&self) -> SystemHot {
        SystemHot {
            lingering: self.cfg.backing.hot_kind() == HotKind::Hugetlbfs,
            ..self.hot_env()
        }
    }

    /// The start's pre-warm of the snapshot last restored from ([`snapshots::prewarm_pick`]),
    /// on a thread of its own: only when its hot tier and one instance of it fit beside
    /// everything live with nothing evicted (the pool grown for both, nothing reserved) and the
    /// hot tier leaves the host enough RAM ([`Limits::short_by`]), its images trusted by stamp. A
    /// restore of another snapshot (wakes and volume-backed spawns too), a hibernate, a build,
    /// `rm`, `prune`, `warm`, `volumes rm`, a checkpoint and the shutdown cancel it
    /// ([`Inner::yield_prewarm`]); a restore of the same snapshot waits for it and finds the hot
    /// tier ready.
    fn start_prewarm(self: &Arc<Self>) {
        let now = jiff::Timestamp::now();
        let Some(m) = snapshots::prewarm_pick(&self.cfg.store, Some(&self.cfg.host), now) else {
            return;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let (me, flag, id) = (self.clone(), cancel.clone(), m.id.clone());
        let handle = std::thread::Builder::new()
            .name("prewarm".into())
            .spawn(move || me.prewarm(&id, &flag));
        match handle {
            Ok(h) => {
                *guard(&self.prewarm) = Some(PrewarmJob {
                    id: m.id,
                    cancel,
                    handle: Some(h),
                });
            }
            Err(e) => crate::logln!("propel-engine serve: {}: no pre-warm ({e})", m.id),
        }
    }

    fn prewarm(&self, id: &str, cancel: &AtomicBool) {
        let store = &self.cfg.store;
        let r = (|| {
            // Not waited for: an `rm`/`prune`/`warm` holding the store stops the pre-warm anyway.
            let _store = store.try_lock_shared()?;
            let m = snapshots::load(store, id)?;
            let backing = self.cfg.backing.mode;
            let kind = Self::hot_want(&m, backing).unwrap_or_else(|| self.cfg.backing.hot_kind());
            if self.cfg.gvisor.is_some() && kind != HotKind::Tmpfs {
                return Ok(None);
            }
            let takes = if kind.takes_ram() {
                m.artifacts.mem.bytes
            } else {
                m.artifacts.mem.nonzero_bytes
            };
            // Not for the memory keeper to drop again.
            if !self.keeps_all()
                && self
                    .cache_room()
                    .is_some_and(|(l, mem)| l.short_by(mem.without(takes)) > 0)
            {
                crate::logln!(
                    "propel-engine serve: no pre-warm of {id}: it would leave the host short of room for others"
                );
                return Ok(None);
            }
            // Comfortably: the hot tier and an instance of it, taking nothing anyone holds.
            self.precheck(&m, Some(&kind), 1, backing)?;
            let env = SystemHot {
                evict: false,
                ..self.hot_env()
            };
            snapshots::prewarm(store, id, &kind, &env, cancel)
        })();
        if !matches!(r, Ok(Some(_))) {
            // What the check grew the pool by, for a pre-warm that isn't.
            release_pool(self.run(), 0);
        }
        match r {
            Ok(Some(w)) => crate::logln!(
                "propel-engine serve: pre-warmed {id} from its disk tier in {:.0} ms",
                w.timings_ms.values().sum::<f64>()
            ),
            Ok(None) => {}
            Err(_) if cancel.load(Ordering::SeqCst) => {
                crate::logln!("propel-engine serve: the pre-warm of {id} gave way to a request");
            }
            Err(e) => crate::logln!("propel-engine serve: no pre-warm of {id}: {e}"),
        }
    }

    /// Stops the start's pre-warm and waits for it to end (within one chunk) — unless it warms
    /// `keep`: a restore of that snapshot lets it finish and waits for it, so its admission
    /// then finds the hot tier made rather than counting it beside the one being made.
    fn yield_prewarm(&self, keep: Option<&str>) {
        let job = guard(&self.prewarm).take();
        if let Some(mut j) = job {
            if keep != Some(j.id.as_str()) {
                j.cancel.store(true, Ordering::SeqCst);
            }
            if let Some(h) = j.handle.take() {
                let _ = h.join();
            }
        }
    }

    /// The store, taken alone ([`Store::lock_exclusive`]: one try). The memory keeper's short
    /// holds are waited for rather than refused as someone's work, and a base being made gives way.
    fn lock_alone(&self) -> Result<StoreLock> {
        self.bases.give_way();
        let _tending = guard(&self.tending);
        self.cfg.store.lock_exclusive()
    }

    /// [`cache_room`] of this daemon's hot tiers.
    fn cache_room(&self) -> Option<(Limits, Memory)> {
        cache_room(&self.cfg.backing.hot_kind(), &self.cfg.store)
    }

    /// Whether the memory keeper has nothing to give back on this host: the pool is static, and
    /// the hot tiers are on it.
    fn keeps_all(&self) -> bool {
        self.cfg.static_hugepages && self.cfg.backing.hot_kind() == HotKind::Hugetlbfs
    }

    /// Starts the memory keeper ([`super::keeper`]), until the shutdown.
    fn start_keeper(self: &Arc<Self>) {
        let k = self
            .cache_room()
            .filter(|_| !self.keeps_all())
            .map(|(limits, _)| Keeper::new(limits));
        let me = self.clone();
        let handle = std::thread::Builder::new()
            .name("keeper".into())
            .spawn(move || me.keep(k));
        match handle {
            Ok(h) => *guard(&self.keeper) = Some(h),
            Err(e) => crate::logln!(
                "propel-engine serve: idle hot tiers stay in RAM and the store isn't pruned by itself ({e})"
            ),
        }
    }

    /// Looks at the host's memory while something runs, until the shutdown ([`memory`]).
    #[cfg(target_os = "linux")]
    fn start_watch(self: &Arc<Self>) {
        let me = self.clone();
        let started = std::thread::Builder::new().name("memory".into()).spawn(move || {
            memory::keep_looking(
                &me.watch,
                (&me.keeper_stop, memory::LOOK),
                || (guard(&me.table).live.len(), guard(&me.builds).len()),
                instance::available,
                |told| crate::logln!("propel-engine serve: {told}"),
            );
        });
        if let Err(e) = started {
            crate::logln!("propel-engine serve: nobody says when this machine runs out of memory ({e})");
        }
    }

    /// The memory keeper's loop: the host's memory every so often ([`Keeper::nap`]); what Propel
    /// holds of it every [`keeper::TEND_EVERY`], and as soon as the host gets short. No `k`: no memory it holds
    /// goes. The free space on the store's disk is looked at every [`keeper::LOOK_AT_DISK_EVERY`], and the store
    /// pruned every [`keeper::PRUNE_EVERY`].
    fn keep(&self, mut k: Option<Keeper>) {
        let (mut tended, mut was_short, mut holds) = (None::<Instant>, false, true);
        let mut looked_at_disk = Instant::now();
        let mut prune_at = Instant::now() + keeper::PRUNE_FIRST;
        loop {
            let nap = match &k {
                None => keeper::LOOK_AT_DISK_EVERY,
                Some(k) => k.nap(holds),
            };
            if self.keeper_stop.sleep(nap) {
                return;
            }
            if Instant::now() >= prune_at {
                let next = if self.prune_unasked() {
                    keeper::PRUNE_EVERY
                } else {
                    keeper::PRUNE_AGAIN
                };
                prune_at = Instant::now() + next;
            }
            if looked_at_disk.elapsed() >= keeper::LOOK_AT_DISK_EVERY {
                looked_at_disk = Instant::now();
                self.keep_disk_from_bases();
            }
            let Some(k) = k.as_mut() else { continue };
            let Some((_, mem)) = self.cache_room() else {
                continue;
            };
            let short = k.is_short(mem);
            let due = tended.is_none_or(|t| t.elapsed() >= keeper::TEND_EVERY);
            if due || (short && !was_short) {
                tended = Some(Instant::now());
                holds = self.tend(k, mem);
            }
            was_short = short;
        }
    }

    /// The daemon's own prune ([`snapshots::prune_unasked`]): `false` when it has to be tried again
    /// soon, as something uses the store now or a removal failed. Takes the store alone only with
    /// something to remove. A request that wants it alone meanwhile waits for it
    /// ([`Inner::lock_alone`]), as one that shares it does.
    fn prune_unasked(&self) -> bool {
        let in_use =
            || !guard(&self.builds).is_empty() || self.background_jobs() > 0 || self.bases.is_making();
        if in_use() {
            return false;
        }
        let prune = |dry_run| {
            let (now, stop) = (jiff::Timestamp::now(), &self.keeper_stop.flag);
            let (short, env) = (self.disk_is_short(), self.lingering_env());
            snapshots::prune_unasked(&self.cfg.store, now, dry_run, short, &env, stop)
        };
        let r = match prune(true) {
            Ok(r) if r.removed.is_empty() => return true,
            Err(e) => Err(e),
            Ok(_) => {
                self.yield_prewarm(None);
                let _tending = guard(&self.tending);
                let Ok(_alone) = self.cfg.store.lock_exclusive() else {
                    return false;
                };
                // A prune takes a disk tier's half-written files for leftovers.
                if in_use() {
                    return false;
                }
                prune(false)
            }
        };
        // Even one that failed midway made room.
        self.gate.released();
        self.disk.retry_failed();
        match r {
            Ok(r) => {
                let what: Vec<&str> = r.removed.iter().map(|p| p.what.as_str()).collect();
                if !what.is_empty() {
                    crate::logln!(
                        "propel-engine serve: pruned {} item(s) long expired or unused ({} MiB): {}",
                        what.len(),
                        r.freed_bytes >> 20,
                        what.join(", ")
                    );
                }
                true
            }
            Err(e) => {
                crate::logln!("propel-engine serve: the store's own prune ended early: {e}");
                false
            }
        }
    }

    /// One look of the memory keeper: hands back the pages and drops the hot tiers it says. Whether
    /// there is anything left for a later one.
    fn tend(&self, k: &mut Keeper, mut mem: Memory) -> bool {
        let store = &self.cfg.store;
        let mut freed = false;
        // The pages nothing holds go first: with them back, the host may not be short any more. Not
        // while a restore is in flight, unless memory is scarce: it grows the pool before its
        // instance is admitted, and until then nothing says whose those pages are.
        if (k.is_scarce(mem) || !self.disk.restores().in_flight())
            && k.hands_back(self.quiet(), mem)
            && crate::instance::host::spare_pages(self.run()) > 0
        {
            release_pool(self.run(), 0);
            freed = true;
            mem = self.cache_room().map_or(mem, |(_, m)| m);
        }
        // The bases go before anything of a user's.
        while k.is_short(mem) && self.tends(|| self.drop_a_base(Some(Resource::Memory))) == Some(true) {
            mem = self.cache_room().map_or(mem, |(_, m)| m);
        }
        // Nobody asks between the two, whose tier the list then wouldn't have.
        let (mut tiers, unwanted) = {
            let mut asked = guard(&self.unwanted);
            let tiers = snapshots::hot_tiers(store);
            let unwanted = keeper::unwanted(&mut asked, &tiers);
            (tiers, unwanted)
        };
        let evict = |id: &str, why: Why| {
            self.tends(|| snapshots::evict_idle(store, id, why, &self.lingering_env()).is_some())
        };
        for id in unwanted {
            let Some(gone) = evict(&id, Why::Unwanted) else {
                break;
            };
            // One that stayed is like any other from here on.
            guard(&self.unwanted).remove(&id);
            if gone {
                tiers.retain(|t| t.id != id);
                freed = true;
                mem = self.cache_room().map_or(mem, |(_, m)| m);
            }
        }
        let wall = jiff::Timestamp::now();
        for t in k.to_note(&tiers, wall) {
            snapshots::note_in_use(store, &t.id);
        }
        for (id, why) in k.tend(&tiers, mem, Instant::now(), wall) {
            match evict(&id, why) {
                Some(true) => freed = true,
                Some(false) => k.stayed(&id, Instant::now()),
                None => break,
            }
        }
        if freed {
            self.gate.released();
        }
        !tiers.is_empty() || crate::hugepool::Pool::host(self.run()).grown() > 0
    }

    /// What the memory keeper does with the store in its hands. `None`: not now, the next look.
    fn tends(&self, f: impl FnOnce() -> bool) -> Option<bool> {
        if self.keeper_stop.is_stopped() {
            return None;
        }
        let _tending = guard(&self.tending);
        // Held alone by an `rm`, `prune` or `warm`.
        let _store = self.cfg.store.try_lock_shared().ok()?;
        Some(f())
    }

    /// How long no instance and no build has run; `None` while one does.
    fn quiet(&self) -> Option<Duration> {
        // One lock at a time.
        let idle = guard(&self.table).live.is_empty();
        let idle = idle && guard(&self.builds).is_empty();
        idle.then(|| guard(&self.last_work_ended).elapsed())
    }

    /// An instance or a build is ending: called before it leaves the table (or the builds), so
    /// [`Inner::quiet`] never counts from the one before it.
    fn work_ends(&self) {
        *guard(&self.last_work_ended) = Instant::now();
    }

    /// An instance of `mem_mib` on 2 MiB pages ended: its pages stay usable for the next spawn
    /// (growing 2 GiB costs 250–300 ms on GHA), but no more than one instance's worth idles, and
    /// the memory keeper hands that back before long.
    fn linger(&self, mem_mib: u32) {
        release_pool(self.run(), crate::backing::pages_for(mem_mib.into()));
    }

    /// The shutdown's last look: every hot tier a disk tier can re-warm goes, but for those on disk:
    /// they take no RAM, and the next start restores from them at once.
    fn drop_hot_tiers(&self) {
        if self.keeps_all() || !self.cfg.backing.hot_kind().takes_ram() {
            return;
        }
        let store = &self.cfg.store;
        let Ok(_store) = store.try_lock_shared() else {
            return;
        };
        for t in snapshots::hot_tiers(store).into_iter().filter(|t| t.idle) {
            snapshots::evict_idle(store, &t.id, "the daemon stops", &self.hot_env());
        }
    }

    /// A daemon that has just begun, with nothing in it.
    fn new(
        cfg: DaemonConfig,
        gate: Arc<Gate>,
        pool: Arc<SlotPool>,
        disk: Arc<DiskJobs>,
        groups: Arc<Groups>,
        daemon_lock: crate::store::DaemonLock,
    ) -> Inner {
        Inner {
            features: super::features(cfg.backend),
            cfg,
            gate,
            pool,
            disk,
            table: Mutex::default(),
            claimed: Mutex::new(BTreeSet::new()),
            snap_names: Mutex::new(BTreeSet::new()),
            builds: Mutex::new(BTreeMap::new()),
            builds_done: Condvar::new(),
            next_build: AtomicU64::new(0),
            reconcile: ReconcileReport::default(),
            broken_volumes: Mutex::default(),
            baseline: 0,
            shut: AtomicBool::new(false),
            wakes_in_flight: AtomicUsize::new(0),
            transfers_in_flight: AtomicUsize::new(0),
            public_stores: super::remote::PublicStores::default(),
            mds: super::inflight::InFlight::new(),
            groups,
            prewarm: Mutex::new(None),
            bases: Default::default(),
            base_maker: Mutex::new(None),
            tending: Mutex::new(()),
            unwanted: Mutex::default(),
            keeper: Mutex::new(None),
            keeper_stop: Stop::default(),
            watch: Mutex::default(),
            uncounted: None,
            last_work_ended: Mutex::new(Instant::now()),
            _daemon_lock: daemon_lock,
        }
    }

    fn only_in_ram(&self) -> Vec<Manifest> {
        snapshots::checkpoints_only_in_ram(&self.cfg.store)
    }

    /// How long the daemon stays to finish the copies of checkpoints, once it stops for what `why` says
    /// ([`ending`]). Without one to finish nobody is asked.
    fn time_for_copies(&self, why: &dyn Fn() -> ending::Why) -> Duration {
        let in_ram = self.cfg.backing.hot_kind().takes_ram();
        // One whose server was stopped for it may not be committed yet.
        let making = !guard(&self.table).replacing.is_empty();
        if !in_ram || (!making && self.only_in_ram().is_empty()) {
            return Duration::ZERO;
        }
        ending::time_for_copies(why(), |d| {
            ending::extend(std::env::var_os("NOTIFY_SOCKET").as_deref(), d)
        })
    }

    /// The last of a stop: the checkpoints that are only in RAM get their disk tier, for as long as `wait`.
    fn finish_checkpoints(&self, wait: Duration) {
        if wait.is_zero() {
            return;
        }
        let until = Instant::now() + wait;
        while !guard(&self.table).replacing.is_empty() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        self.disk.finish(&self.only_in_ram(), until);
    }

    fn listed(&self) -> Vec<Listed> {
        guard(&self.table).listed(self.run())
    }

    /// `count` auto-generated names (`<base>-<n>`, [`instance::auto_names`]) no live (or
    /// sleeping) instance and no concurrent spawn holds, claimed until the returned [`Claim`] drops: two spawns
    /// racing never pick the same name.
    fn claim_names(&self, base: Option<&str>, count: u32) -> Claim<'_> {
        let mut claimed = guard(&self.claimed);
        let listed = self.listed();
        // An asleep or stopped instance keeps its name too: `wake survival-1` must stay one.
        let live = listed
            .iter()
            .filter(|l| l.live || l.record.as_ref().is_some_and(|r| r.instance.state.is_sleeping()))
            .filter_map(Listed::name);
        let names = instance::auto_names(base, live.chain(claimed.iter().map(String::as_str)), count);
        claimed.extend(names.iter().cloned());
        Claim {
            set: &self.claimed,
            names,
        }
    }

    fn find(&self, arg: &str) -> Result<Listed> {
        instance::find(&self.listed(), arg).cloned()
    }

    fn find_live(&self, arg: &str) -> Result<Listed> {
        let l = self.find(arg)?;
        if l.live { Ok(l) } else { Err(not_running(&l)) }
    }

    fn refuse_if_shut(&self) -> Result<()> {
        if self.shut.load(Ordering::SeqCst) {
            return Err(PropelError::DaemonUnreachable {
                host: "this daemon".into(),
                message: "it is shutting down".into(),
            });
        }
        Ok(())
    }

    /// The hot tier a restore on `backing` needs: the backing's own filesystem, or
    /// (uffd, which reads either) whichever is there — rehydrated onto the backing's.
    fn hot_want(m: &Manifest, backing: MemoryBacking) -> Option<HotKind> {
        match crate::backing::hot_need(backing) {
            Some(k) => Some(k),
            None if snapshots::hot_state(m) == snapshots::HotState::Present => None,
            None => Some(crate::backing::hot_kind(backing)),
        }
    }

    /// Resolves, checks (rebuilding a stale one with `rebuild_stale`) and warms snapshot `arg`, on the backing
    /// that suits `whose` servers.
    fn plan(
        self: &Arc<Self>,
        arg: &str,
        rebuild_stale: bool,
        deadline: Option<Instant>,
        whose: Whose<'_>,
    ) -> Result<Plan> {
        let store = &self.cfg.store;
        let lock = store.lock_shared()?;
        let now = jiff::Timestamp::now();
        let (mut m, older) = snapshots::find_to_start(store, arg, Some(&self.cfg.host), now)?;
        self.yield_prewarm(Some(&m.id));
        let el = snapshots::eligibility(store, &m, Some(&self.cfg.host), now);
        if !el.is_eligible() {
            if !rebuild_stale || m.lifecycle == crate::manifest::Lifecycle::Durable {
                return Err(snapshots::refused(store, &m, el, &self.cfg.host, now));
            }
            m = self.rebuild(&m, deadline)?;
        }
        // Disk tiers being compressed wait until the restores are in (not across a rebuild's
        // bake); one short of room finishes them anyway ([`Inner::evict_idle_hot`]).
        let restoring = self.disk.restores().begin();
        if m.lifecycle == crate::manifest::Lifecycle::Durable {
            return Err(PropelError::InvalidArgument(format!(
                "snapshot {} is a hibernate snapshot: `propel-engine wake` its instance instead",
                m.id
            )));
        }
        if self.pages_remotely(&m)? {
            self.require(features::SNAPSHOTS_REMOTE, "a restore paged from a remote tier")?;
            return Ok(Plan {
                m,
                older,
                hot: None,
                on: On {
                    backing: self.cfg.backing.mode,
                    reason: None,
                },
                queued: Duration::ZERO,
                gate: self.gate.clone(),
                gvisor: None,
                _store: lock,
                _restoring: restoring,
            });
        }
        let asked = Instant::now();
        let mut began = asked;
        let hot = snapshots::hot_there(&m);
        let from = (m.id.as_str(), hot.as_ref());
        let first = first_on(&self.cfg.backing, whose, from, &self.listed(), &mut |on, n| {
            // With its hot file, if that has to be made.
            let make = Self::hot_want(&m, on).filter(|_| hot.is_none());
            self.fits(&m, make.as_ref(), n, on)
        })?;
        let count = match whose {
            Whose::New(n) | Whose::InPlaceOf(n, _) => n,
            Whose::Held(_) => 0,
        };
        let hot = retry_capacity(deadline, || {
            began = Instant::now();
            let id = m.id.clone();
            // As it is once this was refused: a start of the same may have been waited for.
            let hot = || snapshots::hot_now(&self.cfg.store, &id);
            (self.cfg.backing).first_or_for(first.backing, &hot, count, &mut |on, count| {
                self.pin(&mut m, count, on)
            })
        })?;
        let gvisor = self.gvisor_restore(&m)?;
        Ok(Plan {
            m,
            older,
            on: On {
                backing: hot.on,
                reason: hot.instead.or(first.reason),
            },
            hot: Some(hot.it),
            queued: began - asked,
            gate: self.gate.clone(),
            gvisor,
            _store: lock,
            _restoring: restoring,
        })
    }

    /// The hot tier `spec` restores from, pinned under its turn ([`snapshots::pin_hot`]) until
    /// the VM has mapped it: re-warmed if it was evicted while the spawn queued, room checked
    /// first for it and the instance (not the instance when `held` is room held for it). `None`
    /// for a restore that maps none (paged from the object store or a volume's chunks).
    fn pin_for(&self, spec: &SpawnSpec, held: bool) -> Result<Option<HotReady>> {
        if !spec.maps_hot() {
            return Ok(None);
        }
        let mut m = snapshots::load(&self.cfg.store, &spec.snapshot)?;
        let hot = self.pin(&mut m, u32::from(!held), spec.memory_backing)?;
        if let Some(ms) = hot.warm_ms {
            crate::logln!(
                "propel-engine serve: {}: re-warmed the hot tier of {} in {ms:.0} ms (evicted while it queued)",
                spec.id,
                spec.snapshot
            );
        }
        Ok(Some(hot))
    }

    /// Pins `m`'s hot tier for `count` instances ([`snapshots::pin_hot`]): one it must warm is
    /// admitted first with room for them (none: the instances' room is held already, and the
    /// hot file's own admission is the check), so a refused spawn never spends seconds
    /// rehydrating a hot tier for instances that can't run. Short of room, idle hot tiers but
    /// `m`'s are evicted.
    fn pin(&self, m: &mut Manifest, count: u32, backing: MemoryBacking) -> Result<HotReady> {
        let want = Self::hot_want(m, backing);
        let id = m.id.clone();
        snapshots::pin_hot(
            &self.cfg.store,
            m,
            want.as_ref(),
            &self.hot_env(),
            |m| match count {
                0 => Ok(()),
                n => self.precheck(m, want.as_ref(), n, backing),
            },
            |e| self.evict_idle_hot(&[id.as_str()], e),
        )
    }

    /// Whether `count` instances of `m` fit beside the hot tier their restore makes first
    /// (warmed as `want`, or the backing's kind): checked, the pool grown for both, nothing
    /// reserved.
    fn precheck(
        &self,
        m: &Manifest,
        want: Option<&HotKind>,
        count: u32,
        backing: MemoryBacking,
    ) -> Result<()> {
        self.fits(m, Some(want.unwrap_or(&HotKind::file())), count, backing)
    }

    /// [`Inner::precheck`], beside no hot tier unless one of kind `make` is made first.
    fn fits(&self, m: &Manifest, make: Option<&HotKind>, count: u32, backing: MemoryBacking) -> Result<()> {
        let mem = m.artifacts.mem.bytes;
        let (hot_pages, hot_ram) = make.map_or((0, 0), |kind| snapshots::hot::hot_room(kind, mem));
        let mem_mib = match &self.cfg.gvisor {
            Some(_) => m.fingerprint.memory_mib,
            None => u32::try_from(mem >> 20).unwrap_or(u32::MAX),
        };
        let loads = Loads::of_restore(backing, m.artifacts.mem.nonzero_bytes);
        let each = room::of_server(self.cfg.room, backing, mem_mib, loads);
        let (pages, ram) = crate::checkpoint::room(each, count, hot_ram);
        let what = instance::RamUse::of(&each).unwrap_or(instance::RamUse::TmpfsHot);
        crate::instance::host::check_room(self.run(), hot_pages + pages, ram, what, &[])
            .map(drop)
            .map_err(|e| {
                let e = match hot_ram >> 20 {
                    0 => e,
                    hot => e.noting(format_args!("{hot} MiB of it for the snapshot's memory")),
                };
                let e = match count {
                    1 => e,
                    n => e.noting(format_args!("for {n} servers")),
                };
                each.explains(e, 0)
            })
    }

    /// Whether `m`'s memory is only in the object store (no hot file, no ready disk tier): its
    /// restores page it in lazily through the UFFD handler, which this host must have.
    fn pages_remotely(&self, m: &Manifest) -> Result<bool> {
        if snapshots::hot_state(m) == snapshots::HotState::Present
            || snapshots::disk_ready(m)
            || crate::eligibility::remote_ready(m).is_none()
        {
            return Ok(false);
        }
        if !self.cfg.uffd {
            return Err(PropelError::EnvUnsupported {
                message: format!(
                    "snapshot {}'s memory is only in the object store, and a lazy restore needs userfaultfd, which this host lacks",
                    m.id
                ),
                remedy: Some(format!(
                    "`propel-engine snapshots pull {} --chunks` downloads it whole",
                    m.id
                )),
            });
        }
        Ok(true)
    }

    /// A lazy remote restore's page source for one instance of `m`, opened (and its snapshot
    /// leased) before anything is forked: a store that can't serve it fails here, with nothing
    /// started (`remote_fetch_failed`, or `remote_store_failed` for the lease).
    fn remote_pages(&self, m: &Manifest) -> Result<instance::Pages> {
        let tier = crate::eligibility::remote_ready(m)
            .ok_or_else(|| PropelError::Internal(format!("snapshot {} has no remote tier", m.id)))?;
        let (os, policy, pin): (Arc<dyn crate::remote::ObjectStore>, _, _) = match &self.cfg.remote {
            Some(r) if !tier.public || r.cfg.store_id() == tier.store => {
                let lease = r.leases.acquire(&m.id)?;
                let pin: Arc<dyn std::any::Any + Send + Sync> = Arc::new(lease);
                (r.os.clone(), r.policy, Some(pin))
            }
            // A public snapshot needs no credentials (and can't be leased).
            _ if tier.public => {
                let policy = crate::remote::chunks::FetchPolicy::default();
                (self.public_stores.at(&tier.store)?, policy, None)
            }
            _ => return Err(super::remote::no_store("a lazy remote restore")),
        };
        let source = crate::remote::chunks::open(&self.cfg.store, m, os, policy)?;
        let first = First::read(&self.cfg.store.snapshot_dir(&m.id), source.block_size());
        Ok(instance::Pages {
            source: Arc::new(source),
            first,
            pin,
        })
    }

    /// The page source a restore of `plan` brings: a remote one when its memory isn't here.
    fn pages(&self, plan: &Plan) -> Result<Option<instance::Pages>> {
        match plan.hot {
            Some(_) => Ok(None),
            None => self.remote_pages(&plan.m).map(Some),
        }
    }

    fn builder<'a>(
        &'a self,
        http: &'a crate::assets::download::Http,
        hv: &'a crate::vm::host::HostVms,
        env: &'a dyn snapshots::hot::HotEnv,
        admission: Option<&'a BuildAdmission>,
    ) -> crate::build::Builder<'a> {
        crate::build::Builder {
            store: &self.cfg.store,
            resolver: crate::resolve::Resolver {
                http,
                store: &self.cfg.store,
                endpoints: crate::resolve::Endpoints::default(),
                backend: self.cfg.backend,
            },
            hv,
            images: &crate::build::E2fs,
            rootfs: &self.cfg.assets.rootfs,
            host: &self.cfg.host,
            hot_kind: self.cfg.backing.hot_kind(),
            backing: &self.cfg.backing,
            hot_env: env,
            admission: admission.map(|a| a as &dyn crate::build::Admission),
            defer_disk_tier: true,
            compress: &snapshots::compress_now,
            clones: self.clones(),
            bases: Some(self),
        }
    }

    fn hypervisor(&self) -> crate::vm::host::HostVms {
        crate::vm::host::HostVms {
            program: self.cfg.vmm.clone(),
            kernel: self.cfg.assets.kernel_path(),
            rootfs: self.cfg.assets.rootfs.path.clone(),
            net: self.cfg.net,
            instances: crate::store::instances_dir(self.run()),
            cgroup: self.cfg.cgroup,
            behind: None,
            gvisor: self.cfg.gvisor.clone(),
            noted: Default::default(),
        }
    }

    /// `env_unsupported` for `what` unless this daemon offers `feature`: `Health.features` is
    /// the one list both what it reports and what it refuses come from.
    fn require(&self, feature: &str, what: &str) -> Result<()> {
        if self.features.iter().any(|f| f == feature) {
            return Ok(());
        }
        Err(PropelError::EnvUnsupported {
            message: format!(
                "{what} is not supported on the {} backend",
                self.cfg.backend.title()
            ),
            remedy: Some(ON_FIRECRACKER.into()),
        })
    }

    /// `env_unsupported` for an extra `network.ports` 52 on the gVisor backend: a sandbox's
    /// control server listens there (a constraint of the backend, not a feature).
    fn refuse_control_port(&self) -> Result<()> {
        if self.cfg.gvisor.is_none() {
            return Ok(());
        }
        Err(PropelError::EnvUnsupported {
            message: "network.ports 52 (the sandbox's control port) is not supported on the gVisor backend"
                .into(),
            remedy: Some(ON_FIRECRACKER.into()),
        })
    }

    /// A gVisor restore of `p` (`None` on Firecracker): the root its snapshot ran on, the
    /// `launch.json` sizes its mounts must match.
    fn gvisor_restore(&self, m: &Manifest) -> Result<Option<instance::GvisorRestore>> {
        let Some(rt) = &self.cfg.gvisor else {
            return Ok(None);
        };
        // However the snapshot was built (a `--rebuild-stale` of a Firecracker recipe too).
        if crate::gvisor::exposes_control(m.guest.ports.iter().map(|p| p.guest)) {
            self.refuse_control_port()?;
        }
        let image = m
            .artifacts
            .server_image()
            .ok_or_else(|| PropelError::Internal(format!("snapshot {} names no server image", m.id)))?;
        // The root is unpacked from it as root: only an image this store baked.
        if let Some(why) =
            crate::eligibility::image_path_problem(&self.cfg.store.home, &m.fingerprint.assets_hash, image)
        {
            return Err(PropelError::InvalidArgument(format!("snapshot {}: {why}", m.id)));
        }
        let root = crate::gvisor::host::ensure_root(rt, Path::new(&image.path))?;
        let launch = crate::gvisor::read_launch(
            &root,
            Path::new(propel_proto::guest::SERVER_DIR.trim_start_matches('/')),
        )?;
        Ok(Some(instance::GvisorRestore {
            runsc: rt.runsc.clone(),
            root,
            pages_meta: self
                .cfg
                .store
                .snapshot_dir(&m.id)
                .join(crate::gvisor::PAGES_META_IMG),
            image_dir: PathBuf::new(),
            vcpus: m.fingerprint.vcpus,
            run_mib: launch.vm.run_mib,
            tmp_mib: launch.vm.tmp_mib,
        }))
    }

    /// Runs `f` as a build: counted in `prepares_in_flight`, cancelled by `cancel` or a shutdown.
    fn as_build<T>(&self, cancel: Arc<AtomicBool>, f: impl FnOnce() -> Result<T>) -> Result<T> {
        self.refuse_if_shut()?;
        // A build needs its room more than a guess does.
        self.yield_prewarm(None);
        run_build(
            &self.builds,
            &self.next_build,
            &self.builds_done,
            &self.gate,
            cancel,
            || {
                let _building = self.bases.building();
                let r = f();
                self.work_ends();
                r
            },
        )
    }

    /// [`Inner::as_build`] of a snapshot. Its disk tier is written afterwards, and the base that it wants
    /// made after that.
    fn as_snapshot_build(&self, cancel: Arc<AtomicBool>, f: impl FnOnce() -> Result<Built>) -> Result<Built> {
        self.as_build(cancel, || {
            let t = Instant::now();
            let mut b = f()?;
            if let Some(mut wish) = b.bases.take() {
                let base = wish.base.take();
                self.bases
                    .want(base, t.elapsed(), |earlier| wish.is_instead_of(earlier));
            }
            // While it still counts as a build: the store's own prune takes what nothing is writing for
            // leftovers.
            if snapshots::disk_pending(&b.manifest) {
                self.disk.start(&b.manifest.id);
            }
            Ok(b)
        })
    }

    /// `m` as a volume is made from it: with a server image that has all its plugins. A layered snapshot's
    /// is its base's, so its recipe's own is made now (as a build, waiting for room until `deadline`), unless
    /// it is there. The caller holds the store.
    fn as_template(&self, mut m: Manifest, deadline: Option<Instant>) -> Result<Manifest> {
        // A world made of a base is somebody's, and so are its snapshots.
        crate::layers::BaseOf::unmark(&mut m);
        // A checkpoint makes no volume, whatever its image.
        if !crate::layers::is_layered(&m) || crate::checkpoint::is_checkpoint(&m) {
            return Ok(m);
        }
        let http = crate::assets::download::Http::new(self.cfg.transport.clone());
        let (hv, env) = (self.hypervisor(), EvictingHot(self));
        let admission = BuildAdmission {
            gate: self.gate.clone(),
            deadline,
        };
        let b = self.builder(&http, &hv, &env, Some(&admission));
        crate::logln!(
            "propel-engine serve: a server image of {} with all its plugins",
            m.id
        );
        let (path, meta) = self.as_build(crate::boot::current_cancel(), || {
            self.bases.give_way();
            b.own_image(&m, &mut |phase, msg| {
                crate::logln!("propel-engine serve: [{}] {msg}", phase.as_str())
            })
        })?;
        let servers = m.artifacts.images.iter_mut();
        for i in servers.filter(|i| i.role == crate::manifest::ImageRole::Server) {
            i.path = path.to_string_lossy().into_owned();
            (i.bytes, i.sha256) = (meta.bytes, meta.sha256);
        }
        m.extra.remove(crate::layers::LAYERING);
        Ok(m)
    }

    /// `--rebuild-stale`: a fresh snapshot of the stale one's recorded recipe, waiting for room
    /// until the spawn's `deadline`.
    fn rebuild(&self, stale: &Manifest, deadline: Option<Instant>) -> Result<Manifest> {
        let http = crate::assets::download::Http::new(self.cfg.transport.clone());
        let hv = self.hypervisor();
        let env = EvictingHot(self);
        let admission = BuildAdmission {
            gate: self.gate.clone(),
            deadline,
        };
        let b = self.builder(&http, &hv, &env, Some(&admission));
        crate::logln!(
            "propel-engine serve: {} is stale here; rebuilding it from its recorded recipe",
            stale.id
        );
        // Cancelled with the spawn: its client going away takes the rebuild out of the gate too.
        let built = self.as_snapshot_build(crate::boot::current_cancel(), || {
            b.rebuild(stale, &mut |phase, msg| {
                crate::logln!("propel-engine serve: [{}] {msg}", phase.as_str())
            })
        });
        Ok(built
            .map_err(|e| noting_assets(self.cfg.assets_note.as_deref(), hv.noted.explain(e)))?
            .manifest)
    }

    fn spec(&self, p: &Plan, name: Option<String>, slot: Option<u16>, k: &Knobs) -> SpawnSpec {
        let m = &p.m;
        let id = instance::instance_id();
        let gvisor = p.gvisor.clone().map(|g| instance::GvisorRestore {
            image_dir: self.cfg.store.shm().join(crate::gvisor::IMAGES_DIR).join(&id),
            ..g
        });
        let (backing, loads) = room::of_restore(p.on.backing, p.hot.is_some(), m);
        SpawnSpec {
            id,
            name,
            owner: None,
            snapshot: m.id.clone(),
            snapshot_name: m.name.clone(),
            program: self.cfg.vmm.clone(),
            vmstate: self.cfg.store.snapshot_dir(&m.id).join(crate::store::VMSTATE),
            hot: p.hot.as_ref().map(|h| h.path.clone()).unwrap_or_default(),
            memory_backing: backing,
            backing_reason: p.on.reason.clone(),
            // gVisor's memory file is its pages, not the guest's memory.
            mem_mib: match &gvisor {
                Some(_) => m.fingerprint.memory_mib,
                None => u32::try_from(m.artifacts.mem.bytes >> 20).unwrap_or(u32::MAX),
            },
            loads,
            nonzero_bytes: m.artifacts.mem.nonzero_bytes,
            ports: m.guest.ports.iter().map(|p| p.guest).collect(),
            egress: match m.guest.egress {
                crate::recipe::Egress::Nat => LaunchEgress::Nat,
                _ => LaunchEgress::None,
            },
            slot,
            clock_offset_ms: k.clock_offset_ms,
            clock_from: k.clock_from,
            inject_entropy: k.inject_entropy,
            wait_ready: k.wait_ready,
            timeout_ms: k.timeout_ms.max(1),
            started_mono_ns: k.started_mono_ns,
            warm_ms: p.hot.as_ref().and_then(|h| h.warm_ms),
            queued_ms: Some(crate::boot::ms(p.queued)),
            log_offset: m
                .stats
                .get(crate::build::SNAPSHOT_LOG_OFFSET)
                .and_then(Value::as_u64),
            created_at: None,
            run_dir: self.run().to_path_buf(),
            cgroup: self.cfg.cgroup,
            chunks: None,
            huge_blocks: self.cfg.huge_blocks,
            drives: instance::drives(&m.artifacts, false),
            volume_disk: None,
            keep_slot: false,
            metadata: None,
            // Past what the snapshot's guest RAM already serves (a checkpoint's), so a long poll
            // captured in it wakes on the first push.
            metadata_version: crate::checkpoint::metadata_version(m) + 1,
            pages: None,
            gvisor,
        }
    }

    /// Starts an instance thread for `spec`; its first report arrives on the returned channel.
    fn launch(
        self: &Arc<Self>,
        spec: SpawnSpec,
        turn: Option<Turn>,
        reserved: Option<Reserved>,
        held: Option<Placeholder>,
        deadline: Option<Instant>,
        successor_of: Option<&str>,
    ) -> Result<(String, mpsc::Receiver<Result<Instance>>)> {
        self.refuse_if_shut()?;
        if let Some(pred) = successor_of
            && guard(&self.table).killed.iter().any(|k| k == pred)
        {
            return Err(killed_meanwhile(pred));
        }
        let dir = instance::dir_of(self.run(), &spec.id);
        std::fs::create_dir_all(&dir).map_err(|e| PropelError::io("create", &dir, e))?;
        let lock = hold_lock(&dir)?;
        // Not admitted yet: its snapshot's hot tier isn't its to keep.
        let recorder = Recorder::new(
            &dir,
            Record {
                queued: true,
                ..instance::initial_record(&spec)
            },
        );
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let id = spec.id.clone();
        let mut table = guard(&self.table);
        // Checked again under the table lock the kill takes too: a successor never comes up
        // after its predecessor was killed. From here a kill finds the successor instead.
        if let Some(pred) = successor_of {
            table.replacing.remove(pred);
        }
        if let Some(pred) = successor_of
            && table.killed.iter().any(|k| k == pred)
        {
            drop(table);
            let _ = std::fs::remove_dir_all(&dir);
            return Err(killed_meanwhile(pred));
        }
        let me = self.clone();
        let flag = stop.clone();
        let ckpt = checkpoint::Slot::default();
        let start = Start {
            spec,
            recorder: recorder.clone(),
            lock,
            turn,
            reserved,
            held,
            deadline,
            report: tx,
            ckpt: ckpt.clone(),
        };
        let thread = std::thread::Builder::new()
            .name(format!("ins-{}", &id[id.len().saturating_sub(6)..]))
            .spawn(move || with_cancel(flag, || me.instance_main(start)))
            .map_err(|e| {
                let _ = std::fs::remove_dir_all(&dir);
                PropelError::Internal(format!("instance thread: {e}"))
            })?;
        table.live.insert(
            id.clone(),
            Live {
                recorder,
                stop,
                thread: Some(thread),
                durable: None,
                ckpt: Some(ckpt),
                mds_frozen: false,
                server: plugins::ServerUse::default(),
            },
        );
        Ok((id, rx))
    }

    /// The gate turn, then the hot tier pinned ([`Inner::pin_for`], held until the VM has mapped
    /// it), a slot from the pool and the capacity reservation (taking over `held`, the room of
    /// the instance it replaces). A refusal lets the pin go while it waits for a release. Where the 2 MiB
    /// pool can't grow for it, `spec` is on small pages from then on.
    fn admit(
        &self,
        spec: &mut SpawnSpec,
        dir: &Path,
        turn: Option<Turn>,
        held: &mut Option<Placeholder>,
        deadline: Option<Instant>,
    ) -> Result<(Prepared, Option<HotReady>)> {
        let t = Instant::now();
        let order = match held {
            Some(_) => Order::WithRoom,
            None => Order::Queued,
        };
        let turn = match turn {
            Some(t) => t,
            None => self.gate.turn(deadline, order)?,
        };
        let mut began = t;
        let (mut p, hot) = turn.admit(|| {
            began = Instant::now();
            // In small pages since it was planned, maybe.
            let from = spec.maps_hot().then(|| spec.snapshot.clone());
            let hot = || snapshots::hot_now(&self.cfg.store, from.as_ref()?);
            spec.take(&self.cfg.backing, &hot, &mut |spec| {
                let hot = self.pin_for(spec, held.is_some())?;
                let lease = self.pool.lease(&LeaseRequest {
                    want: spec.slot,
                    id: &spec.id,
                    egress: spec.egress,
                    keep: spec.keep_slot,
                    ports: spec.ports.len(),
                })?;
                let a = instance::with_eviction(
                    || admit_over(self.run(), dir, &spec.id, spec.claim(self.cfg.room), held),
                    |e| self.evict_idle_hot(&[spec.snapshot.as_str()], e),
                )?;
                let (slot, forwarder, release) = lease.into_parts();
                Ok((
                    Prepared::new(slot, forwarder, release, a, self.groups.clone()),
                    hot,
                ))
            })
        })?;
        p.admit_ms = crate::boot::ms(t.elapsed());
        p.queued_ms = crate::boot::ms(began - t);
        Ok((p, hot))
    }

    /// Admits and restores `spec` ([`Inner::admit`], [`restore`]): [`Record::queued`] until
    /// admitted (again on a retry), then it restores from the hot tier it pinned (re-warmed,
    /// maybe elsewhere), which it lets go once its VM has mapped it.
    fn admit_restore(
        &self,
        spec: &mut SpawnSpec,
        recorder: &Recorder,
        turn: Option<Turn>,
        held: &mut Option<Placeholder>,
        deadline: Option<Instant>,
    ) -> Result<crate::instance::host::Live> {
        let dir = recorder.dir();
        let mut r = recorder.get();
        if !r.queued {
            r.queued = true;
            recorder.put(&r);
        }
        let (p, hot) = self.admit(spec, dir, turn, held, deadline)?;
        let mut r = recorder.get();
        r.admitted(spec);
        if let Some(why) = &spec.backing_reason {
            crate::logln!(
                "propel-engine serve: {}: it is in 4 KiB pages ({}): {why}",
                spec.id,
                spec.memory_backing
            );
        }
        if let Some(h) = &hot {
            spec.hot.clone_from(&h.path);
            if let Some(ms) = h.warm_ms {
                let t = &mut r.instance.timings_ms;
                t.warm = Some(t.warm.unwrap_or_default() + ms);
            }
        }
        recorder.put(&r);
        let live = restore(spec, dir, recorder, p);
        drop(hot);
        live
    }

    /// An instance's thread: admit, restore (one retry of a KVM entry failure), record the
    /// restore on its snapshot once it is up ([`snapshots::mark_restored`], and for the first one what it
    /// asked for first, [`snapshots::keep_first`]: rm refuses the snapshot while the instance lives),
    /// report, hold.
    fn instance_main(self: Arc<Self>, s: Start) {
        let Start {
            mut spec,
            recorder,
            lock,
            mut turn,
            reserved,
            mut held,
            deadline,
            report,
            ckpt,
        } = s;
        let dir = recorder.dir().to_path_buf();
        let mut kvm_retried = false;
        let mut report = Reporter(Some(report));
        let outcome: Option<Instance> = loop {
            let attempt = self.admit_restore(&mut spec, &recorder, turn.take(), &mut held, deadline);
            let mut live = match attempt {
                Ok(l) => l,
                Err(e) if e.code() == ErrorCode::InfraKvmEntryFailed && !kvm_retried => {
                    kvm_retried = true;
                    crate::logln!("propel-engine serve: {}: {e}; retrying once", spec.id);
                    turn = self.gate.turn(deadline, Order::First).ok();
                    continue;
                }
                Err(e) => {
                    let mut r = recorder.get();
                    r.instance.state = InstanceState::Failed;
                    r.instance.error = Some(e.to_object());
                    recorder.put(&r);
                    let stopped = crate::boot::stop_requested();
                    report.send(Err(e));
                    // A kill or a shutdown during the restore leaves nothing to list.
                    break (!stopped).then_some(r.instance);
                }
            };
            if !spec.wait_ready {
                report.send(Ok(live.record().instance.clone()));
            }
            if let Err(e) = live.await_ready(&spec) {
                if e.code() == ErrorCode::InfraKvmEntryFailed && !kvm_retried && !report.sent() {
                    kvm_retried = true;
                    crate::logln!("propel-engine serve: {}: {e}; retrying once", spec.id);
                    drop(live);
                    turn = self.gate.turn(deadline, Order::First).ok();
                    continue;
                }
                let stopped = crate::boot::stop_requested();
                let r = live.fail(&e);
                report.send(Err(e));
                break (!stopped).then_some(r.instance);
            }
            // Its network group's links, before anyone hears it is ready.
            if let Some(n) = live.record().instance.slot {
                self.groups.attach(&spec.id, n as u16);
            }
            // Recorded before anyone hears it is up: an inspect right after sees it.
            snapshots::mark_restored(&self.cfg.store, &spec.snapshot);
            if let Some(first) = live.first() {
                snapshots::keep_first(&self.cfg.store, &spec.snapshot, first);
            }
            report.send(Ok(live.record().instance.clone()));
            // Its slot is its own now: a reset's reservation has done its job.
            drop(reserved);
            break self.hold_ephemeral(live, &ckpt, spec.mem_mib);
        };
        // A checkpoint that came too late is answered by its sender going away.
        ckpt.close(None);
        self.work_ends();
        guard(&self.table).live.remove(&spec.id);
        if let Some(i) = outcome {
            self.list_exited(i);
        }
        let _ = std::fs::remove_dir_all(&dir);
        drop(lock);
        if spec.memory_backing == propel_proto::api::MemoryBacking::Hugetlb2m {
            self.linger(spec.mem_mib);
        }
        self.gate.released();
    }

    /// Holds a ready instance without a volume until it is killed or crashes (`Some`: the
    /// record to list), or a checkpoint took its VM.
    fn hold_ephemeral(
        &self,
        mut live: crate::instance::host::Live,
        ckpt: &checkpoint::Slot,
        mem_mib: u32,
    ) -> Option<Instance> {
        loop {
            match live.hold_until(&|| ckpt.offered()) {
                Ended::Stopped => return None,
                Ended::Crashed(crash) => {
                    ckpt.close(Some(crash.error.clone()));
                    let why = crash.error.clone();
                    let i = crash.end().instance;
                    crate::logln!("propel-engine serve: {} crashed: {why}", i.id);
                    return Some(i);
                }
                Ended::Interrupted(l) => {
                    let Some(job) = ckpt.take() else {
                        live = *l;
                        continue;
                    };
                    let last = l.record().instance.clone();
                    match self.capture(*l, &job, mem_mib) {
                        Ok(c) => {
                            if job.finish(Ok(c)) {
                                return None;
                            }
                            // Its request gave up (and removed the staging): nothing will
                            // commit the snapshot or restore a successor.
                            let e = PropelError::Internal(
                                "the checkpoint's request gave up before the snapshot was reported".into(),
                            );
                            crate::logln!("propel-engine serve: checkpoint failed after the pause: {e}");
                            return Some(Instance {
                                state: InstanceState::Failed,
                                error: Some(e.to_object()),
                                pid: None,
                                ..last
                            });
                        }
                        Err((Some(l), e)) => {
                            let now = l.memory_failure().map_or("still ready", |_| "its memory is lost");
                            crate::logln!("propel-engine serve: checkpoint refused, {now}: {e}");
                            job.finish(Err(e));
                            live = *l;
                        }
                        Err((None, e)) => {
                            crate::logln!("propel-engine serve: checkpoint failed after the pause: {e}");
                            // Listed as failed: its VM is gone, its slot idled.
                            let failed = Instance {
                                state: InstanceState::Failed,
                                error: Some(e.to_object()),
                                pid: None,
                                ..last
                            };
                            job.finish(Err(e));
                            return Some(failed);
                        }
                    }
                }
            }
        }
    }

    /// Lists `i` among the exited instances (`ls --all`), the oldest dropped past
    /// [`EXITED_KEPT`].
    fn list_exited(&self, i: Instance) {
        let mut t = guard(&self.table);
        t.exited.push_back(i);
        while t.exited.len() > EXITED_KEPT {
            t.exited.pop_front();
        }
    }

    /// Freezes live instance `id`'s metadata for its successor (a reset's or a checkpoint's): a
    /// `PUT …/metadata` in flight finishes first, later ones are refused. The metadata and the
    /// version its guest serves (`None`: it is gone).
    fn freeze_mds(&self, id: &str) -> Option<(Option<Value>, u64)> {
        let _order = self.mds.quiet(id);
        let mut t = guard(&self.table);
        let l = t.live.get_mut(id)?;
        l.mds_frozen = true;
        let r = l.recorder.get();
        Some((r.metadata, r.metadata_version))
    }

    /// The room of an instance about to be replaced (a reset, a checkpoint), held for its
    /// successor `spec` before the old VM goes: a build, a warm or a spawn admitted meanwhile
    /// can't take what the kill frees. `None` (nothing held) if it can't be recorded.
    fn hold_for_successor(&self, spec: &SpawnSpec) -> Option<Placeholder> {
        crate::instance::host::hold_room(self.run(), spec.claim(self.cfg.room))
            .inspect_err(|e| crate::logln!("propel-engine serve: {}: its room isn't held: {e}", spec.id))
            .ok()
    }

    /// The same for a `spec` of another snapshot than the server that it follows, `old`, on `was`. That one may
    /// leave less than it needs: what is missing is waited for until `deadline`, and a refusal leaves `old` as it is.
    fn hold_for_other(
        &self,
        spec: &mut SpawnSpec,
        old: &str,
        was: MemoryBacking,
        deadline: Option<Instant>,
    ) -> Result<Placeholder> {
        let from = spec.snapshot.clone();
        let hot = || snapshots::hot_now(&self.cfg.store, &from);
        self.gate.turn(deadline, Order::First)?.admit(|| {
            spec.take(&self.cfg.backing, &hot, &mut |spec| {
                let what = (spec.claim(self.cfg.room), spec.memory_backing);
                instance::with_eviction(
                    || crate::instance::host::hold_room_after(self.run(), (old, was), what.clone()),
                    |e| self.evict_idle_hot(&[from.as_str()], e),
                )
            })
        })
    }

    /// Short of room (refusal `short`): drops the least recently used idle hot tier
    /// ([`snapshots::evict_one_for`]) but those in `except` (what the operation restores from).
    /// Whether one went. Sooner than that a base that is being made gives way, unless small pages do
    /// ([`Queue::give_way_for`](super::bases::Queue::give_way_for)), and one that is there goes.
    fn evict_idle_hot(&self, except: &[&str], short: &PropelError) -> bool {
        if self
            .bases
            .give_way_for(short, self.cfg.backing.fallback.is_some())
        {
            return true;
        }
        let store = &self.cfg.store;
        let Ok(_store) = store.try_lock_shared() else {
            return false;
        };
        if snapshots::evict_one_for(store, except, &self.hot_env(), short).is_some() {
            return true;
        }
        // Nothing can go yet, but idle hot tiers whose disk tier is still being written (paused
        // by restores, or starved in its idle cgroup) can once it is: Propel's own cache never
        // refuses a request, so they are finished now.
        let pending = snapshots::evictable_once_written(store, except, &self.hot_env(), short);
        if pending.is_empty() {
            return false;
        }
        crate::logln!(
            "propel-engine serve: short of room: finishing the disk tier of {} to evict its hot tier",
            pending.join(", ")
        );
        if !self.disk.rush(&pending, RUSH_WAIT) {
            crate::logln!("propel-engine serve: the disk tiers took longer than {RUSH_WAIT:?}");
        }
        snapshots::evict_one_for(store, except, &self.hot_env(), short).is_some()
    }

    /// A server of `was` is gone whose successor is on `on`, and starts next: the RAM that it is to have may be in the
    /// 2 MiB pool still, which keeps an instance's worth for the next server. Only under a turn that is held since
    /// before that end: whoever waits would take the pages first. (A checkpoint has none:
    /// [`Admission::give_pages_back`](crate::instance::host::Admission::give_pages_back).)
    fn hand_over_ram(&self, was: MemoryBacking, on: MemoryBacking) {
        if crate::checkpoint::leaves_the_pool(was, on) {
            release_pool(self.run(), 0);
        }
    }

    /// Lets `PUT …/metadata` reach live instance `id` again (a checkpoint refused before its
    /// pause).
    fn thaw_mds(&self, id: &str) {
        if let Some(l) = guard(&self.table).live.get_mut(id) {
            l.mds_frozen = false;
        }
    }

    /// Marks `l` as being replaced (a reset, a checkpoint) until the returned guard drops or its
    /// successor is launched: a `kill` meanwhile still finds it, even once its VM is gone.
    fn replacing(&self, l: &Listed) -> Replacing<'_> {
        guard(&self.table).replacing.insert(
            l.id.clone(),
            Listed {
                live: false,
                ..l.clone()
            },
        );
        Replacing {
            inner: self,
            id: l.id.clone(),
        }
    }

    /// Stops live instance `id` and waits until everything it held is released. Only the
    /// entry it stopped is removed: one a wake listed under the same id meanwhile stays (and a
    /// caller that wants it gone too, `forget_instance`, finds it live again).
    fn kill_id(&self, id: &str) {
        let Some((stop, thread)) = guard(&self.table).live.get_mut(id).map(|l| {
            bell::raise(&l.stop);
            (Arc::clone(&l.stop), l.thread.take())
        }) else {
            return;
        };
        if let Some(h) = thread {
            let _ = h.join();
        }
        guard(&self.table).remove_live(id, &stop);
    }

    /// Starts every instance of a spawn in parallel and waits for each report; all or nothing.
    /// Each takes over one of `held` (room held for it ahead, a checkpoint's forks') while any
    /// is left. `plan`'s pin goes once they are launched: queued, they hold nothing.
    fn start_all(
        self: &Arc<Self>,
        specs: Vec<SpawnSpec>,
        held: Vec<Placeholder>,
        k: &Knobs,
        plan: &mut Plan,
    ) -> Result<Vec<Instance>> {
        let mut started = Vec::new();
        let mut first_err = None;
        let mut held = held.into_iter();
        for spec in specs {
            match self.launch(spec, None, None, held.next(), k.deadline, None) {
                Ok(x) => started.push(x),
                Err(e) => {
                    first_err = Some(e);
                    break;
                }
            }
        }
        plan.unpin();
        let mut ok = Vec::new();
        for (id, rx) in &started {
            // A client that went away (Ctrl-C on a spawn queued for capacity) takes the whole
            // spawn with it: every instance is killed below, nothing is left listed.
            match report_or_cancel(id, rx) {
                Err(e) => {
                    first_err = Some(e);
                    break;
                }
                Ok(Ok(i)) => ok.push(i),
                Ok(Err(e)) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        match first_err {
            None => Ok(ok),
            Some(e) => {
                for (id, _) in &started {
                    self.kill_id(id);
                    // A failed sibling is part of this spawn's failure, not an instance to list.
                    guard(&self.table).exited.retain(|i| i.id != *id);
                }
                Err(e)
            }
        }
    }

    /// [`Backend::busy`] (see there): `Health.busy` reports the same answer.
    fn busy(&self) -> bool {
        let live = guard(&self.table).live.len() + self.wakes_in_flight.load(Ordering::SeqCst);
        let builds = guard(&self.builds).len();
        super::busy_with(live, builds, self.background_jobs(), !self.groups.is_empty())
    }

    /// Disk tiers being written, pushes to do, and transfers running inside their request.
    fn background_jobs(&self) -> u32 {
        let pushes = self.cfg.remote.as_ref().map_or(0, |r| r.pushes_pending());
        let transfers = u32::try_from(self.transfers_in_flight.load(Ordering::SeqCst)).unwrap_or(u32::MAX);
        self.disk
            .pending()
            .saturating_add(pushes)
            .saturating_add(transfers)
    }

    fn health(&self) -> Health {
        let pool = crate::hugepool::Pool::host(self.run());
        let live = guard(&self.table).live.len();
        // Drop `builds`'s guard before `busy()` takes it again: a guard inside the `Health { … }`
        // expression would live until the struct finishes and self-deadlock on the same thread.
        let builds = guard(&self.builds).len();
        let busy = self.busy();
        let (reserved, promised) = crate::instance::host::outstanding_here(&self.cfg.store.instances(), &[]);
        Health {
            status: HealthStatus::Ok,
            version: self.cfg.version.clone(),
            build_id: self.cfg.build_id.clone(),
            api: propel_proto::API_VERSION,
            backend: self.cfg.backend,
            host: self.cfg.summary.clone(),
            memory_backing: MemoryBackingInfo {
                mode: self.cfg.backing.mode,
                reason: self.cfg.backing.reason.clone(),
                instead: (self.cfg.backing.fallback).filter(|_| crate::hugepool::cannot_grow(&pool)),
            },
            memory: Some(memory::info(
                (self.cfg.room, self.cfg.backend),
                instance::available(),
                promised,
                guard(&self.watch).is_short(),
                self.uncounted.clone(),
            )),
            hugepages: HugepageInfo {
                policy: if self.cfg.static_hugepages {
                    HugepagePolicy::Static
                } else {
                    HugepagePolicy::Dynamic
                },
                total: pool.total().unwrap_or(0),
                free: pool.usable().unwrap_or(0),
                reserved,
                baseline: self.baseline,
            },
            slots: SlotInfo {
                total: u32::try_from(self.pool.size()).unwrap_or(u32::MAX),
                used: u32::try_from(self.pool.used()).unwrap_or(u32::MAX),
                asleep: Some(u32::try_from(self.pool.asleep()).unwrap_or(u32::MAX)),
            },
            instances: u32::try_from(live).unwrap_or(u32::MAX),
            prepares_in_flight: u32::try_from(builds).unwrap_or(u32::MAX),
            assets: AssetsInfo {
                provider: self.cfg.assets.provider.to_string(),
                assets_hash: self.cfg.assets.assets_hash.to_string(),
                firecracker: match self.cfg.backend {
                    propel_proto::api::BackendId::Firecracker => self.cfg.host.vmm.version.clone(),
                    propel_proto::api::BackendId::Gvisor | propel_proto::api::BackendId::Hvf => String::new(),
                },
                gvisor: (self.cfg.backend == propel_proto::api::BackendId::Gvisor)
                    .then(|| self.cfg.host.vmm.version.clone()),
            },
            pid: Some(std::process::id()),
            max_instances: Some(self.cfg.max_instances),
            max_asleep: Some(self.cfg.max_asleep),
            capacity_waiters: Some(self.gate.waiters()),
            disk_tiers_pending: Some(self.disk.pending()),
            disk_tiers_failed: Some(self.disk.failed()),
            reconcile: Some(self.reconcile.clone()),
            remote: self.cfg.remote.as_ref().map(|r| r.info()),
            features: self.features.clone(),
            busy: Some(busy),
        }
    }
}

/// A zero-kick reset's `minecraft:transfer` lines to instance `id`, all within
/// [`handoff::DRAIN_TIMEOUT`]; how many the console took. What fails is logged, never fatal
/// (that player is cut at the drain timeout, as a plain reset would).
fn send_transfers(id: &str, uds: &Path, lines: &[String]) -> usize {
    let deadline = Instant::now() + handoff::DRAIN_TIMEOUT;
    match crate::vsock::console_lines(uds, lines, deadline) {
        Ok(results) => {
            let mut sent = 0;
            for (line, r) in lines.iter().zip(results) {
                match r {
                    Ok(()) => sent += 1,
                    Err(e) => crate::logln!("propel-engine serve: reset {id}: `{line}`: {e}"),
                }
            }
            sent
        }
        Err(e) => {
            crate::logln!("propel-engine serve: reset {id}: no transfer sent: {e}");
            0
        }
    }
}

/// An instance thread's one report to the request that started it.
struct Reporter(Option<mpsc::Sender<Result<Instance>>>);

impl Reporter {
    fn send(&mut self, r: Result<Instance>) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(r);
        }
    }

    fn sent(&self) -> bool {
        self.0.is_none()
    }
}

/// How long a request short of room waits for idle hot tiers' disk tiers to be written
/// ([`Inner::evict_idle_hot`]): a 2 GiB guest's takes ~0.4 s on an idle host.
const RUSH_WAIT: Duration = Duration::from_secs(20);

/// Tracks one build in `builds`, runs `f` under `cancel`, and signals both `builds_done` and the
/// capacity `gate` once it finishes so queued requests retry with the freed room.
fn run_build<T>(
    builds: &Mutex<BTreeMap<u64, Arc<AtomicBool>>>,
    next_build: &AtomicU64,
    builds_done: &Condvar,
    gate: &Gate,
    cancel: Arc<AtomicBool>,
    f: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let n = next_build.fetch_add(1, Ordering::SeqCst);
    guard(builds).insert(n, cancel.clone());
    let r = with_cancel(cancel, f);
    guard(builds).remove(&n);
    builds_done.notify_all();
    gate.released();
    r
}

/// Runs `f` until it succeeds or fails for good: `capacity_exhausted` is waited out (its
/// `Retry-After`, at most what is left) until `deadline`. A stop or a cancel (the client went
/// away: [`crate::boot::with_cancel`]) ends the wait.
fn retry_capacity<T>(deadline: Option<Instant>, mut f: impl FnMut() -> Result<T>) -> Result<T> {
    loop {
        match f() {
            Err(e) if e.code() == ErrorCode::CapacityExhausted => {
                let left = deadline
                    .and_then(|d| d.checked_duration_since(Instant::now()))
                    .filter(|d| !d.is_zero());
                let Some(left) = left else { return Err(e) };
                let wait = Duration::from_secs(e.retry_after_s().unwrap_or(1).into()).min(left);
                let until = Instant::now() + wait;
                while let Some(slice) = until
                    .checked_duration_since(Instant::now())
                    .filter(|d| !d.is_zero())
                {
                    crate::boot::stop_checkpoint("while waiting for capacity")?;
                    std::thread::sleep(slice.min(CANCEL_POLL));
                }
                crate::boot::stop_checkpoint("while waiting for capacity")?;
            }
            other => return other,
        }
    }
}

/// How often a spawn waiting (for capacity, or for its instances' reports) checks whether its
/// client went away.
const CANCEL_POLL: Duration = Duration::from_millis(50);

/// Waits for instance `id`'s first report on `rx`: `Err` once this request's client went away
/// (its caller stops what it started), else the report (a thread that ended without one is an
/// error too).
fn report_or_cancel(id: &str, rx: &mpsc::Receiver<Result<Instance>>) -> Result<Result<Instance>> {
    loop {
        if crate::boot::cancelled() {
            return Err(crate::boot::stopped("the spawn: its client went away"));
        }
        match rx.recv_timeout(CANCEL_POLL) {
            Ok(r) => return Ok(r),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Ok(Err(PropelError::Internal(format!(
                    "{id}: its thread ended without a report"
                ))));
            }
        }
    }
}

impl Backend for Supervisor {
    fn health(&self) -> Health {
        self.inner.health()
    }

    fn put_blob(&self, sha256: Sha256Hex, body: &mut dyn Read) -> Result<BlobCreated> {
        let store = &self.inner.cfg.store;
        let _l = store.lock_shared()?;
        use crate::assets::download::{Check, VerifyError};
        let want = Check {
            sha256: Some(sha256),
            ..Check::default()
        };
        let (sha, bytes) = store.ingest(body, &want).map_err(|e| match e {
            VerifyError::Mismatch(m) => PropelError::InvalidArgument(format!("blob: {m}")),
            VerifyError::Read(e) => {
                PropelError::InvalidArgument(format!("blob: the request body failed: {e}"))
            }
            VerifyError::Local(e) => e,
        })?;
        Ok(BlobCreated {
            sha256: sha.to_string(),
            bytes,
        })
    }

    fn open_blob(&self, sha256: &Sha256Hex) -> Result<OpenBlob> {
        let store = &self.inner.cfg.store;
        // Under the store: a prune either removed it before (`404`) or runs after its grace
        // was renewed. Once open it is read whole whatever removes it.
        let _l = store.lock_shared()?;
        let (f, bytes) = store.open_blob(sha256)?;
        store.renew_blob(sha256);
        Ok(OpenBlob {
            bytes,
            data: Box::new(f),
        })
    }

    fn resolve_plugins(&self, req: &ResolvePluginsRequest) -> Result<ResolvePluginsResponse> {
        let list = crate::resolve::plugins::PluginList::parse(req)?;
        let cfg = &self.inner.cfg;
        self.inner.refuse_if_shut()?;
        // No prune takes a jar between its download and the answer.
        let _l = cfg.store.lock_shared()?;
        let http = crate::assets::download::Http::new(cfg.transport.clone());
        crate::resolve::Resolver {
            http: &http,
            store: &cfg.store,
            endpoints: crate::resolve::Endpoints::default(),
            backend: cfg.backend,
        }
        .plugins(&list)
    }

    fn build(
        &self,
        req: CreateSnapshotRequest,
        progress: &mut dyn FnMut(BuildPhase, String),
        cancel: Arc<AtomicBool>,
    ) -> Result<Snapshot> {
        // From the request's arrival: both of its VMs' admissions wait at most until then.
        let admission = BuildAdmission {
            gate: self.inner.gate.clone(),
            deadline: deadline(req.wait_capacity_ms),
        };
        let inner = &self.inner;
        let origin = req.origin.as_deref();
        let recipe = convert::recipe(&req.recipe, origin)?;
        // A sandbox's control server is TCP on its own netns, and every slot port reaches the
        // guest: an extra port 52 would forward host users to it.
        if crate::gvisor::exposes_control(recipe.network.ports.iter().copied()) {
            inner.refuse_control_port()?;
        }
        let lock = convert::lock(req.lock.as_ref())?;
        let inputs = req.inputs.clone().unwrap_or_default();
        let opts = crate::build::BuildOptions {
            name: req.name.clone(),
            store: req.store,
            force: req.force,
            locked: req.locked,
            max_age_s: req.max_age_s,
            fail_on_log: req.fail_on_log.clone(),
        };
        let http = crate::assets::download::Http::new(inner.cfg.transport.clone());
        let hv = inner.hypervisor();
        let env = EvictingHot(inner);
        let b = inner.builder(&http, &hv, &env, Some(&admission));
        let built = inner.as_snapshot_build(cancel, || {
            b.build(
                crate::build::BuildInput {
                    recipe: &recipe,
                    // Local inputs come only as uploaded blobs.
                    dir: Path::new("/nonexistent"),
                    origin,
                    lock: lock.as_ref(),
                    inputs: Some(&inputs),
                },
                &opts,
                progress,
            )
        });
        let built =
            built.map_err(|e| noting_assets(inner.cfg.assets_note.as_deref(), hv.noted.explain(e)))?;
        let mut s = inner.disk.shown(convert::snapshot(
            &inner.cfg.store,
            &built.manifest,
            &inner.cfg.host,
            jiff::Timestamp::now(),
        ));
        s.cached = built.cached;
        s.lock = serde_json::to_value(&built.lock).ok();
        s.lock_changed = built.lock_changed || req.lock.is_none();
        Ok(s)
    }

    fn list_snapshots(&self, bases: bool) -> Result<Vec<Snapshot>> {
        let c = &self.inner.cfg;
        let v = convert::list(&c.store, &c.host, jiff::Timestamp::now(), bases)?;
        Ok(v.into_iter().map(|s| self.inner.disk.shown(s)).collect())
    }

    fn get_snapshot(&self, arg: &str) -> Result<Snapshot> {
        let c = &self.inner.cfg;
        let now = jiff::Timestamp::now();
        let m = snapshots::find(&c.store, arg, Some(&c.host), now)?;
        Ok(self
            .inner
            .disk
            .shown(convert::snapshot(&c.store, &m, &c.host, now)))
    }

    fn delete_snapshot(&self, arg: &str, force: bool) -> Result<PruneResponse> {
        let inner = &self.inner;
        let c = &inner.cfg;
        let (id, _) = snapshots::find_any(&c.store, arg, Some(&c.host), jiff::Timestamp::now())?;
        // An asleep instance wakes from it: `--force` leaves it `stopped` (its wake cold-boots).
        let asleep = || -> Vec<String> {
            guard(&inner.table)
                .sleeping
                .values()
                .filter(|r| r.instance.snapshot == id && r.instance.state == InstanceState::Asleep)
                .map(|r| r.instance.id.clone())
                .collect()
        };
        let refuse = |dependents: Vec<String>| PropelError::InUse {
            kind: "snapshot".into(),
            id: id.clone(),
            dependents,
        };
        let first = asleep();
        if !first.is_empty() && !force {
            return Err(refuse(first));
        }
        if force {
            // Forced: a world that can't be saved is stopped with what its volume holds.
            for victim in instance::force_victims(&inner.listed(), &id) {
                inner.end_instance(&victim, true)?;
            }
        }
        inner.yield_prewarm(None);
        inner.disk.cancel(&id);
        let pushing = c.remote.as_ref().is_some_and(|r| r.cancel_push(&id));
        let r = inner.lock_alone().and_then(|_l| {
            // Demoted only once the store is held, so a busy store leaves them asleep; looked up
            // again, so a hibernate that committed meanwhile is refused or demoted too.
            let now = asleep();
            if !now.is_empty() && !force {
                return Err(refuse(now));
            }
            for sleeper in &now {
                let mut t = guard(&inner.table);
                if let Some(r) = t.sleeping.get_mut(sleeper) {
                    r.instance.state = InstanceState::Stopped;
                    let r = r.clone();
                    drop(t);
                    let _ = instance::persist(&c.store, &r);
                }
            }
            snapshots::rm(&c.store, &id, Some(&c.host), &inner.hot_env())
        });
        match r {
            Ok((removed, freed)) => {
                inner.gate.released();
                inner.disk.retry_failed();
                Ok(PruneResponse {
                    removed: vec![removed],
                    freed_bytes: freed,
                })
            }
            Err(e) => {
                // Refused: its disk tier and its push carry on.
                if let Ok(m) = snapshots::load(&c.store, &id) {
                    if snapshots::disk_pending(&m) {
                        inner.disk.start(&id);
                    }
                    if let Some(r) = c.remote.as_ref().filter(|_| pushing) {
                        r.push_later(&id);
                    }
                }
                Err(e)
            }
        }
    }

    fn prune(&self, req: &PruneRequest) -> Result<Value> {
        let inner = &self.inner;
        let c = &inner.cfg;
        // A request it would refuse never stops the disk tiers being written.
        snapshots::check_prune(req)?;
        if req.remote {
            inner.require(features::SNAPSHOTS_REMOTE, "a remote tier")?;
            return inner.prune_remote(req);
        }
        inner.yield_prewarm(None);
        // Before the disk tiers: a base is made of one.
        inner.bases.give_way();
        inner.disk.cancel_all();
        // Background pushes read what the prune may remove: stopped for it, and started again
        // for whatever it kept.
        let pushes = c.remote.as_ref().map(|r| r.cancel_pushes()).unwrap_or_default();
        let r = inner.lock_alone().and_then(|_l| {
            snapshots::prune(
                &c.store,
                req,
                Some(&c.host),
                jiff::Timestamp::now(),
                inner.disk_is_short(),
                &inner.hot_env(),
            )
        });
        inner.disk.resume();
        if let Some(remote) = &c.remote {
            for id in pushes {
                if snapshots::load(&c.store, &id).is_ok() {
                    remote.push_later(&id);
                }
            }
        }
        inner.gate.released();
        serde_json::to_value(r?).map_err(PropelError::internal)
    }

    fn push_snapshot(&self, arg: &str, req: PushRequest) -> Result<Snapshot> {
        self.inner.require(features::SNAPSHOTS_REMOTE, "a remote tier")?;
        self.inner.push_snapshot(arg, req)
    }

    fn pull_snapshot(&self, req: PullRequest) -> Result<(Snapshot, bool)> {
        self.inner.require(features::SNAPSHOTS_REMOTE, "a remote tier")?;
        self.inner.pull_snapshot(req)
    }

    fn warm(&self, arg: &str) -> Result<Value> {
        let inner = &self.inner;
        let c = &inner.cfg;
        // First: the pre-warm holds the store (shared), and this lock is never waited for.
        inner.yield_prewarm(None);
        let _l = inner.lock_alone()?;
        let mut m = snapshots::find(&c.store, arg, Some(&c.host), jiff::Timestamp::now())?;
        let r = (c.backing).first_or(c.backing.mode, &mut |on| {
            snapshots::warm(
                &c.store,
                &mut m,
                &crate::backing::hot_kind(on),
                &inner.hot_env(),
                snapshots::Verify::Full,
                &AtomicBool::new(false),
            )
        })?;
        if let Some(why) = &r.instead {
            crate::logln!(
                "propel-engine serve: warm {}: it is in 4 KiB pages ({}): {why}",
                m.id,
                r.on
            );
        }
        let r = snapshots::WarmReport {
            hot_reason: r.instead,
            ..r.it
        };
        // Wanted again, whoever gave it up before or meanwhile.
        guard(&inner.unwanted).remove(&m.id);
        serde_json::to_value(r).map_err(PropelError::internal)
    }

    fn cool(&self, arg: &str) -> Result<CoolResponse> {
        let inner = &self.inner;
        let store = &inner.cfg.store;
        let m = snapshots::find(store, arg, Some(&inner.cfg.host), jiff::Timestamp::now())?;
        let used = snapshots::last_used(store, &m);
        let hot = if snapshots::hot_state(&m) != snapshots::HotState::Present {
            CooledHot::Gone
        } else if inner.keeps_all() {
            CooledHot::Stays
        } else {
            // Waits for nobody: the keeper looks again.
            snapshots::cool(store, &m, || {
                let Ok(_tending) = inner.tending.try_lock() else {
                    return false;
                };
                let Ok(_store) = store.try_lock_shared() else {
                    return false;
                };
                snapshots::evict_idle(store, &m.id, Why::Unwanted, &inner.lingering_env()).is_some()
            })
        };
        match hot {
            CooledHot::Gone => inner.gate.released(),
            CooledHot::Leaving => {
                guard(&inner.unwanted).insert(m.id.clone(), used);
            }
            CooledHot::Stays => {}
        }
        Ok(CoolResponse { id: m.id, hot })
    }

    fn spawn(&self, req: CreateInstanceRequest) -> Result<Vec<Instance>> {
        let inner = &self.inner;
        inner.refuse_if_shut()?;
        if req.volume.is_some() {
            inner.require(features::VOLUMES, "a durable volume")?;
        }
        if req.clock_offset_ms != 0 {
            inner.require(
                features::INSTANCES_CLOCK_OFFSET,
                "--clock-offset (a sandbox's clock is the host's)",
            )?;
        }
        if req.clock_from == ClockFrom::Snapshot {
            inner.require(
                features::INSTANCES_CLOCK_FROM,
                "--clock-from snapshot (a sandbox's clock is the host's)",
            )?;
        }
        if req.volume.is_some() {
            return inner.spawn_volume(req);
        }
        if req.wake.is_some() {
            return Err(PropelError::InvalidArgument(
                "wake (wake on join) needs a volume: an instance without one never sleeps".into(),
            ));
        }
        if req.snapshot.is_empty() {
            return Err(PropelError::InvalidArgument("spawn needs a snapshot".into()));
        }
        let k = Knobs {
            clock_offset_ms: req.clock_offset_ms,
            clock_from: req.clock_from,
            inject_entropy: req.inject_entropy,
            wait_ready: req.wait == WaitMode::Ready,
            timeout_ms: req.timeout_ms,
            started_mono_ns: instance::mono_ns(),
            deadline: deadline(req.wait_capacity_ms),
        };
        instance::check_spawn(&req)?;
        let names: Vec<Option<String>> = (0..req.count)
            .map(|i| instance::instance_name(req.name.as_deref(), i, req.count))
            .collect();
        // Names first: a conflict fails before anything is restored.
        let taken: Vec<Listed> = inner
            .listed()
            .into_iter()
            .filter(|l| l.holds_name() && names.iter().flatten().any(|n| l.name() == Some(n.as_str())))
            .collect();
        if let Some(l) = taken.first()
            && !req.replace
        {
            return Err(PropelError::NameConflict {
                name: l.name().unwrap_or_default().to_owned(),
            });
        }
        // Volume-backed holders save their worlds before the plan takes its locks (a failed
        // save refuses the replace); ending them after it saves again, quickly.
        let ids: Vec<String> = taken.iter().map(|l| l.id.clone()).collect();
        inner.save_worlds(&ids)?;
        let was = taken.iter().filter(|l| l.live).filter_map(|l| l.record.as_ref());
        let was: Vec<On> = was.map(|r| On::of(&r.instance)).collect();
        let whose = match was.iter().find(|on| on.reason.is_some()) {
            Some(on) => Whose::InPlaceOf(req.count, on),
            None => Whose::New(req.count),
        };
        let mut plan = inner.plan(&req.snapshot, req.rebuild_stale, k.deadline, whose)?;
        for id in &ids {
            inner.end_instance(id, false)?;
        }
        // Auto names come from the snapshot's name, so after the plan; held until the instances
        // are listed.
        let claim = (req.name.is_none() && req.auto_name)
            .then(|| inner.claim_names(plan.m.name.as_deref(), req.count));
        let names = match &claim {
            Some(c) => c.names.iter().cloned().map(Some).collect(),
            None => names,
        };
        let specs = names
            .into_iter()
            .map(|n| {
                Ok(SpawnSpec {
                    owner: req.owner.clone(),
                    metadata: req.metadata.clone(),
                    pages: inner.pages(&plan)?,
                    ..inner.spec(&plan, n, None, &k)
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let r = inner.start_all(specs, Vec::new(), &k, &mut plan);
        let older = plan.older.take();
        drop(plan);
        drop(claim);
        let mut started = r?;
        for i in &mut started {
            i.older_snapshot_reason.clone_from(&older);
        }
        Ok(started)
    }

    fn list_instances(&self, all: bool) -> Vec<Instance> {
        self.inner
            .listed()
            .into_iter()
            .filter(|l| all || l.live || l.record.as_ref().is_some_and(|r| r.instance.state.is_sleeping()))
            .filter_map(|l| l.view())
            .map(|i| self.inner.with_stats(i))
            .collect()
    }

    fn get_instance(&self, arg: &str) -> Result<Instance> {
        let l = self.inner.find(arg)?;
        let i = l.view().ok_or_else(|| not_running(&l))?;
        Ok(self.inner.with_stats(i))
    }

    fn set_wake_policy(&self, arg: &str, policy: WakePolicy) -> Result<Instance> {
        self.inner.refuse_if_shut()?;
        self.inner
            .require(features::VOLUMES, "wake on join (durable volumes)")?;
        let i = self.inner.set_wake_policy(arg, policy)?;
        Ok(self.inner.with_stats(i))
    }

    fn reset(&self, arg: &str, req: ResetRequest) -> Result<Instance> {
        let inner = &self.inner;
        inner.refuse_if_shut()?;
        let started = instance::mono_ns();
        let l = inner.find_live(arg)?;
        let r = l.record.clone().ok_or_else(|| not_running(&l))?;
        if let Some(v) = &r.instance.volume {
            return Err(crate::volume::reset_refused(
                &l.id,
                r.instance.volume_name.as_deref().unwrap_or(v),
            ));
        }
        let slot = r
            .instance
            .slot
            .and_then(|s| u16::try_from(s).ok())
            .ok_or_else(|| not_running(&l))?;
        // The store (the plan's hold of it is then at once), waited for before the deadline
        // starts: the players' handoff gets all of it.
        let _store = inner.cfg.store.lock_shared()?;
        let within = || Some(Instant::now() + Duration::from_millis(req.timeout_ms.max(1)));
        let mut k = Knobs {
            clock_offset_ms: r.clock_offset_ms,
            clock_from: r.clock_from,
            inject_entropy: r.inject_entropy,
            wait_ready: true,
            timeout_ms: req.timeout_ms,
            started_mono_ns: started,
            deadline: within(),
        };
        // Until when room is waited for.
        let room_by = req.wait_capacity_ms.map_or(k.deadline, deadline);
        // No pre-check: the old instance's reservation goes to its successor, which is on what that one is.
        let was = On::of(&r.instance);
        let own = &r.instance.snapshot;
        let mut plan = inner
            .plan(
                req.snapshot.as_deref().unwrap_or(own),
                false,
                room_by,
                Whose::Held(&was),
            )
            .map_err(|e| e.noting("the old server runs on"))?;
        let other = plan.m.id != *own;
        // Its players are sent by the old server, which may be another software than the new one.
        let verb = match other {
            true => handoff::transfer_verb(&snapshots::load(&inner.cfg.store, own)?.guest.server.kind),
            false => handoff::transfer_verb(&plan.m.guest.server.kind),
        };
        let mut spec = inner.spec(&plan, r.instance.name.clone(), Some(slot), &k);
        spec.owner.clone_from(&r.instance.owner);
        spec.pages = inner.pages(&plan)?;
        let mut held = None;
        if other {
            held = Some(inner.hold_for_other(&mut spec, &l.id, was.backing, room_by)?);
        }
        if other || req.wait_capacity_ms.is_some() {
            // Room may have been waited for. The players' handoff and the start get their time all the same.
            k.deadline = within();
        }
        // Its metadata frozen for the successor before the gate is taken: a push in flight to
        // this guest is waited for here, never while every other spawn queues behind the
        // turn. A PUT from now on is refused (`in_use`) rather than lost.
        let (metadata, version) = inner
            .freeze_mds(&l.id)
            .unwrap_or((r.metadata.clone(), r.metadata_version));
        let thaw = |e: PropelError| {
            inner.thaw_mds(&l.id);
            e
        };
        // The old instance's slot goes to its successor alone, admitted ahead of every queued
        // spawn.
        let asked = Instant::now();
        let turn = inner.gate.turn(k.deadline, Order::WithRoom).map_err(thaw)?;
        spec.queued_ms = Some(spec.queued_ms.unwrap_or_default() + crate::boot::ms(asked.elapsed()));
        // Refused if the old instance no longer holds the slot (it died, and a spawn took it).
        let reserved = inner.pool.reserve(slot, &spec.id, &l.id).map_err(thaw)?;
        if other {
            (inner.pool.prepare(&reserved, &spec.ports, spec.egress)).map_err(thaw)?;
        }
        // The last look at whether anybody still waits for it: from here on players are away from the old server,
        // or it is gone, and only a new one helps.
        crate::boot::stop_checkpoint("before the old server's players were told to move").map_err(thaw)?;
        // Players connected: transfer them, and hold their reconnects for the new instance until
        // the reset's deadline. No lock is held meanwhile (vsock round trips, then the drain).
        let uds = l.dir.join(crate::fc::config::VSOCK_UDS);
        // A proxy has no `transfer` to send: a plain reset, its players kicked with the old VM.
        let handoff::Drain {
            handoff,
            mut cuts,
            sent,
        } = handoff::drain(
            &reserved.gate,
            verb,
            |lines| send_transfers(&l.id, &uds, lines),
            handoff::DRAIN_TIMEOUT,
            k.deadline.unwrap_or_else(Instant::now),
        );
        spec.metadata = metadata;
        spec.metadata_version = spec.metadata_version.max(version + 1);
        // Its network group's member is the successor from now on, whose links go up once it is ready.
        inner.groups.rename(&l.id, &spec.id);
        let held = held.or_else(|| inner.hold_for_successor(&spec));
        let _replacing = inner.replacing(&l);
        inner.kill_id(&l.id);
        inner.hand_over_ram(was.backing, spec.memory_backing);
        // A failure from here drops `handoff` (and, in the instance's thread, `reserved`), which
        // idles the gate if it is still handed off: no held client hangs, and none is spliced
        // into another instance.
        let succ = spec.id.clone();
        let (_, rx) = inner
            .launch(spec, Some(turn), Some(reserved), held, k.deadline, Some(&l.id))
            .inspect_err(|_| {
                // Never started, and its predecessor is gone: neither is a member any more.
                inner.groups.forget(&succ);
            })?;
        // Its thread pins the tier again under the turn it holds.
        plan.unpin();
        let mut i = rx.recv().unwrap_or_else(|_| {
            Err(PropelError::Internal(
                "the reset's thread ended without a report".into(),
            ))
        });
        let (older, server) = (plan.older.take(), plan.m.guest.server.clone());
        drop(plan);
        if let (Ok(inst), Some(h)) = (&mut i, handoff) {
            let mut d = h.done();
            if other {
                let refused = strangers(inst, &sent).min(d.transferred);
                d.transferred -= refused;
                cuts.add(refused as usize, handoff::another_version(&server));
            }
            crate::logln!(
                "propel-engine serve: reset {} → {}: {} player(s) transferred, drained in {:.1} ms, ready {:.1} ms after the request",
                l.id,
                inst.id,
                d.transferred,
                d.drain_ms,
                inst.timings_ms.api_to_ready.unwrap_or_default()
            );
            inst.transferred = Some(d.transferred);
            inst.timings_ms.drain = Some(d.drain_ms);
        }
        let cut_off = cuts.said();
        if let Some(c) = &cut_off {
            crate::logln!(
                "propel-engine serve: reset {}: {} player(s) cut off: {}",
                l.id,
                c.players,
                c.why
            );
        }
        if let Ok(inst) = &mut i {
            inst.cut_off = cut_off;
            inst.older_snapshot_reason = older;
        }
        i
    }

    fn checkpoint(&self, arg: &str, req: CheckpointRequest) -> Result<CheckpointResponse> {
        self.inner.require(
            features::INSTANCES_CHECKPOINT,
            "snap (a checkpoint of a live instance)",
        )?;
        self.inner.checkpoint(arg, req)
    }

    fn set_metadata(&self, arg: &str, metadata: Value) -> Result<MetadataVersion> {
        let inner = &self.inner;
        inner.refuse_if_shut()?;
        instance::check_metadata(&metadata)?;
        let l = inner.find(arg)?;
        let no_vm = |state: InstanceState| PropelError::InUse {
            kind: "instance".into(),
            id: l.id.clone(),
            dependents: vec![format!(
                "it is {state}: metadata reaches a ready instance's guest only{}",
                if state.is_sleeping() {
                    " (wake it first)"
                } else {
                    ""
                }
            )],
        };
        let rec = guard(&inner.table)
            .live
            .get(&l.id)
            .map(|x| x.recorder.clone())
            .filter(|_| l.live)
            .ok_or_else(|| no_vm(l.state()))?;
        // Under the `mds` lock, briefly: one push per instance at a time (versions go out in
        // order), none to a frozen or non-ready one. The push itself runs without it.
        let r = {
            let quiet = inner.mds.quiet(&l.id);
            if guard(&inner.table).live.get(&l.id).is_some_and(|x| x.mds_frozen) {
                return Err(PropelError::InUse {
                    kind: "instance".into(),
                    id: l.id.clone(),
                    dependents: vec![
                        "a reset or checkpoint is replacing it: set the metadata on its successor".into(),
                    ],
                });
            }
            let r = rec.get();
            if r.instance.state != InstanceState::Ready {
                return Err(no_vm(r.instance.state));
            }
            (r, quiet.begin())
        };
        // Whatever happens below, dropping `_running` ends the push and wakes its waiters.
        let (r, _running) = r;
        let version = r.metadata_version + 1;
        let pushed = crate::vsock::mds_set(
            &l.dir.join(crate::fc::config::VSOCK_UDS),
            version,
            r.mds_instance(),
            metadata.clone(),
            CONTROL_TIMEOUT,
            || Ok(()),
        );
        // The guest may have taken it with only the answer lost: the version is used up either
        // way, so no later push serves other metadata under it.
        match pushed {
            Ok(_) => rec.set_mds(Some(metadata), version),
            Err(e) => {
                rec.set_mds(r.metadata, version);
                return Err(e);
            }
        }
        if r.instance.volume.is_some()
            && let Ok(Listed { record: Some(r), .. }) = inner.find(&l.id)
        {
            inner.persist(&r);
        }
        Ok(MetadataVersion { version })
    }

    fn load_plugins(&self, arg: &str, req: LoadPluginsRequest) -> Result<LoadPluginsResponse> {
        self.inner.load_plugins(arg, &req)
    }

    fn exec(&self, arg: &str, kind: ExecKind) -> Result<Value> {
        let l = self.inner.find_live(arg)?;
        let uds = l.dir.join(crate::fc::config::VSOCK_UDS);
        match kind {
            ExecKind::Console {
                line,
                expect,
                idle_ms,
                timeout_ms,
            } => {
                let expect = expect
                    .as_deref()
                    .map(regex::Regex::new)
                    .transpose()
                    .map_err(|e| PropelError::InvalidArgument(format!("expect: {e}")))?;
                let r = crate::vsock::console_exec(
                    &uds,
                    &line,
                    expect.as_ref(),
                    Duration::from_millis(idle_ms),
                    Duration::from_millis(timeout_ms),
                )?;
                serde_json::to_value(r).map_err(PropelError::internal)
            }
            ExecKind::Shell { argv, timeout_ms } => {
                let r = crate::vsock::shell_exec(&uds, &argv, Duration::from_millis(timeout_ms))?;
                serde_json::to_value(r).map_err(PropelError::internal)
            }
        }
    }

    fn logs(
        &self,
        arg: &str,
        from: Option<u64>,
        follow: bool,
        sink: &mut dyn FnMut(LogEvent) -> bool,
        wanted: &dyn Fn() -> bool,
    ) -> Result<()> {
        let inner = &self.inner;
        let l = inner.find_live(arg)?;
        let id = l.id.clone();
        let mut from =
            from.unwrap_or_else(|| l.record.as_ref().and_then(|r| r.instance.log_offset).unwrap_or(0));
        let (mut c, _) =
            crate::vsock::Control::connect(&l.dir.join(crate::fc::config::VSOCK_UDS), CONTROL_TIMEOUT)?;
        if follow {
            let alive = || wanted() && guard(&inner.table).live.contains_key(&id);
            c.follow(
                from,
                || alive().then_some(Duration::from_millis(250)),
                |line, next| {
                    sink(LogEvent {
                        offset: line.offset,
                        next,
                        text: line.text,
                    })
                },
            )?;
            return Ok(());
        }
        loop {
            let r = c.logs(from, propel_proto::control::LOGS_MAX_BYTES, CONTROL_TIMEOUT)?;
            let n = r.lines.len();
            let nexts: Vec<u64> = r
                .lines
                .iter()
                .skip(1)
                .map(|l| l.offset)
                .chain(std::iter::once(r.next))
                .collect();
            for (line, next) in r.lines.into_iter().zip(nexts) {
                if !sink(LogEvent {
                    offset: line.offset,
                    next,
                    text: line.text,
                }) {
                    return Ok(());
                }
            }
            if n == 0 || r.next <= from {
                return Ok(());
            }
            from = r.next;
        }
    }

    fn kill(&self, arg: &str, ignore_missing: bool, force: bool) -> Result<DeleteInstanceResponse> {
        let inner = &self.inner;
        let found = guard(&inner.table).tombstone(inner.run(), arg);
        let l = match found {
            Ok(l) => l,
            Err(PropelError::NotFound { .. }) if ignore_missing => {
                return Ok(DeleteInstanceResponse {
                    id: arg.to_owned(),
                    state: InstanceState::Gone,
                });
            }
            Err(e) => return Err(e),
        };
        // A volume-backed instance's world is saved first (a failed save refuses the kill unless
        // forced, and the instance lives on); its volume stays either way.
        if let Err(e) = inner.end_instance(&l.id, force) {
            guard(&inner.table).untombstone(&l.id);
            return Err(e);
        }
        Ok(DeleteInstanceResponse {
            id: l.id,
            state: InstanceState::Gone,
        })
    }

    fn hibernate(
        &self,
        arg: &str,
        req: HibernateRequest,
        progress: &mut dyn FnMut(HibernatePhase, Option<String>),
    ) -> Result<Instance> {
        self.inner
            .require(features::VOLUMES, "hibernate (durable volumes)")?;
        self.inner.hibernate(arg, req, progress)
    }

    fn wake(&self, arg: &str, req: WakeRequest) -> Result<Instance> {
        self.inner.require(features::VOLUMES, "wake (durable volumes)")?;
        self.inner.refuse_if_shut()?;
        let i = self.inner.wake(arg, req)?;
        Ok(self.inner.with_stats(i))
    }

    fn create_volume(&self, req: CreateVolumeRequest) -> Result<Volume> {
        self.inner.require(features::VOLUMES, "a durable volume")?;
        self.inner.create_volume(req)
    }

    fn list_volumes(&self) -> Result<Vec<Volume>> {
        Ok(self.inner.list_volumes())
    }

    fn get_volume(&self, arg: &str) -> Result<Volume> {
        self.inner.get_volume(arg)
    }

    fn delete_volume(&self, arg: &str, force: bool) -> Result<DeleteVolumeResponse> {
        self.inner.delete_volume(arg, force)
    }

    fn create_network(&self, req: CreateNetworkRequest) -> Result<Network> {
        let inner = &self.inner;
        inner.refuse_if_shut()?;
        inner.groups.create(&req, &|arg| {
            // Running, or volume-backed and asleep (its wake attaches it).
            let l = inner.find(arg)?;
            let sleeping = l.record.as_ref().is_some_and(|r| r.instance.state.is_sleeping());
            if l.live || sleeping {
                Ok(l.id)
            } else {
                Err(not_running(&l))
            }
        })
    }

    fn list_networks(&self) -> Result<Vec<Network>> {
        Ok(self.inner.groups.list())
    }

    fn get_network(&self, arg: &str) -> Result<Network> {
        self.inner.groups.get(arg)
    }

    fn delete_network(&self, arg: &str) -> Result<Network> {
        self.inner.groups.delete(arg)
    }

    /// Instances asleep — wake-on-join gateways included — are not work: an idle-exit daemon
    /// may stop with them, and its next start re-binds their gateways. A wake or a hibernate in flight has a VM thread,
    /// so it is `live` and holds the daemon up; a wake on join counts from its login on. A
    /// network is held in memory alone, so while one exists the daemon stays up (an exit would
    /// forget it, and a woken backend would come back unreachable from its proxies).
    fn busy(&self) -> bool {
        self.inner.busy()
    }

    fn shutdown(&self) {
        self.shut_down(&request_stop, &|| {
            let cgroup = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
            ending::why(&crate::setup::RealRunner, &cgroup)
        });
    }
}

impl Supervisor {
    /// `stop_all` ends whatever this process still runs, and `why` says what the daemon stops for.
    fn shut_down(&self, stop_all: &dyn Fn(), why: &dyn Fn() -> ending::Why) {
        let inner = &self.inner;
        inner.shut.store(true, Ordering::SeqCst);
        inner.gate.close();
        inner.pool.close();
        inner.keeper_stop.stop();
        // Each volume-backed instance saves its world, then stops at once (in parallel, each
        // bounded); every other instance stops now, with nothing to save. The global stop comes
        // only after the saves: every held VM ends on it, which would cut a save off.
        let durable: Vec<String> = {
            let t = guard(&inner.table);
            for l in t.live.values().filter(|l| l.durable.is_none()) {
                bell::raise(&l.stop);
            }
            t.live
                .iter()
                .filter(|(_, l)| l.durable.is_some())
                .map(|(id, _)| id.clone())
                .collect()
        };
        std::thread::scope(|s| {
            for id in &durable {
                s.spawn(move || {
                    if let Err(e) = inner.flush_before_kill(id) {
                        crate::logln!("propel-engine serve: stopping unsaved: {e}");
                    }
                    if let Some(l) = guard(&inner.table).live.get(id) {
                        bell::raise(&l.stop);
                    }
                });
            }
        });
        stop_all();
        for c in guard(&inner.builds).values() {
            c.store(true, Ordering::SeqCst);
        }
        inner.yield_prewarm(None);
        inner.bases.close();
        // The world saves above came first: the copies go on behind them, as they do beside servers.
        // Asked for now: what comes in between takes some of the time that systemd gives.
        let for_copies = inner.time_for_copies(why);
        let kept: Vec<String> = if for_copies.is_zero() {
            Vec::new()
        } else {
            inner.only_in_ram().into_iter().map(|m| m.id).collect()
        };
        inner.disk.cancel_all_but(&kept);
        let threads: Vec<JoinHandle<()>> = {
            let mut t = guard(&inner.table);
            t.live
                .values_mut()
                .filter_map(|l| {
                    bell::raise(&l.stop);
                    l.thread.take()
                })
                .collect()
        };
        for h in threads {
            let _ = h.join();
        }
        let deadline = Instant::now() + BUILD_STOP_WAIT;
        let mut b = guard(&inner.builds);
        while !b.is_empty() && Instant::now() < deadline {
            b = inner
                .builds_done
                .wait_timeout(b, Duration::from_millis(100))
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        drop(b);
        // Its VM has ended, so only something odd keeps it. That goes with the process.
        if let Some(h) = guard(&inner.base_maker).take() {
            while !h.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            if h.is_finished() {
                let _ = h.join();
            }
        }
        // Every instance is gone: nothing here depends on a remote lease any more.
        if let Some(r) = &inner.cfg.remote {
            r.shutdown();
        }
        inner.pool.teardown();
        inner.groups.clear();
        if inner.cfg.gvisor.is_some() {
            crate::gvisor::host::sweep(&inner.cfg.store.instances());
            let _ = crate::gvisor::host::guard_control(&inner.cfg.net.cidr(), false);
        }
        // Joined only now: what it may be in the middle of must not delay the saves above.
        if let Some(h) = guard(&inner.keeper).take() {
            let _ = h.join();
        }
        inner.finish_checkpoints(for_copies);
        inner.drop_hot_tiers();
        release_pool(inner.run(), 0);
        #[cfg(target_os = "linux")]
        crate::thp::tidying::goes_on();
        crate::logln!("propel-engine serve: stopped");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// systemd kills the whole unit at `TimeoutStopSec`: a stop must be able to finish every
    /// world's save (the flush's budget, then its control call's), let the builds go and tear
    /// down, with room to spare, or a slow save is cut off mid-write.
    #[test]
    fn the_service_stop_timeout_outlasts_a_full_shutdown() {
        // The flush's connect, then its call (its budget plus the control timeout).
        let worst = CONTROL_TIMEOUT
            + durable::KILL_FLUSH
            + CONTROL_TIMEOUT
            + 2 * Duration::from_secs(ending::ASK)
            + BUILD_STOP_WAIT;
        let margin = Duration::from_secs(30);
        assert!(
            worst + margin <= Duration::from_secs(crate::setup::STOP_TIMEOUT_SECS),
            "{worst:?} + {margin:?} > TimeoutStopSec={}",
            crate::setup::STOP_TIMEOUT_SECS
        );
    }

    #[test]
    fn a_failed_start_says_that_the_runtime_assets_dont_fit_unless_the_reason_is_known() {
        let failed = |why: &str| PropelError::BootFailed {
            message: why.into(),
            log_tail: vec!["paper: x".into()],
        };
        let said = |e| noting_assets(Some("old files"), e);
        assert_eq!(noting_assets(None, failed("exited 1")), failed("exited 1"));
        assert_eq!(said(failed("exited 1")), failed("exited 1 (old files)"));
        for known in [
            failed("it has 512 MiB; set a larger `memory_mib` under [vm] in propel.toml"),
            failed(crate::oom::ENDED),
            PropelError::Internal("of something else".into()),
        ] {
            assert_eq!(said(known.clone()), known);
        }
    }

    /// Runs no command. With a flag, each one passes for run, and sets it.
    #[cfg(target_os = "linux")]
    #[derive(Default)]
    struct Nothing(Mutex<Option<Arc<AtomicBool>>>);

    #[cfg(target_os = "linux")]
    impl crate::setup::Runner for Nothing {
        fn run(&self, argv: &[&str]) -> Result<()> {
            let flag = self.0.lock().unwrap();
            let flag = flag
                .as_ref()
                .ok_or_else(|| PropelError::Internal(format!("{argv:?}: not run")))?;
            flag.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    /// A daemon over `store` with no room for a server, which touches nothing outside `dir`.
    #[cfg(target_os = "linux")]
    fn idle_daemon(dir: &Path, store: &Store, net: SlotNet, runner: Arc<Nothing>) -> Supervisor {
        let f = crate::manifest::tests::sample().fingerprint;
        let cfg = DaemonConfig {
            store: store.clone(),
            backend: propel_proto::api::BackendId::Firecracker,
            assets: crate::assets::tests::installed(&crate::assets::AssetStore::new(dir)),
            assets_note: None,
            gvisor: None,
            vmm: PathBuf::new(),
            host: HostFacts {
                vmm: f.vmm,
                host_kernel: f.host_kernel,
                cpu_fingerprint: f.cpu_fingerprint,
                arch: crate::manifest::Arch::X86_64,
                assets_hash: f.assets_hash,
            },
            summary: HostSummary {
                arch: "x86_64".into(),
                env: propel_proto::api::EnvClass::BareMetal,
                kernel: String::new(),
                cpu: String::new(),
                kvm: true,
            },
            backing: BackingDecision {
                mode: propel_proto::api::MemoryBacking::File4k,
                reason: String::new(),
                warnings: Vec::new(),
                fallback: None,
                way_out: None,
            },
            room: RoomPolicy::default(),
            static_hugepages: true,
            max_instances: 0,
            max_asleep: 0,
            net,
            transport: Arc::new(crate::assets::download::UreqTransport::default()),
            version: String::new(),
            build_id: String::new(),
            cgroup: false,
            uffd: false,
            huge_blocks: false,
            remote: None,
            prewarm: false,
        };
        let pool = PoolConfig {
            net: cfg.net,
            size: 0,
            max_asleep: 0,
            lock_dir: dir.join("slots"),
            netns_dir: dir.join("netns"),
            bind: Ipv4Addr::LOCALHOST,
            ports_ahead: false,
            runner: runner.clone(),
        };
        let pool = SlotPool::open(pool, Box::new(|| ())).unwrap();
        let disk = DiskJobs::new(
            store.clone(),
            super::super::disk::Placement::Threads { nice: false },
        );
        let groups = Arc::new(Groups::new(cfg.net, runner));
        let lock = store.claim(Duration::from_secs(5)).unwrap();
        let inner = Inner::new(cfg, Gate::new(), pool, disk, groups, lock);
        Supervisor {
            inner: Arc::new(inner),
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_stop_finishes_the_copies_of_checkpoints_and_a_restart_leaves_them() {
        use super::super::disk::tests::{A, Fx, checkpoint};
        let d = tempfile::tempdir().unwrap();
        for why in [ending::Why::Stop, ending::Why::Unknown, ending::Why::Restart] {
            let fx = Fx::new();
            checkpoint(&fx, fx.pending(A, 2));
            let sv = idle_daemon(d.path(), &fx.store, SlotNet::default(), Arc::default());
            // Its copy gets nowhere by itself: something restores.
            let _restoring = sv.inner.disk.restores().begin();
            sv.inner.disk.start(A);
            sv.shut_down(&|| (), &|| why);
            assert_eq!(sv.inner.disk.pending(), 0);
            let ready = snapshots::disk_ready(&fx.load(A));
            assert_eq!(ready, why != ending::Why::Restart, "{why:?}");
        }
        // Without a checkpoint nobody is asked.
        let fx = Fx::new();
        fx.pending(A, 2);
        idle_daemon(d.path(), &fx.store, SlotNet::default(), Arc::default())
            .shut_down(&|| (), &|| panic!("asked"));
        assert!(snapshots::disk_pending(&fx.load(A)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_copy_is_listed_and_tried_again_once_a_snapshot_is_removed() {
        use super::super::disk::tests::{A, B, Fx};
        let fx = Fx::new();
        let hot = fx.pending(A, 2).artifacts.mem.tiers.hot.unwrap().path;
        let aside = format!("{hot}.aside");
        std::fs::rename(&hot, &aside).unwrap();
        let d = tempfile::tempdir().unwrap();
        let sv = idle_daemon(d.path(), &fx.store, SlotNet::default(), Arc::default());
        sv.inner.disk.start(A);
        sv.inner.disk.wait();
        let state = |s: &Snapshot| s.manifest["artifacts"]["mem"]["tiers"]["disk"]["state"].clone();
        assert_eq!(state(&sv.list_snapshots(false).unwrap()[0]), "failed");
        assert_eq!(state(&sv.get_snapshot(A).unwrap()), "failed");
        assert_eq!(sv.health().disk_tiers_failed, Some(1));

        fx.pending(B, 2);
        std::fs::rename(&aside, &hot).unwrap();
        sv.delete_snapshot(B, false).unwrap();
        sv.inner.disk.wait();
        assert_eq!(state(&sv.list_snapshots(false).unwrap()[0]), "ready");
    }

    /// `dev`, a server of snapshot `A` with a player on it, in a daemon that can start none.
    #[cfg(target_os = "linux")]
    struct OneServer {
        fx: super::super::disk::tests::Fx,
        sv: Supervisor,
        id: String,
        dir: PathBuf,
        slot: crate::net::slots::Slot,
        host: Arc<Nothing>,
        guest: propel_guest_init::testkit::FakeVm,
        _player: std::net::TcpStream,
        _paper: crate::net::forward::testutil::FakePaper,
        _dir: tempfile::TempDir,
        _ports: crate::fsx::FileLock,
    }

    #[cfg(target_os = "linux")]
    impl OneServer {
        fn new() -> OneServer {
            use super::super::disk::tests::{A, Fx};
            use crate::net::forward::testutil::{FakePaper, connect_with, expect_welcome};
            let fx = Fx::new();
            fx.pending(A, 2);
            let d = tempfile::tempdir().unwrap();
            let (port_base, ports) = super::super::pool::tests::ports();
            let net = SlotNet {
                port_base,
                ..SlotNet::default()
            };
            let host = Arc::new(Nothing::default());
            let sv = idle_daemon(d.path(), &fx.store, net, host.clone());
            let id = instance::instance_id();
            let dir = instance::dir_of(sv.inner.run(), &id);
            std::fs::create_dir_all(&dir).unwrap();
            let old = instance::Reservation::Ram {
                bytes: 2 << 20,
                fc_pid: None,
            };
            crate::fsx::write_json(&dir.join("reserved.json"), &old, 0o644).unwrap();
            let guest = propel_guest_init::testkit::fake_vm(0, 0, true, "");
            std::os::unix::fs::symlink(&guest.uds, dir.join(crate::fc::config::VSOCK_UDS)).unwrap();

            // Its slot, with the game port open and Steve on it.
            sv.inner.pool.adopt(0, &id, 1).unwrap();
            let paper = FakePaper::start();
            sv.inner.pool.gate(0).unwrap().live(vec![Some(paper.addr)]);
            let slot = net.slot(0).unwrap();
            let port = slot.host_port(0);
            let login = crate::mc::handshake::wire::login(777, "localhost", port, 2, "Steve");
            let mut player = connect_with((Ipv4Addr::LOCALHOST, port).into(), &login);
            expect_welcome(&mut player);
            let it = OneServer {
                fx,
                sv,
                id,
                dir,
                slot,
                host,
                guest,
                _player: player,
                _paper: paper,
                _dir: d,
                _ports: ports,
            };
            it.runs(None);
            it
        }

        /// It runs, with `volume`.
        fn runs(&self, volume: Option<&str>) {
            let mut r = instance::testing::record(&self.id, Some("dev"), InstanceState::Ready);
            r.instance.snapshot = super::super::disk::tests::A.into();
            r.instance.slot = Some(0);
            r.instance.volume = volume.map(str::to_owned);
            let l = Live {
                recorder: Recorder::new(&self.dir, r),
                ..live(&self.dir, &self.id)
            };
            guard(&self.sv.inner.table).live.insert(self.id.clone(), l);
        }

        /// Snapshot `B`, which this host can start, with `change`.
        fn other(&self, change: &dyn Fn(&mut Manifest)) {
            let mut m = self.fx.pending(super::super::disk::tests::B, 2);
            m.expires_at = jiff::Timestamp::MAX;
            for image in &m.artifacts.images {
                let file = Path::new(&image.path);
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::File::create(file).unwrap().set_len(image.bytes).unwrap();
            }
            change(&mut m);
            snapshots::write_manifest(&self.fx.store, &m).unwrap();
        }

        fn reset(&self, snapshot: &str, timeout_ms: u64, wait_capacity_ms: Option<u64>) -> PropelError {
            let req = ResetRequest {
                snapshot: Some(snapshot.into()),
                timeout_ms,
                wait_capacity_ms,
            };
            self.sv.reset("dev", req).unwrap_err()
        }

        /// A reset that is refused, and leaves the server as it is.
        fn refused(&self, snapshot: &str, timeout_ms: u64, wait_capacity_ms: Option<u64>) -> PropelError {
            let e = self.reset(snapshot, timeout_ms, wait_capacity_ms);
            let i = self.sv.get_instance("dev").unwrap();
            let own = super::super::disk::tests::A;
            assert_eq!((i.id.as_str(), i.snapshot.as_str()), (&*self.id, own), "{e}");
            // Its metadata can be changed, nobody's room is held beside it, and its player wasn't told anything.
            assert!(!guard(&self.sv.inner.table).live[&self.id].mds_frozen, "{e}");
            let dirs = std::fs::read_dir(self.dir.parent().unwrap()).unwrap();
            assert_eq!(dirs.count(), 1, "{e}");
            let gate = self.sv.inner.pool.gate(0).unwrap();
            assert!(
                matches!(gate.gate(), crate::net::forward::Gate::Live { .. }),
                "{e}"
            );
            assert_eq!(gate.players().len(), 1, "{e}");
            // Nor does the slot stay reserved, or the port open that only the other one needs.
            drop(self.sv.inner.pool.reserve(0, "ins_x", &self.id).unwrap());
            e
        }

        /// What its console was given.
        fn console(&self) -> Vec<String> {
            let (mut c, _) = crate::vsock::Control::connect(&self.guest.uds, Duration::from_secs(5)).unwrap();
            let logs = c.logs(0, 1 << 20, Duration::from_secs(5)).unwrap();
            let given = |text: &str| text.split_once("> ").map(|(_, g)| g.to_owned());
            logs.lines.iter().filter_map(|l| given(&l.text)).collect()
        }
    }

    /// Every refusal of a reset into another snapshot comes before a player is told to move.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_reset_into_a_snapshot_that_cant_start_leaves_the_server_alone() {
        use super::super::disk::tests::B;
        use propel_proto::ErrorCode as Code;
        let s = OneServer::new();
        let refused = |snapshot: &str| s.refused(snapshot, 1, None);
        assert_eq!(refused("nope").code(), Code::NotFound);
        s.other(&|m| {
            m.fingerprint.host_kernel.version = "another".into();
            m.fingerprint_hash = m.fingerprint.hash().unwrap();
        });
        let e = refused(B);
        assert_eq!(e.code(), Code::SnapshotStale, "{e}");
        // A hibernated server's own snapshot, which goes with its volume.
        s.other(&|m| m.lifecycle = crate::manifest::Lifecycle::Durable);
        refused(B);
        // More memory than there is on any host.
        s.other(&|m| {
            m.artifacts.mem.bytes = 4 << 40;
            let hot = &m.artifacts.mem.tiers.hot.as_ref().unwrap().path;
            let hot = std::fs::File::options().write(true).open(hot).unwrap();
            hot.set_len(m.artifacts.mem.bytes).unwrap();
        });
        let e = refused(B);
        assert_eq!(e.code(), Code::CapacityExhausted, "{e}");
        for said in [
            "MiB more than the old one frees; the old server runs on",
            " needs ",
        ] {
            assert!(e.to_string().contains(said), "{e}");
        }
        // Room is waited for as long as the start may take, or as long as asked.
        let took = |timeout, wait| {
            let asked = Instant::now();
            assert_eq!(s.refused(B, timeout, wait).code(), Code::CapacityExhausted);
            asked.elapsed()
        };
        let ms = Duration::from_millis;
        assert!(took(300, None) >= ms(300));
        assert!(took(1, Some(300)) >= ms(300));
        let at_once = took(60_000, Some(0));
        assert!(at_once < ms(30_000), "{at_once:?}");

        // A port that the other one needs more, and another program has.
        s.other(&|m| {
            let last = m.guest.ports.last().unwrap().clone();
            m.guest
                .ports
                .push(crate::manifest::GuestPort { guest: 8124, ..last });
        });
        let ports = s.fx.load(B).guest.ports.len() as u16;
        let last = (Ipv4Addr::LOCALHOST, s.slot.host_port(ports - 1));
        let theirs = std::net::TcpListener::bind(last).unwrap();
        let e = s.refused(B, 30_000, None);
        assert_eq!(e.code(), Code::InUse, "{e}");
        assert!(e.to_string().contains("needs it for its port 8124"), "{e}");
        drop(theirs);

        // A server with a volume, whose world the other snapshot doesn't have.
        s.runs(Some("vol_x"));
        let e = refused(B).to_string();
        assert!(e.contains("volume"), "{e}");
        assert_eq!(s.console(), [""; 0]);
    }

    /// The client of a reset may leave: until players are told to move nothing has happened, and from then on the
    /// reset is finished.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_reset_is_cancelled_until_its_players_are_told_to_move_and_then_finished() {
        use super::super::disk::tests::{A, B};
        use crate::net::forward::{self, testutil::wait_until};
        for into in [A, B] {
            let s = OneServer::new();
            // This host can start both.
            s.other(&|_| ());
            let mut own = s.fx.load(B);
            own.id = A.into();
            own.artifacts.mem.tiers.hot = s.fx.load(A).artifacts.mem.tiers.hot;
            snapshots::write_manifest(&s.fx.store, &own).unwrap();

            let gone = Arc::new(AtomicBool::new(true));
            let e = with_cancel(gone, || s.refused(into, 30_000, None));
            assert!(e.to_string().contains("cancelled"), "{e}");
            if into == B {
                // At the last moment: while the host gets ready for what the old server didn't need.
                s.other(&|m| m.guest.egress = crate::recipe::Egress::Nat);
                let gone = Arc::new(AtomicBool::new(false));
                *s.host.0.lock().unwrap() = Some(gone.clone());
                let e = with_cancel(gone, || s.refused(into, 30_000, None));
                assert!(e.to_string().contains("told to move"), "{e}");
            }
            assert_eq!(s.console(), [""; 0]);

            // Steve doesn't follow: until the drain's end there is time to leave.
            let gate = s.sv.inner.pool.gate(0).unwrap();
            let gone = Arc::new(AtomicBool::new(false));
            let e = std::thread::scope(|t| {
                t.spawn(|| {
                    wait_until(|| !matches!(gate.gate(), forward::Gate::Live { .. }));
                    gone.store(true, Ordering::SeqCst);
                });
                with_cancel(gone.clone(), || s.reset(into, 30_000, None))
            });
            // The old one is gone, and the new one's start was tried, though nothing starts here.
            assert!(!e.to_string().contains("cancelled"), "{e}");
            assert!(s.sv.get_instance(&s.id).is_err(), "{e}");
            assert_eq!(s.sv.list_instances(true)[0].name.as_deref(), Some("dev"));
        }
    }

    /// The other snapshot's server may know another command, or none.
    #[cfg(target_os = "linux")]
    #[test]
    fn players_are_sent_with_the_old_servers_command() {
        use super::super::disk::tests::B;
        let s = OneServer::new();
        s.other(&|m| m.guest.server.kind = crate::recipe::ServerType::Velocity);
        s.reset(B, 30_000, None);
        let port = s.slot.host_port(0);
        let sent = format!("minecraft:transfer localhost {port} Steve");
        crate::net::forward::testutil::wait_until(|| s.console().contains(&sent));
    }

    #[test]
    fn a_kill_finds_and_tombstones_an_instance_being_replaced_even_with_its_vm_gone() {
        let run = Path::new("/run/propel");
        let mut t = Table::default();
        let id = instance::instance_id();
        let mut r = instance::testing::record(&id, Some("srv"), InstanceState::Ready);
        r.metadata_version = 1;
        let pred = Listed {
            id: id.clone(),
            dir: instance::dir_of(run, &id),
            record: Some(r),
            live: false,
        };
        // Neither live nor exited: only a replacement in flight knows it.
        assert!(t.tombstone(run, "srv").is_err());
        t.replacing.insert(id.clone(), pred);
        // By name, then by id: found, and its successor is refused from now on.
        assert_eq!(t.tombstone(run, "srv").unwrap().id, id);
        assert_eq!(t.tombstone(run, &id).unwrap().id, id);
        assert!(t.killed.iter().any(|k| *k == id));
        // Unknown names are still not found, and tombstone nothing.
        let n = t.killed.len();
        assert!(matches!(
            t.tombstone(run, "nope"),
            Err(PropelError::NotFound { .. })
        ));
        assert_eq!(t.killed.len(), n);
        // Bounded.
        t.killed.clear();
        for _ in 0..KILLED_KEPT + 5 {
            t.tombstone(run, &id).unwrap();
        }
        assert_eq!(t.killed.len(), KILLED_KEPT);
    }

    /// The daemon's choice, from its records: a snapshot in small pages stays in them while a server runs from it, or
    /// waits to. One that follows a server is on what that was on, whoever else runs.
    #[test]
    fn what_a_start_is_tried_on_first() {
        use crate::backing::ITS_SNAPSHOT;
        use MemoryBacking::{Hugetlb2m, Uffd4k};
        let backing = BackingDecision {
            fallback: Some(Uffd4k),
            ..BackingDecision::only(Hugetlb2m, "")
        };
        let on = |backing, reason: Option<&str>| On {
            backing,
            reason: reason.map(str::to_owned),
        };
        let server = |snapshot: &str, queued, live| {
            let id = instance::instance_id();
            let mut r = instance::testing::record(&id, None, InstanceState::Ready);
            r.instance.snapshot = snapshot.to_owned();
            r.queued = queued;
            Listed {
                dir: instance::dir_of(Path::new("/run/propel"), &id),
                id,
                record: Some(r),
                live,
            }
        };
        let (small, big) = (HotKind::file(), HotKind::Hugetlbfs);
        let mut asked = Vec::new();
        let mut first = |whose: Whose<'_>, hot, all: &[Listed], fits: Result<()>| {
            first_on(&backing, whose, ("snp_A", hot), all, &mut |on, n| {
                asked.push((on, n));
                fits.clone()
            })
            .unwrap()
        };
        let (huge, its) = (on(Hugetlb2m, None), on(Uffd4k, Some(ITS_SNAPSHOT)));
        let used = [server("snp_B", false, true), server("snp_A", false, true)];
        let others = [server("snp_B", false, true), server("snp_A", false, false)];
        let waited_for = [server("snp_A", true, true)];
        for (hot, all, want) in [
            (Some(&small), &used[..], &its),
            (Some(&small), &waited_for[..], &its),
            (Some(&small), &others[..], &huge),
            (Some(&small), &[], &huge),
            (Some(&big), &used[..], &huge),
            (None, &used[..], &huge),
        ] {
            assert_eq!(first(Whose::New(1), hot, all, Ok(())), *want, "{hot:?}");
        }
        let was = on(Uffd4k, Some("in pieces"));
        assert_eq!(first(Whose::Held(&was), Some(&big), &[], Ok(())), was);
        assert_eq!(first(Whose::Held(&huge), Some(&big), &used, Ok(())), huge);
        let short = PropelError::CapacityExhausted {
            unit: "pages".into(),
            resource: "memory".into(),
            need: 2,
            available: 1,
            retry_after_s: 1,
        };
        assert_eq!(first(Whose::InPlaceOf(3, &was), Some(&big), &[], Ok(())), huge);
        assert_eq!(first(Whose::InPlaceOf(3, &was), Some(&big), &[], Err(short)), was);
        // Whose snapshot is in small pages: the old one still runs on those.
        assert_eq!(first(Whose::InPlaceOf(1, &was), Some(&small), &used, Ok(())), its);
        assert_eq!(
            asked,
            [(Hugetlb2m, 3); 2],
            "asked only for one in another's place"
        );
    }

    fn live(dir: &Path, id: &str) -> Live {
        Live {
            recorder: Recorder::new(dir, instance::testing::record(id, None, InstanceState::Ready)),
            stop: Arc::new(AtomicBool::new(false)),
            thread: None,
            durable: None,
            ckpt: None,
            mds_frozen: false,
            server: plugins::ServerUse::default(),
        }
    }

    /// A name is held by a running instance and by a volume-backed one asleep or stopped (its
    /// wake comes back under it), never by an exited one.
    #[test]
    fn who_holds_a_name() {
        let run = Path::new("/run/propel");
        let listed = |state, volume: Option<&str>, live| {
            let id = instance::instance_id();
            let mut r = instance::testing::record(&id, Some("srv"), state);
            r.instance.volume = volume.map(str::to_owned);
            Listed {
                dir: instance::dir_of(run, &id),
                id,
                record: Some(r),
                live,
            }
        };
        assert!(listed(InstanceState::Ready, None, true).holds_name());
        assert!(listed(InstanceState::Asleep, Some("vol_x"), false).holds_name());
        assert!(listed(InstanceState::Stopped, Some("vol_x"), false).holds_name());
        assert!(!listed(InstanceState::Crashed, None, false).holds_name());
        assert!(!listed(InstanceState::Crashed, Some("vol_x"), false).holds_name());
        assert!(!listed(InstanceState::Asleep, None, false).holds_name());
    }

    /// A kill that joined one VM's thread removes only that entry: a wake that listed a new one
    /// under the same id meanwhile stays (its killer finds it live again).
    #[test]
    fn a_kill_removes_only_the_live_entry_it_stopped() {
        let d = tempfile::tempdir().unwrap();
        let mut t = Table::default();
        let id = instance::instance_id();
        t.live.insert(id.clone(), live(d.path(), &id));
        let old = Arc::clone(&t.live[&id].stop);
        // Replaced by a newer entry: the old flag removes nothing.
        t.live.insert(id.clone(), live(d.path(), &id));
        assert!(t.remove_live(&id, &old).is_none());
        assert!(t.live.contains_key(&id));
        let new = Arc::clone(&t.live[&id].stop);
        assert!(t.remove_live(&id, &new).is_some());
        assert!(t.remove_live(&id, &new).is_none());
    }

    /// A refused kill takes its tombstone back (one of them), so the instance's future resets
    /// and checkpoints aren't refused as if it had been killed.
    #[test]
    fn a_refused_kill_takes_back_its_tombstone() {
        let mut t = Table::default();
        t.killed.extend(["a".to_owned(), "b".to_owned(), "a".to_owned()]);
        t.untombstone("a");
        assert_eq!(t.killed, ["a", "b"]);
        t.untombstone("nope");
        assert_eq!(t.killed, ["a", "b"]);
        t.untombstone("a");
        t.untombstone("a");
        assert_eq!(t.killed, ["b"]);
    }

    fn short<T>() -> Result<T> {
        Err(PropelError::CapacityExhausted {
            unit: "MiB".into(),
            resource: "RAM".into(),
            need: 2,
            available: 1,
            retry_after_s: 1,
        })
    }

    #[test]
    fn a_capacity_wait_ends_when_its_client_goes_away() {
        let flag = Arc::new(AtomicBool::new(false));
        let f2 = flag.clone();
        let t = Instant::now();
        let r = with_cancel(flag, || {
            retry_capacity(Some(Instant::now() + Duration::from_secs(60)), || {
                f2.store(true, Ordering::SeqCst);
                short::<()>()
            })
        });
        let e = r.unwrap_err();
        assert!(e.to_string().contains("cancelled"), "{e}");
        assert!(t.elapsed() < Duration::from_secs(1), "waited {:?}", t.elapsed());
    }

    #[test]
    fn a_capacity_wait_retries_until_it_fits_or_its_deadline_passes() {
        let mut n = 0;
        let r = retry_capacity(Some(Instant::now() + Duration::from_secs(5)), || {
            n += 1;
            if n < 2 { short() } else { Ok(n) }
        });
        assert_eq!(r.unwrap(), 2);
        // No deadline: refused at once.
        let mut calls = 0;
        let e = retry_capacity(None, || {
            calls += 1;
            short::<()>()
        });
        assert_eq!(e.unwrap_err().code(), ErrorCode::CapacityExhausted);
        assert_eq!(calls, 1);
        // Past its deadline: the last refusal.
        let t = Instant::now();
        let e = retry_capacity(Some(Instant::now() + Duration::from_millis(120)), short::<()>);
        assert_eq!(e.unwrap_err().code(), ErrorCode::CapacityExhausted);
        assert!(t.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn a_finished_build_wakes_a_spawn_queued_for_capacity() {
        let builds = Mutex::new(BTreeMap::new());
        let next_build = AtomicU64::new(0);
        let builds_done = Condvar::new();
        let gate = Gate::new();
        let holding = Arc::new(AtomicBool::new(true));
        let attempted = Arc::new(AtomicBool::new(false));

        let g = gate.clone();
        let h = holding.clone();
        let a = attempted.clone();
        let waiter = std::thread::spawn(move || {
            let turn = g.turn(Some(Instant::now() + Duration::from_secs(5)), Order::Queued)?;
            turn.admit(|| {
                a.store(true, Ordering::SeqCst);
                if h.load(Ordering::SeqCst) { short() } else { Ok(()) }
            })
        });

        let wait_started = Instant::now();
        while !attempted.load(Ordering::SeqCst) || gate.waiters() == 0 {
            assert!(wait_started.elapsed() < Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(5));
        }

        let t = Instant::now();
        let res: Result<()> = run_build(
            &builds,
            &next_build,
            &builds_done,
            &gate,
            Arc::new(AtomicBool::new(false)),
            || {
                holding.store(false, Ordering::SeqCst);
                Err(crate::boot::stopped("cancelled"))
            },
        );
        assert!(res.is_err());
        waiter.join().unwrap().unwrap();
        assert!(
            t.elapsed() < Duration::from_secs(1),
            "queued spawn waited {:?}",
            t.elapsed()
        );
    }
}
