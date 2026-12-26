//! Volume-backed instances on the daemon (spec §2.2–§2.6): spawn with a volume, `hibernate`,
//! `wake`, and the volumes API.
//!
//! A volume's instance has one thread for each VM it runs, like any instance, plus a [`Ctl`] the API
//! reaches it through: the requests waiting for it to be ready (concurrent wakes share one restore) and
//! a pending hibernate, which the thread picks up between two monitor ticks. Before it forks a VM that
//! writes the volume, the thread holds the volume's lease and has advanced its generation
//! ([`volume::Lease::advance`]). A wake restores the snapshot of the last hibernate (on Linux through
//! userfaultfd straight from its chunks, on macOS from its hot file, written from them if it's gone)
//! when it is still eligible (the generation rule) and cold-boots the volume otherwise, and says why
//! (`cold_boot_reason`).
//!
//! **A hibernate** is in three parts. What takes long or may refuse it comes first, while the instance
//! is `ready` and played on: the server settles (a busy one isn't saved: `vm::settle`), room is made for
//! its memory ([`crate::staging`]), and its players are gone or kicked. Then, `hibernating`, new
//! connections wait for a few seconds: the world is flushed, what that left in the page cache dropped,
//! and the server answers once more. Until here it is refused as if nothing had been, and a kill or a
//! shutdown calls it off and flushes the world itself ([`Inner::flush_before_kill`]). Only a server whose
//! memory can't be served any more ([`Vm::lost`]) answers nothing: that ends each of these steps, and then
//! the VM. From the pause on the VM is gone either way: its memory is dumped and compressed into a
//! disk-tier-only snapshot, which is committed, then the volume (`committed_snapshot`, no lease), then the
//! instance (`asleep`, in `instances.d`).
//!
//! An instance without a VM (`asleep`, `stopped`) lives in [`Table::sleeping`] and in
//! `instances.d`; `kill` forgets it and never touches the volume.
//!
//! **Wake on join.** With its policy's `on_join` (the default), the instance keeps its slot
//! across its VMs, and while it has none the slot's forwarder is its gateway
//! ([`crate::net::forward::Sleep`], [`Inner::gateway`]): status pings answered from the status
//! the server last gave (captured once it is ready and again before each hibernate's pause), without
//! its players, and the first admitted login calls [`Inner::wake`] — the same wake as the API's — on a
//! thread of its own. The gateway comes back on the same slot after a daemon restart (reconcile).

use super::{CONTROL_TIMEOUT, EvictingHot, Inner, Live, Table, guard};
use crate::boot::{ms, stop_checkpoint, stop_requested, with_cancel};
use crate::durable::{self, WakePath};
use crate::fsx::LockKind;
use crate::instance::host::{ColdBoot, Ended, Live as Vm, cold_boot, hold_lock, restore};
use crate::instance::{self, Record, Recorder, SpawnSpec};
use crate::manifest::{HotKind, Manifest};
use crate::net::forward::{Sleep, WakeDecision, WakeHook};
use crate::snapshots::HibernateReport;
use crate::snapshots::hot::{DiskDump, FsSpace, Hold, HotEnv, fs_space};
use crate::staging::{Admitted, DumpHost, DumpOf, Staged};
use crate::store::StoreLock;
use crate::volume::{self, Lease, VolumeRecord};
use crate::vsock::Control;
use crate::{PropelError, Result};

use propel_proto::api::{
    ClockFrom, CreateInstanceRequest, CreateVolumeRequest, DeleteVolumeResponse, HibernatePhase,
    HibernatePlayers, HibernateRequest, Instance, InstanceState, InstanceWake, MemoryBacking, Timings,
    Volume, WaitMode, WakePolicy, WakeRequest, features,
};

use propel_proto::control::{ConsoleResult, FLUSH_TIMEOUT, FlushResult, HealthResult, Op, PREP_TIMEOUT};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The console line a `hibernate --kick` sends.
const KICK: &str = "kick @a The server is going to sleep";
/// How long a kick waits for the players' sessions to end.
const KICK_WAIT: Duration = Duration::from_secs(5);
/// What a server gets for its `prep`, and its clients for their wait after it, when the request's
/// budget leaves less.
const LEAST: Duration = Duration::from_secs(30);
/// How long a server gets to answer a status ping each time a hibernate asks for one.
const ANSWER: Duration = Duration::from_secs(10);
/// How long a `kill` (or a shutdown) of a ready volume-backed instance gives its flush.
pub(super) const KILL_FLUSH: Duration = Duration::from_secs(30);
/// How often a kicking hibernate looks for its players gone (a status ping each, once the
/// forwarder has none).
const KICK_POLL: Duration = Duration::from_millis(250);
/// How long a failed save waits for its instance's thread to see the VM end (a few of its
/// checks) before calling the world unsaved.
const VM_END_GRACE: Duration = Duration::from_millis(500);
/// How long a hibernate waits for players only the server still lists (one who just left) to
/// leave its list before it counts them.
const LEAVE_GRACE: Duration = Duration::from_secs(3);
/// How long `POST /v1/volumes`, which can't say so itself, waits for room for the VM that makes a layered
/// snapshot's own server image: with what that takes, less than a client waits for a volume.
const IMAGE_ROOM: Duration = Duration::from_secs(5 * 60);
/// How often a wake that found its instance between two states looks again.
const WAKE_POLL: Duration = Duration::from_millis(50);
/// How long the removal of a superseded hibernate snapshot waits for the store (a cleanup:
/// a plain `prune` removes what it leaves, as stale).
const SUPERSEDED_PATIENCE: Duration = Duration::from_secs(5);
/// What a login that would wake an instance of a daemon going down is told.
const SHUTTING_DOWN: &str = "The server's host is shutting down.";

/// How [`Inner::begin_wake`] left an instance.
enum Woken {
    /// Its VM thread (this wake's, or one already waking it) reports here.
    Report(mpsc::Receiver<Result<Instance>>),
    /// It was up already.
    Ready(Box<Instance>),
}

/// A wake on join in flight, counted by `busy` from the login that started it until its thread
/// ends (its VM thread, once listed, counts as well).
struct WakeInFlight(Arc<Inner>);

impl WakeInFlight {
    fn new(inner: &Arc<Inner>) -> WakeInFlight {
        inner.wakes_in_flight.fetch_add(1, Ordering::SeqCst);
        WakeInFlight(inner.clone())
    }
}

impl Drop for WakeInFlight {
    fn drop(&mut self) {
        self.0.wakes_in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Whether `r`'s wake-on-join gateway is on.
pub(super) fn on_join(r: &Record) -> bool {
    r.instance.wake.as_ref().is_some_and(|w| w.policy.on_join)
}

/// The slot `r` last ran in.
pub(super) fn slot_of(r: &Record) -> Option<u16> {
    r.instance.slot.and_then(|s| u16::try_from(s).ok())
}

/// `r` under wake policy `p` (an instance without one gets it with default counters).
fn set_policy(r: &mut Record, p: WakePolicy) {
    match r.instance.wake.as_mut() {
        Some(w) => w.policy = p,
        None => {
            r.instance.wake = Some(InstanceWake {
                policy: p,
                ..InstanceWake::default()
            });
        }
    }
}

/// The API's handle on a volume-backed instance's thread.
#[derive(Debug)]
pub(super) struct Ctl {
    /// The volume it writes.
    pub volume: String,
    job: Mutex<Option<Job>>,
    /// The hibernate accepted and not answered yet (taken from `job` or not).
    hibernate: Mutex<Hibernate>,
    /// Requests waiting for its first report (spawn, wake): `None` once it reported.
    waiters: Mutex<Option<Vec<mpsc::Sender<Result<Instance>>>>>,
    /// A wake policy set while the VM runs (`PUT …/wake`): its record takes it when it ends.
    policy: Mutex<Option<WakePolicy>>,
}

impl Ctl {
    fn new(volume: String, first: mpsc::Sender<Result<Instance>>) -> Ctl {
        Ctl {
            volume,
            job: Mutex::new(None),
            hibernate: Mutex::default(),
            waiters: Mutex::new(Some(vec![first])),
            policy: Mutex::new(None),
        }
    }

    /// `r` with the policy set while it ran, if any.
    pub(super) fn overlay(&self, r: &mut Record) {
        if let Some(p) = guard(&self.policy).clone() {
            set_policy(r, p);
        }
    }

    /// Waits along with the requests already waiting, unless it already reported.
    fn wait(&self) -> Option<mpsc::Receiver<Result<Instance>>> {
        let mut w = guard(&self.waiters);
        let list = w.as_mut()?;
        let (tx, rx) = mpsc::channel();
        list.push(tx);
        Some(rx)
    }

    /// The one report every waiter gets.
    fn report(&self, r: &Result<Instance>) {
        for tx in guard(&self.waiters).take().unwrap_or_default() {
            let _ = tx.send(r.clone());
        }
    }

    fn pending(&self) -> bool {
        guard(&self.job).is_some()
    }

    /// Calls off a hibernate that hasn't paused the VM yet, for who asks. `false`: it has, and ends with its
    /// snapshot.
    fn call_off(&self, who: Later) -> bool {
        match &mut *guard(&self.hibernate) {
            Hibernate::None => true,
            Hibernate::Running { off, by } => {
                // A kill has the last word.
                if *by != Some(Later::Kill) {
                    *by = Some(who);
                }
                crate::bell::raise(off);
                true
            }
            Hibernate::Paused => false,
        }
    }

    /// The hibernate failed with `e` before its pause and is answered now: with who called it off, if
    /// somebody did.
    fn hibernate_ended(&self, id: &str, e: PropelError) -> PropelError {
        let by = match std::mem::take(&mut *guard(&self.hibernate)) {
            Hibernate::Running { by, .. } => by,
            Hibernate::None | Hibernate::Paused => None,
        };
        match by {
            Some(Later::Wake) if !stop_requested() => PropelError::InUse {
                kind: "instance".into(),
                id: id.to_owned(),
                dependents: vec!["whoever woke it after this hibernate began".into()],
            },
            // As a hibernate that comes after the kill would be.
            Some(_) => volume::not_ready(id, InstanceState::Killing),
            None if stop_requested() => volume::not_ready(id, InstanceState::Killing),
            None => e,
        }
    }

    /// The hibernate that was asked for as the VM ended, which nobody got to, and its answer: why that ended
    /// (`None`: it was killed).
    fn late(&self, id: &str, why: Option<PropelError>) -> Option<(Job, Result<Instance>)> {
        let job = guard(&self.job).take()?;
        let why = why.unwrap_or_else(|| volume::not_ready(id, InstanceState::Killing));
        Some((job, Err(self.hibernate_ended(id, why))))
    }

    /// The hibernate pauses the VM now, unless it was called off or a stop came first.
    fn pausing(&self) -> Result<()> {
        let mut h = guard(&self.hibernate);
        stop_checkpoint("before the pause")?;
        *h = Hibernate::Paused;
        Ok(())
    }
}

/// A hibernate, as the requests that come after it see it.
#[derive(Debug, Default)]
enum Hibernate {
    #[default]
    None,
    /// The VM runs; the flag calls it off.
    Running {
        off: Arc<AtomicBool>,
        by: Option<Later>,
    },
    Paused,
}

/// A request that calls a hibernate off: it came later, so it is what is wanted now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Later {
    Kill,
    Wake,
}

#[derive(Debug)]
struct Job {
    req: HibernateRequest,
    events: mpsc::Sender<Event>,
    /// Called off ([`Ctl::call_off`]).
    off: Arc<AtomicBool>,
}

impl Job {
    fn phase(&self, p: HibernatePhase, m: Option<String>) {
        let _ = self.events.send(Event::Phase(p, m));
    }
}

#[derive(Debug)]
enum Event {
    Phase(HibernatePhase, Option<String>),
    Done(Box<Result<Instance>>),
}

/// What brings a volume's VM up.
struct Boot {
    record: Record,
    lease: Lease,
    vol: VolumeRecord,
    path: WakePath,
    timeout_ms: u64,
    wait_ready: bool,
    started_mono_ns: i64,
    deadline: Option<Instant>,
    want_slot: Option<u16>,
    /// A failure forgets the instance (a spawn's) instead of leaving it `stopped` (a wake's).
    forget_on_failure: bool,
    /// The record a wake started from: kept as it was (`asleep` still restores) when the wake
    /// fails before its VM touched the volume.
    prior: Option<Record>,
}

struct Start {
    boot: Boot,
    recorder: Recorder,
    lock: crate::fsx::FileLock,
    ctl: Arc<Ctl>,
}

/// What `f` returns. A panic in it (the log has its message) is an error: its thread goes on, and takes the
/// instance out of the table as after any other failure.
fn caught<T>(id: &str, f: impl FnOnce() -> T) -> Result<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
        .map_err(|_| PropelError::Internal(format!("{id}'s thread panicked (see the daemon's log)")))
}

/// How a volume's VM thread ends: the record to keep (`asleep` or `stopped`; none once killed)
/// and the hibernate to answer once the table says so.
struct Outcome {
    keep: Option<Record>,
    answer: Option<(Job, Result<Instance>)>,
    /// Why its VM is gone, for a hibernate it never came to (none: it was killed).
    why: Option<PropelError>,
}

impl Outcome {
    /// Ended without a hibernate.
    fn ended(keep: Option<Record>, why: Option<PropelError>) -> Outcome {
        Outcome {
            keep,
            answer: None,
            why,
        }
    }
}

fn state_str(s: InstanceState) -> String {
    serde_json::to_value(s)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// The record of a VM that ended without a snapshot to restore: `stopped`, no VM details.
fn stopped(mut r: Record, error: Option<&PropelError>) -> Record {
    r.instance.state = InstanceState::Stopped;
    r.instance.ports.clear();
    r.instance.pid = None;
    r.instance.uffd = None;
    r.instance.cold_boot_reason = None;
    if let Some(e) = error {
        r.instance.error = Some(e.to_object());
    }
    r
}

/// What a VM that comes up by `path` says of it ([`Instance::cold_boot_reason`]), its volume so far at
/// `generation`: at 0 no VM wrote it yet, so there was never a memory to restore.
fn cold_boot_reason(path: &WakePath, generation: u64) -> Option<String> {
    match path {
        WakePath::ColdBoot(why) if generation > 0 => Some(why.clone()),
        _ => None,
    }
}

/// With less than this the machine's disk is full: what a server just wrote may have needed more.
const HOST_ROOM: u64 = 16 << 20;

/// `e`, for whoever wanted `i` asleep or stopped: whose world could not be saved. The machine's disk (`host`), which
/// the volumes are on, may be full: a guest only sees a write that failed.
fn unsaved(i: &Instance, e: PropelError, host: Option<FsSpace>) -> PropelError {
    let why = match e {
        PropelError::FlushFailed { message } => message,
        e => e.to_string(),
    };
    let host = host.filter(|h| h.free < HOST_ROOM).map_or_else(String::new, |h| {
        format!(" (the machine's disk is full: {} MiB are free)", h.free >> 20)
    });
    PropelError::FlushFailed {
        message: format!(
            "{}'s world could not be saved: {why}{host}",
            i.name.as_ref().unwrap_or(&i.id)
        ),
    }
}

/// [`unsaved`], where the server runs on: what else they can do.
fn runs_on(e: PropelError) -> PropelError {
    match e {
        PropelError::FlushFailed { message } => PropelError::FlushFailed {
            message: format!(
                "{message}. So it is still running. `kill --force` saves what it can and stops it all the same; the \
                 next start goes on from there"
            ),
        },
        e => e,
    }
}

/// `flush_failed` if the guest at `c` knows already that it can't save its world.
fn can_save(c: &mut Control, stop: &dyn Fn() -> bool) -> Result<()> {
    let health = c.call_unless::<HealthResult>(Op::Health, CONTROL_TIMEOUT, Some(stop))?;
    match health.unsaveable {
        Some(message) => Err(PropelError::FlushFailed { message }),
        None => Ok(()),
    }
}

impl Table {
    /// The instances attached to volume `id` (live, asleep or stopped).
    pub(super) fn attached(&self, id: &str) -> Vec<String> {
        let live = self
            .live
            .iter()
            .filter(|(_, l)| l.durable.as_ref().is_some_and(|c| c.volume == id))
            .map(|(i, _)| i.clone());
        let sleeping = self
            .sleeping
            .iter()
            .filter(|(_, r)| r.instance.volume.as_deref() == Some(id))
            .map(|(i, _)| i.clone());
        live.chain(sleeping).collect()
    }
}

/// Reconcile (spec §2.6): every persisted record not cleanly `asleep` is `stopped` (its VM died
/// with the previous daemon), one whose volume is gone is forgotten; every lease is released (no
/// VM runs yet); half-made volumes go. Returns the records to keep and the counts.
pub(super) fn reconcile(store: &crate::store::Store) -> (Vec<Record>, u32, u32) {
    let mut kept = Vec::new();
    let mut stopped_n = 0;
    for r in instance::persisted(store) {
        let Some(vol) = r.instance.volume.clone() else {
            let _ = instance::forget(store, &r.instance.id);
            continue;
        };
        match volume::load(store, &vol) {
            Err(PropelError::NotFound { .. }) => {
                let _ = instance::forget(store, &r.instance.id);
                continue;
            }
            // Unreadable now (an I/O error, a newer schema after a downgrade): kept, never
            // forgotten on a guess; its wake reports what's wrong.
            Err(e) => crate::logln!("propel-engine serve: {}: volume {vol}: {e}", r.instance.id),
            Ok(_) => {}
        }
        let r = if r.instance.state == InstanceState::Asleep {
            r
        } else {
            stopped_n += 1;
            let s = stopped(r, None);
            let _ = instance::persist(store, &s);
            s
        };
        kept.push(r);
    }
    let released = volume::release_stale(store, &|_| false);
    volume::sweep_staging(store);
    (kept, u32::try_from(released.len()).unwrap_or(u32::MAX), stopped_n)
}

/// What a hibernate takes while its instance is `ready`, and holds until it is asleep.
struct Room {
    /// The store, shared, from before the staging files to the instance's commit: no prune removes the
    /// staging files or sees the snapshot uncommitted, and no `rm` removes it before the instance points
    /// at it.
    _store: StoreLock,
    /// Names its staging files.
    op: String,
    /// Where guest memory is staged until it is compressed.
    admitted: Admitted<Hold, Staged>,
    /// Whether it tidied up its memory: only then has it loaded all that dropping its caches touches.
    tidied: bool,
}

/// What a hibernate learns of the VM right before its pause.
struct Last {
    /// What the gateway serves while the server sleeps.
    status: serde_json::Value,
    /// Where the woken instance's log starts.
    log_offset: Option<u64>,
    /// The metadata version its RAM serves (no `PUT` lands while it is `hibernating`).
    mds_version: u64,
}

/// Where a hibernate's memory is staged ([`crate::staging::admit`]).
struct Dumping<'a> {
    inner: &'a Inner,
    op: &'a str,
    mem: u64,
}

impl DumpHost for Dumping<'_> {
    type Room = Hold;
    type Staged = Staged;

    fn room(&mut self, parts: &[u64], what: instance::RamUse) -> Result<Vec<Hold>> {
        EvictingHot(self.inner).room(parts, what)
    }
    fn in_ram(&mut self, copy: Option<Hold>) -> Result<(Staged, Option<Hold>)> {
        // One that is kept is staged where its hot tier will be.
        let kind = self.inner.kept_hot().unwrap_or(HotKind::Tmpfs);
        let dir = self.inner.cfg.store.mem_staging(&kind, self.op);
        Staged::allocated_beside_hot(&kind, dir, copy, |to| EvictingHot(self.inner).stage(to, self.mem))
    }
    fn disk_space(&mut self, need: u64) -> Result<()> {
        let store = &self.inner.cfg.store;
        self.inner
            .with_space_of_bases(|| DiskDump::space(&store.snapshots_dir(), need))
    }
    fn on_disk(&mut self) -> Result<Staged> {
        let store = &self.inner.cfg.store;
        self.inner
            .with_space_of_bases(|| Staged::on_disk(store, self.op, self.mem))
    }
}

impl Inner {
    /// The kind of hot tier a hibernate keeps its memory as ([`HotKind::takes_ram`]).
    fn kept_hot(&self) -> Option<HotKind> {
        Some(self.cfg.backing.hot_kind()).filter(|k| !k.takes_ram())
    }

    /// What a wake here restores on ([`durable::wake_backing`]).
    fn wake_backing(&self) -> Option<MemoryBacking> {
        durable::wake_backing(&self.cfg.backing.hot_kind(), self.cfg.uffd)
    }

    pub(super) fn persist(&self, r: &Record) {
        if let Err(e) = instance::persist(&self.cfg.store, r) {
            crate::logln!(
                "propel-engine serve: {}: persisting the record: {e}",
                r.instance.id
            );
        }
    }

    /// The spec of one VM of `b`: a restore of the hibernate snapshot, from its chunks or from the
    /// hot file it kept ([`Inner::kept_hot`]), or a cold boot of the volume.
    fn durable_spec(&self, b: &Boot, path: &WakePath) -> SpawnSpec {
        let store = &self.cfg.store;
        let i = &b.record.instance;
        let template = &b.vol.template;
        let hot = match path {
            WakePath::Restore(m, _) => self.kept_hot().map(|k| store.hot_path(&k, &m.id)),
            WakePath::ColdBoot(_) => None,
        };
        let (snapshot, vmstate, chunks, backing, log_offset, mem) = match path {
            WakePath::Restore(m, backing) => (
                m.id.clone(),
                store.snapshot_dir(&m.id).join(crate::store::VMSTATE),
                // No local disk tier: the memory pages in from the object store (`pages`).
                (hot.is_none() && crate::snapshots::disk_ready(m)).then(|| store.snapshot_dir(&m.id)),
                *backing,
                m.stats
                    .get(crate::build::SNAPSHOT_LOG_OFFSET)
                    .and_then(serde_json::Value::as_u64),
                m.artifacts.mem.bytes,
            ),
            WakePath::ColdBoot(_) => (
                i.snapshot.clone(),
                PathBuf::new(),
                None,
                MemoryBacking::File4k,
                None,
                template.artifacts.mem.bytes,
            ),
        };
        SpawnSpec {
            id: i.id.clone(),
            name: i.name.clone(),
            owner: i.owner.clone(),
            snapshot,
            snapshot_name: None,
            program: self.cfg.vmm.clone(),
            vmstate,
            hot: hot.unwrap_or_default(),
            memory_backing: backing,
            backing_reason: None,
            mem_mib: u32::try_from(mem >> 20).unwrap_or(u32::MAX),
            loads: path.loads(),
            // It has only this backing.
            nonzero_bytes: 0,
            ports: durable::ports(&b.vol),
            egress: durable::egress(&b.vol),
            slot: b.want_slot,
            clock_offset_ms: b.record.clock_offset_ms,
            clock_from: b.record.clock_from,
            inject_entropy: b.record.inject_entropy,
            wait_ready: b.wait_ready,
            timeout_ms: b.timeout_ms.max(1),
            up_by_line: template.guest.up_by_line.clone(),
            started_mono_ns: b.started_mono_ns,
            warm_ms: None,
            queued_ms: None,
            created_at: None,
            log_offset,
            run_dir: self.run().to_path_buf(),
            cgroup: self.cfg.cgroup,
            chunks,
            // Its chunks are of 2 MiB anyway.
            huge_blocks: false,
            drives: match path {
                WakePath::Restore(m, _) => instance::drives(&m.artifacts, true),
                WakePath::ColdBoot(_) => Vec::new(),
            },
            volume_disk: Some(volume::disk(store, &b.vol.id)),
            keep_slot: on_join(&b.record),
            metadata: b.record.metadata.clone(),
            metadata_version: durable::next_metadata_version(b.record.metadata_version, path),
            pages: None,
            gvisor: None,
        }
    }

    /// Starts volume `b`'s thread and lists it (`t` is the table, held); the first report
    /// arrives on the returned channel.
    fn start_durable(self: &Arc<Self>, t: &mut Table, b: Boot) -> Result<mpsc::Receiver<Result<Instance>>> {
        self.refuse_if_shut()?;
        let id = b.record.instance.id.clone();
        let dir = instance::dir_of(self.run(), &id);
        std::fs::create_dir_all(&dir).map_err(|e| PropelError::io("create", &dir, e))?;
        let lock = hold_lock(&dir)?;
        let recorder = Recorder::new(&dir, b.record.clone());
        self.persist(&b.record);
        let (tx, rx) = mpsc::channel();
        let ctl = Arc::new(Ctl::new(b.vol.id.clone(), tx));
        let stop = Arc::new(AtomicBool::new(false));
        let me = self.clone();
        let flag = stop.clone();
        let start = Start {
            boot: b,
            recorder: recorder.clone(),
            lock,
            ctl: ctl.clone(),
        };
        let thread = std::thread::Builder::new()
            .name(format!("vol-{}", &id[id.len().saturating_sub(6)..]))
            .spawn(move || with_cancel(flag, || me.durable_main(start)))
            .map_err(|e| {
                let _ = std::fs::remove_dir_all(&dir);
                PropelError::Internal(format!("instance thread: {e}"))
            })?;
        t.live.insert(
            id,
            Live {
                recorder,
                stop,
                thread: Some(thread),
                durable: Some(ctl),
                ckpt: None,
                mds_frozen: false,
                server: super::plugins::ServerUse::default(),
            },
        );
        Ok(rx)
    }

    /// A volume's VM thread: up (restore or cold boot; a restore recorded on its snapshot first,
    /// [`crate::snapshots::mark_restored`]), report, hold; hibernate on request.
    fn durable_main(self: Arc<Self>, s: Start) {
        let Start {
            boot,
            recorder,
            lock,
            ctl,
        } = s;
        let id = boot.record.instance.id.clone();
        let dir = recorder.dir().to_path_buf();
        let mut mem_backing = MemoryBacking::File4k;
        let mut mem_mib = 0;
        // Its lease goes with a request to the object store, which takes its time when that is what
        // failed: after everybody has their answer.
        let mut pin = None;
        let up = caught(&id, || self.bring_up(&boot, &recorder, &ctl, &mut pin));
        let out = match up.and_then(|up| up) {
            Err(e) => {
                let killed = stop_requested() && !self.shut.load(Ordering::SeqCst);
                if let Err(e) = boot.lease.release() {
                    crate::logln!("propel-engine serve: {id}: releasing volume {}: {e}", boot.vol.id);
                }
                ctl.report(&Err(e.clone()));
                let untouched = boot.prior.clone().filter(|_| !boot.lease.advanced());
                if boot.forget_on_failure || killed {
                    let _ = instance::forget(&self.cfg.store, &id);
                    Outcome::ended(None, Some(e))
                } else if let Some(p) = untouched {
                    // No VM wrote the volume (refused before the fork): nothing changed — but a
                    // slot this wake leased instead of its own (and kept) goes again.
                    if let Some(m) = slot_of(&recorder.get()).filter(|m| Some(*m) != slot_of(&p)) {
                        self.pool.unkeep(m, &id);
                    }
                    crate::logln!(
                        "propel-engine serve: {id}: {e}; still {}",
                        state_str(p.instance.state)
                    );
                    recorder.put(&p);
                    self.persist(&p);
                    Outcome::ended(Some(p), Some(e))
                } else {
                    crate::logln!("propel-engine serve: {id}: {e}; stopped");
                    let r = stopped(recorder.get(), Some(&e));
                    recorder.put(&r);
                    self.persist(&r);
                    Outcome::ended(Some(r), Some(e))
                }
            }
            Ok((live, spec, restored)) => {
                mem_backing = spec.memory_backing;
                mem_mib = spec.mem_mib;
                if restored {
                    crate::snapshots::mark_restored(&self.cfg.store, &spec.snapshot);
                }
                let r = live.record().clone();
                self.persist(&r);
                ctl.report(&Ok(r.instance));
                let held = caught(&id, || {
                    self.hold_durable(live, &boot, &recorder, &ctl, spec.mem_mib)
                });
                // Its VM went with the panic, and a hibernate in it with its answer.
                held.unwrap_or_else(|e| self.lost(stopped(recorder.get(), Some(&e)), e, &boot, &recorder))
            }
        };
        drop(boot.lease);
        let slot = slot_of(&recorder.get());
        // Before it is listed asleep: a login its gateway holds may wake it at once, and that
        // wake's thread takes this same directory and lock.
        let _ = std::fs::remove_dir_all(&dir);
        drop(lock);
        self.work_ends();
        let answer = {
            let mut t = guard(&self.table);
            t.live.remove(&id);
            // Not in the table any more, so no other hibernate comes.
            let mut answer = out.answer.or_else(|| ctl.late(&id, out.why));
            if let Some(mut r) = out.keep {
                ctl.overlay(&mut r);
                // Listed asleep first: a login its gateway holds already may wake it at once.
                let r = t.sleeping.entry(id.clone()).or_insert(r);
                self.gateway(r);
                self.persist(r);
                if let Some((_, Ok(i))) = &mut answer {
                    *i = r.instance.clone();
                }
            } else if let Some(n) = slot {
                self.pool.unkeep(n, &id);
            }
            answer
        };
        if let Some((job, r)) = answer {
            let _ = job.events.send(Event::Done(Box::new(r)));
        }
        if mem_backing == MemoryBacking::Hugetlb2m {
            self.linger(mem_mib);
        }
        self.gate.released();
        drop(pin);
    }

    /// Admits and starts the VM: the committed snapshot restored from its chunks, or (none
    /// eligible, or its restore failed) the volume cold-booted — and which (`true`: restored).
    /// The generation advances before each fork. `pin` gets what keeps its memory in the object store.
    fn bring_up(
        &self,
        b: &Boot,
        recorder: &Recorder,
        ctl: &Ctl,
        pin: &mut Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<(Vm, SpawnSpec, bool)> {
        let id = &b.record.instance.id;
        let dir = recorder.dir().to_path_buf();
        let mut path = b.path.clone();
        let boot = ColdBoot {
            kernel: self.cfg.assets.kernel_path(),
            rootfs: self.cfg.assets.rootfs.path.clone(),
            vcpus: b.vol.template.fingerprint.vcpus,
        };
        loop {
            let mut spec = self.durable_spec(b, &path);
            // A hibernate snapshot whose memory is only in the object store pages in lazily: its
            // source is opened (and leased) before the slot, the generation or a fork, so a
            // store that can't serve it leaves the instance as it was.
            if let WakePath::Restore(m, _) = &path
                && spec.chunks.is_none()
                && !spec.maps_hot()
            {
                spec.pages = Some(self.remote_pages(m)?);
            }
            *pin = spec.pages.as_ref().and_then(|p| p.pin.clone());
            let mut r = recorder.get();
            // Again its first state, without the error of a restore that failed.
            r.instance.state = b.record.instance.state;
            r.instance.error = None;
            r.instance.snapshot.clone_from(&spec.snapshot);
            r.instance.memory_backing = spec.memory_backing;
            r.cold_boot = matches!(path, WakePath::ColdBoot(_));
            r.instance.cold_boot_reason = cold_boot_reason(&path, b.vol.generation);
            r.instance.log_offset = spec.log_offset.or(Some(0));
            recorder.put(&r);
            // Its previous slot (and so its address) when free, else any. A hot file its
            // hibernate kept is pinned until the VM has mapped it.
            let restoring = matches!(path, WakePath::Restore(..));
            let admitted = match self.admit(&mut spec, &dir, None, &mut None, b.deadline) {
                Err(e) if spec.slot.is_some() && e.code() == propel_proto::ErrorCode::InUse => {
                    spec.slot = None;
                    self.admit(&mut spec, &dir, None, &mut None, b.deadline)
                }
                admitted => admitted,
            };
            let (p, hot) = match admitted {
                // Its saved memory is damaged or gone. The volume has the world.
                Err(e)
                    if restoring
                        && e.code() == propel_proto::ErrorCode::RestoreFailed
                        && !stop_requested() =>
                {
                    path = WakePath::ColdBoot(e.to_string());
                    continue;
                }
                admitted => admitted?,
            };
            if let Some(h) = &hot {
                spec.hot.clone_from(&h.path);
            }
            // The slot it holds, recorded before anything can fail: its end lets it go (or
            // makes it the gateway) by the record.
            let mut r = recorder.get();
            r.instance.slot = Some(u32::from(p.slot.n));
            recorder.put(&r);
            let generation = b.lease.advance(id)?;
            let attempt = match &path {
                WakePath::Restore(m, _) => {
                    crate::logln!(
                        "propel-engine serve: {id}: restoring {} onto volume {} generation {generation}",
                        m.id,
                        b.vol.id
                    );
                    restore(&spec, &dir, recorder, p)
                }
                WakePath::ColdBoot(why) => {
                    crate::logln!(
                        "propel-engine serve: {id}: cold-booting volume {} generation {generation}: {why}",
                        b.vol.id
                    );
                    cold_boot(&spec, &boot, &dir, recorder, p)
                }
            };
            drop(hot);
            // A remote fetch that failed after the fork is unrecoverable (spec §3.3): the
            // generation moved on, so the instance stops and its next wake cold-boots.
            let fallback = |e: &PropelError| {
                restoring
                    && !stop_requested()
                    && !matches!(
                        e.code(),
                        propel_proto::ErrorCode::InUse | propel_proto::ErrorCode::RemoteFetchFailed
                    )
            };
            // A restored one has the files that its snapshot was made with.
            let cold = matches!(path, WakePath::ColdBoot(_));
            let noting = |e| super::noting_assets(self.cfg.assets_note.as_deref().filter(|_| cold), e);
            let mut live = match attempt {
                Ok(l) => l,
                Err(e) if fallback(&e) => {
                    path = WakePath::ColdBoot(format!("the restore failed: {e}"));
                    continue;
                }
                Err(e) => return Err(noting(e)),
            };
            if !spec.wait_ready {
                ctl.report(&Ok(live.record().instance.clone()));
            }
            match live.await_ready(&spec) {
                Ok(()) => {
                    // Its network group's links, before anyone hears it is ready.
                    if let Some(n) = live.record().instance.slot {
                        self.groups.attach(id, n as u16);
                    }
                    // What its gateway serves should it stop without a hibernate.
                    if on_join(live.record())
                        && let Some(s) = live.status_json()
                    {
                        live.record_mut().gateway_status = Some(s);
                        live.save();
                    }
                    return Ok((live, spec, restoring));
                }
                Err(e) if fallback(&e) => {
                    live.fail(&e);
                    path = WakePath::ColdBoot(format!("the restored server never answered: {e}"));
                }
                Err(e) => {
                    let e = noting(e);
                    live.fail(&e);
                    return Err(e);
                }
            }
        }
    }

    /// Holds the VM until a kill, a crash, a shutdown or a hibernate that put it to sleep.
    fn hold_durable(&self, mut live: Vm, b: &Boot, recorder: &Recorder, ctl: &Ctl, mem_mib: u32) -> Outcome {
        let id = b.record.instance.id.clone();
        loop {
            match live.hold_until(&|| ctl.pending()) {
                Ended::Stopped => {
                    let _ = b.lease.release();
                    if self.shut.load(Ordering::SeqCst) {
                        // Kept for the next daemon: `stopped`, its next wake a cold boot.
                        let r = stopped(recorder.get(), None);
                        recorder.put(&r);
                        self.persist(&r);
                        return Outcome::ended(Some(r), None);
                    }
                    let _ = instance::forget(&self.cfg.store, &id);
                    return Outcome::ended(None, None);
                }
                Ended::Crashed(crash) => {
                    let e = crash.error.clone();
                    let r = crash.end();
                    crate::logln!("propel-engine serve: {id} crashed: {e}");
                    return self.lost(stopped(r, None), e, b, recorder);
                }
                Ended::Interrupted(l) => {
                    let Some(job) = guard(&ctl.job).take() else {
                        live = *l;
                        continue;
                    };
                    let done = with_cancel(job.off.clone(), || {
                        self.hibernate_live(*l, &job, b, recorder, ctl, mem_mib)
                    });
                    match done {
                        Ok(r) => {
                            let i = r.instance.clone();
                            return Outcome {
                                keep: Some(r),
                                answer: Some((job, Ok(i))),
                                why: None,
                            };
                        }
                        Err((Some(l), e)) => {
                            let e = ctl.hibernate_ended(&id, l.memory_failure().unwrap_or(e));
                            // Players are no news: an idle server's keeper asks again and again.
                            if e.code() != propel_proto::ErrorCode::InUse {
                                crate::logln!("propel-engine serve: hibernate {id}: refused: {e}");
                            }
                            let _ = job.events.send(Event::Done(Box::new(Err(e))));
                            live = *l;
                        }
                        Err((None, e)) => {
                            crate::logln!(
                                "propel-engine serve: {id}: hibernate failed after the pause: {e}; stopped"
                            );
                            return Outcome {
                                answer: Some((job, Err(e.clone()))),
                                ..self.lost(stopped(recorder.get(), Some(&e)), e, b, recorder)
                            };
                        }
                    }
                }
            }
        }
    }

    /// The VM ended without a snapshot, for `why`: `r` (`stopped`) is what stays of its instance.
    fn lost(&self, r: Record, why: PropelError, b: &Boot, recorder: &Recorder) -> Outcome {
        let _ = b.lease.release();
        let r = recorder.put(&r);
        self.persist(&r);
        Outcome::ended(Some(r), Some(why))
    }

    /// Hibernates `live` (spec §2.4). An error with the VM handed back left it `ready` (refused, its
    /// flush failed, its server is busy, or it was called off), or its memory is lost
    /// ([`Vm::memory_failure`]), and its own loop ends it; one without came after the pause.
    fn hibernate_live(
        &self,
        mut live: Vm,
        job: &Job,
        b: &Boot,
        recorder: &Recorder,
        ctl: &Ctl,
        mem_mib: u32,
    ) -> std::result::Result<Record, (Option<Box<Vm>>, PropelError)> {
        let store = &self.cfg.store;
        let t0 = Instant::now();
        let id = live.record().instance.id.clone();
        let deadline = t0 + Duration::from_millis(job.req.timeout_ms.max(1));
        let phase = |p, m| job.phase(p, m);
        let mut timings = Timings::default();
        // Up to the pause all of this waits for the guest, in vain once its memory is lost.
        let lost = live.lost();
        let room = with_cancel(lost.clone(), || {
            self.while_ready(&live, job, mem_mib, deadline, &mut timings)
        });
        let room = match room {
            Ok(r) => r,
            Err(e) => return Err((Some(Box::new(live)), e)),
        };
        let last = with_cancel(lost, || {
            self.to_the_pause(&mut live, job, deadline, room.tidied, &mut timings)
        });
        let last = match last.and_then(|l| ctl.pausing().map(|()| l)) {
            Ok(l) => l,
            Err(e) => return Err((Some(self.back_to_ready(live)), e)),
        };
        let Room {
            _store: held,
            op,
            admitted,
            tidied: _,
        } = room;
        let staged = admitted.staged;
        let short = staged.for_want_of_ram();

        // 4. Pause, 5. snapshot: the VM dies either way from here.
        phase(HibernatePhase::Pause, None);
        let t = Instant::now();
        let first = live.first();
        let paused = live.into_vm(mem_mib).pause().map_err(|e| (None, e))?;
        phase(
            HibernatePhase::Snapshot,
            short.then(|| crate::staging::ON_DISK.to_owned()),
        );
        let (files, _) = paused
            .snapshot_and_kill(staged.dir(), &mut || {})
            .map_err(|e| (None, e))?;
        // The VM is gone and the copy is in `MemAvailable` itself.
        drop(admitted.copy);
        timings.snapshot = Some(ms(t.elapsed()));
        // Everything the VM wrote is on the host's disk before a snapshot that depends on it
        // commits.
        let disk = volume::disk(store, &b.vol.id);
        std::fs::File::open(&disk)
            .and_then(|f| crate::fsx::fsync(&f))
            .map_err(|e| (None, PropelError::io("sync", &disk, e)))?;

        // 6. Compress, 7. commit: the snapshot, then the volume, then the instance.
        phase(HibernatePhase::Compress, None);
        let t = Instant::now();
        let v = b.lease.record().map_err(|e| (None, e))?;
        let mut m = durable::hibernate_manifest(
            &v,
            v.generation,
            &self.cfg.host,
            &self.cfg.assets.rootfs,
            &id,
            last.log_offset,
            last.mds_version,
        );
        let kept = self.kept_hot();
        let env = self.hot_env();
        let hot = kept.as_ref().map(|k| (k, &env as &dyn HotEnv));
        let dump = staged.dump(&files);
        let report =
            crate::snapshots::commit_hibernate(store, &mut m, &files.vmstate, dump, first.as_ref(), &op, hot)
                .map_err(|e| (None, e))?;
        drop(staged);
        timings.compress = Some(ms(t.elapsed()));
        phase(
            HibernatePhase::Commit,
            Some(match &report {
                HibernateReport::Compressed(r) => format!(
                    "{} of {} page(s), {} MiB",
                    r.stored_pages,
                    r.total_pages,
                    r.bytes >> 20
                ),
                HibernateReport::Kept(bytes) => format!("{} MiB", bytes >> 20),
            }),
        );
        let t = Instant::now();
        b.lease.sleep(&m.id).map_err(|e| (None, e))?;
        let previous = recorder.get().instance.snapshot;
        let mut r = recorder.get();
        r.instance.state = InstanceState::Asleep;
        r.instance.snapshot.clone_from(&m.id);
        r.instance.snapshot_name = None;
        r.instance.ports.clear();
        r.instance.pid = None;
        r.instance.uffd = None;
        r.instance.cold_boot_reason = None;
        r.instance.error = None;
        r.instance.log_offset = last.log_offset;
        // A wake that can't restore boots.
        let backing = self.wake_backing();
        r.cold_boot = backing.is_none();
        r.instance.memory_backing = backing.unwrap_or(MemoryBacking::File4k);
        r.gateway_status = Some(last.status);
        timings.commit = Some(ms(t.elapsed()));
        timings.hibernate = Some(ms(t0.elapsed()));
        r.instance.timings_ms = timings;
        recorder.put(&r);
        self.persist(&r);
        if matches!(report, HibernateReport::Kept(_)) {
            self.disk.start(&m.id);
        }
        drop(held);
        crate::logln!(
            "propel-engine serve: hibernate {id}: asleep as {} (generation {}) in {:.1} ms{}",
            m.id,
            v.generation,
            r.instance.timings_ms.hibernate.unwrap_or_default(),
            match files.never_loaded >> 20 {
                0 => String::new(),
                n => format!(", {n} MiB of it as they were in the snapshot before: it never asked for them"),
            }
        );
        if let Some(remote) = &self.cfg.remote {
            remote.cancel_push(&previous);
            if job.req.push || remote.push_on_hibernate {
                // In the background, retried: the local tiers stay authoritative meanwhile.
                phase(
                    HibernatePhase::Push,
                    Some(format!("to {}", remote.cfg.store_id())),
                );
                remote.push_later(&m.id);
            }
        }
        self.drop_superseded(&previous, &m.id);
        Ok(r)
    }

    /// All of a hibernate that takes long, and nearly all that can refuse it, while the instance is
    /// `ready` and played on: its server settles, its memory gets room, and nobody is online any more.
    fn while_ready(
        &self,
        live: &Vm,
        job: &Job,
        mem_mib: u32,
        deadline: Instant,
        timings: &mut Timings,
    ) -> Result<Room> {
        let store = &self.cfg.store;
        let id = live.record().instance.id.as_str();
        let kick = job.req.players == HibernatePlayers::Kick;
        // Counted before the gate is touched (any change of it ends every forwarded session); the
        // server's own count covers players that never passed the forwarder (a network group's proxy).
        let count = || {
            let forwarded = live.players().len();
            let online = durable::players_online(forwarded, || live.answer(ANSWER))?;
            Ok((forwarded, online))
        };
        let players = || durable::players_settled(count, Instant::now() + LEAVE_GRACE, KICK_POLL);

        // Before anybody is kicked, and before the server writes more to a volume that is full.
        Control::connect_unless(&live.vsock(), CONTROL_TIMEOUT, &stop_requested)
            .and_then(|(mut c, _)| can_save(&mut c, &stop_requested))
            .map_err(|e| self.unsaved(&live.record().instance, e))?;
        // Asked now too: a refusal shouldn't cost the players a garbage collection.
        if kick {
            live.answer(ANSWER)?;
        } else {
            volume::nobody_online(id, players()?)?;
        }

        // 1. Prep: fewer live pages to compress, and a server too busy for it stays up. It goes through all of
        // the server's memory, though, and a woken one hasn't loaded much of that: without room for the rest it
        // is saved as it is.
        job.phase(HibernatePhase::Prep, None);
        let t = Instant::now();
        let tidied = match instance::host::hold_all_of(self.run(), id) {
            Ok(_all_of_it) => {
                let (mut c, _) = Control::connect_unless(&live.vsock(), CONTROL_TIMEOUT, &stop_requested)?;
                let within = deadline.saturating_duration_since(t).clamp(LEAST, PREP_TIMEOUT);
                crate::vm::settle(id, &mut c, self.cfg.backend, within)?;
                true
            }
            Err(e) => {
                crate::logln!("propel-engine serve: hibernate {id}: saved without a garbage collection: {e}");
                false
            }
        };
        live.answer(ANSWER)?;
        timings.prep = Some(ms(t.elapsed()));

        let patience = deadline
            .saturating_duration_since(Instant::now())
            .min(crate::store::STORE_WAIT);
        let held = store.lock_within(LockKind::Shared, patience, || ())?;
        let op = format!("hibernate-{}", crate::store::snapshot_id());
        let mem = u64::from(mem_mib) << 20;
        let mut host = Dumping {
            inner: self,
            op: &op,
            mem,
        };
        // One that keeps its memory stages it where the disk's copy would go.
        let of = DumpOf::Hibernate {
            disk: self.kept_hot().is_none(),
        };
        let admitted = crate::staging::admit(&mut host, of, mem)?;
        if admitted.staged.for_want_of_ram() {
            crate::logln!("propel-engine serve: hibernate {id}: {}", crate::staging::ON_DISK);
        }

        // 2. Players: refused, or kicked and waited out.
        let online = players()?;
        if !kick {
            volume::nobody_online(id, online)?;
        } else if online != Some(0) {
            let t = Instant::now();
            let n = online.map_or_else(String::new, |n| format!("{n} "));
            job.phase(HibernatePhase::Drain, Some(format!("kicking {n}player(s)")));
            // Kicked by the server, so they see why (the gate is held only after the wait).
            let line = Op::Console { line: KICK.into() };
            let kicked = Control::connect_unless(&live.vsock(), CONTROL_TIMEOUT, &stop_requested).and_then(
                |(mut c, _)| c.call_unless::<ConsoleResult>(line, CONTROL_TIMEOUT, Some(&stop_requested)),
            );
            if let Err(e) = kicked {
                crate::logln!("propel-engine serve: hibernate {id}: kick: {e}");
            }
            // Past the wait, the flush still saves what anyone left behind.
            let until = Instant::now() + KICK_WAIT;
            while count()?.1 != Some(0) && Instant::now() < until {
                stop_checkpoint("while its players were kicked")?;
                std::thread::sleep(KICK_POLL);
            }
            timings.drain = Some(ms(t.elapsed()));
        }
        Ok(Room {
            _store: held,
            op,
            admitted,
            tidied,
        })
    }

    /// The last steps of a hibernate before the pause, a few seconds: new connections wait, the world is
    /// saved, and the server answers once more.
    fn to_the_pause(
        &self,
        live: &mut Vm,
        job: &Job,
        deadline: Instant,
        tidied: bool,
        timings: &mut Timings,
    ) -> Result<Last> {
        let id = live.record().instance.id.clone();
        // The server's own count: whoever is on its list isn't there through the forwarder any more.
        let nobody = |status: &serde_json::Value| match job.req.players {
            HibernatePlayers::Refuse => volume::nobody_online(&id, durable::players_listed(status)),
            HibernatePlayers::Kick => Ok(()),
        };
        // New connections wait from here; the old instance's end refuses them.
        live.hold_clients(deadline.max(Instant::now() + LEAST));
        // A player who joined between the count and the hold was cut by it.
        nobody(&live.answer(ANSWER)?)?;
        {
            // A `PUT …/metadata` in flight lands (and persists) first; later ones see
            // `hibernating` and are refused, so none persists over the `asleep` record. The
            // records are written with this instance's key marked busy, not under the registry's
            // lock: no other instance's push or freeze waits on these writes.
            let quiet = self.mds.quiet(&id);
            live.record_mut().instance.state = InstanceState::Hibernating;
            let _running = quiet.begin();
            live.save();
            self.persist(live.record());
        }

        // 3. Flush: the world saved and synced to the volume, or nothing happens.
        job.phase(HibernatePhase::Flush, None);
        let t = Instant::now();
        let (mut c, _) = Control::connect_unless(&live.vsock(), CONTROL_TIMEOUT, &stop_requested)?;
        let flush = Op::Flush {
            timeout_ms: u64::try_from(FLUSH_TIMEOUT.as_millis()).unwrap_or(u64::MAX),
        };
        let within = FLUSH_TIMEOUT + CONTROL_TIMEOUT;
        let f: FlushResult = c
            .call_unless(flush, within, Some(&stop_requested))
            .map_err(|e| self.unsaved(&live.record().instance, e))?;
        timings.flush = Some(ms(t.elapsed()));
        crate::logln!(
            "propel-engine serve: hibernate {id}: flushed ({} ms save, {} ms sync, {})",
            f.flush_ms,
            f.sync_ms,
            f.mechanism
        );
        if let Some(why) = f.instead {
            crate::logln!("propel-engine serve: hibernate {id}: {why}");
            job.phase(HibernatePhase::Flush, Some(why));
        }

        // What that read and wrote is in the page cache again.
        let t = Instant::now();
        if tidied {
            crate::vm::drop_caches(&id, &mut c)?;
        }
        let status = live.answer(ANSWER)?;
        // One who came through a network group's proxy meanwhile.
        nobody(&status)?;
        *timings.prep.get_or_insert_default() += ms(t.elapsed());
        let log_offset = crate::vm::log_end(&mut c, CONTROL_TIMEOUT);
        Ok(Last {
            status,
            log_offset: log_offset.or(live.record().instance.log_offset),
            mds_version: live.record().metadata_version,
        })
    }

    /// Of a hibernate: [`runs_on`], if `e` says that the world of `i` is unsaved.
    fn unsaved(&self, i: &Instance, e: PropelError) -> PropelError {
        match e {
            PropelError::FlushFailed { .. } => {
                runs_on(unsaved(i, e, fs_space(&self.cfg.store.home.join("volumes"))))
            }
            e => e,
        }
    }

    /// A hibernate refused on its way to the pause: the VM `ready` again, its clients let in.
    fn back_to_ready(&self, mut live: Vm) -> Box<Vm> {
        live.open_clients();
        let id = live.record().instance.id.clone();
        // A `PUT …/metadata` is taken again once it is `ready`: it has to persist after this does.
        let quiet = self.mds.quiet(&id);
        live.record_mut().instance.state = InstanceState::Ready;
        let _running = quiet.begin();
        live.save();
        self.persist(live.record());
        Box::new(live)
    }

    /// Removes `previous`, the hibernate snapshot the new one supersedes (a cleanup: a busy
    /// store leaves it to a plain `prune`, as stale).
    fn drop_superseded(&self, previous: &str, current: &str) {
        let store = &self.cfg.store;
        if previous == current
            || !crate::snapshots::load(store, previous)
                .is_ok_and(|m| m.lifecycle == crate::manifest::Lifecycle::Durable)
        {
            return;
        }
        // Its background push (if any) stops first: it would upload what is about to go.
        if let Some(remote) = &self.cfg.remote {
            remote.cancel_push(previous);
        }
        self.disk.cancel(previous);
        let r = store
            .lock_within(LockKind::Exclusive, SUPERSEDED_PATIENCE, || ())
            .and_then(|_l| crate::snapshots::rm(store, previous, Some(&self.cfg.host), &self.hot_env()));
        if let Err(e) = r {
            crate::logln!("propel-engine serve: superseded hibernate snapshot {previous} kept: {e}");
        }
    }

    /// Saves live volume-backed instance `id`'s world before a kill or a shutdown cuts it off; a
    /// hibernate that hasn't paused its VM yet is called off. `Ok` when there is nothing to save (no
    /// volume, not up yet, a hibernate past its pause, its JVM already gone, or its VM ended
    /// meanwhile); `flush_failed` when the world could not be saved and its VM hasn't ended. A save
    /// covers the world up to its end: what players do between it and the VM stopping
    /// is not kept. One that is stopped `anyway` saves what it can, even where that can't be all.
    pub(super) fn flush_before_kill(&self, id: &str, anyway: bool) -> Result<()> {
        let dir = instance::dir_of(self.run(), id);
        let up = guard(&self.table).live.get(id).and_then(|l| {
            let i = l.recorder.get().instance;
            let is_up = matches!(i.state, InstanceState::Ready | InstanceState::Hibernating)
                && l.durable.as_ref().is_some_and(|ctl| ctl.call_off(Later::Kill));
            is_up.then_some(i)
        });
        let Some(i) = up else {
            return Ok(());
        };
        let r = Control::connect(&dir.join(crate::fc::config::VSOCK_UDS), CONTROL_TIMEOUT).and_then(
            |(mut c, _)| {
                if !anyway {
                    can_save(&mut c, &|| false)?;
                }
                c.call::<FlushResult>(
                    Op::Flush {
                        timeout_ms: u64::try_from(KILL_FLUSH.as_millis()).unwrap_or(u64::MAX),
                    },
                    KILL_FLUSH + CONTROL_TIMEOUT,
                )
            },
        );
        match r {
            Ok(f) => {
                if let Some(why) = f.instead {
                    crate::logln!("propel-engine serve: {id} is about to stop: {why}");
                }
                Ok(())
            }
            // No JVM left to save anything: what the volume holds is all there is.
            Err(PropelError::GuestCrashed { .. }) => Ok(()),
            Err(e) => {
                // A VM that powered off (its JVM gone) fails the call before its thread has seen
                // it end: given a few of that thread's checks to notice. Only its end lets the
                // kill go on; a VM merely past `ready` (a hibernate meanwhile) may still hold
                // what wasn't saved.
                let ended = || {
                    guard(&self.table).live.get(id).is_none_or(|l| {
                        matches!(
                            l.recorder.get().instance.state,
                            InstanceState::Stopped
                                | InstanceState::Crashed
                                | InstanceState::Failed
                                | InstanceState::Gone
                        )
                    })
                };
                let until = Instant::now() + VM_END_GRACE;
                while !ended() && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(50));
                }
                if ended() {
                    return Ok(());
                }
                let host = fs_space(&self.cfg.store.home.join("volumes"));
                let e = unsaved(&i, e, host);
                Err(if anyway { e } else { runs_on(e) })
            }
        }
    }

    /// `spawn` with `volume`: re-attach it, or create it from `req.snapshot` first.
    pub(super) fn spawn_volume(self: &Arc<Self>, req: CreateInstanceRequest) -> Result<Vec<Instance>> {
        self.yield_prewarm(None);
        let store = &self.cfg.store;
        // All that it waits for room, a server image's too.
        let deadline = crate::daemon::gate::deadline(req.wait_capacity_ms);
        let arg = req.volume.clone().unwrap_or_default();
        if req.count != 1 {
            return Err(PropelError::InvalidArgument(
                "a volume has one writer: spawn --volume needs count 1".into(),
            ));
        }
        instance::check_spawn(&req)?;
        let policy = req.wake.clone().unwrap_or_default();
        if let Some(why) = policy.problem() {
            return Err(PropelError::InvalidArgument(why));
        }
        // The name first: a conflict fails before a volume is made for it.
        let taken = req.name.as_deref().and_then(|n| {
            self.listed()
                .into_iter()
                .find(|l| l.holds_name() && l.name() == Some(n))
        });
        if let Some(l) = &taken {
            if !req.replace {
                return Err(PropelError::NameConflict {
                    name: l.name().unwrap_or_default().to_owned(),
                });
            }
            // Its world saved before a volume is made for this spawn (a failed save refuses it).
            self.save_worlds(std::slice::from_ref(&l.id))?;
        }
        let mut older = None;
        let vol = match volume::find(store, &arg) {
            Ok(v) => v,
            Err(PropelError::NotFound { .. }) if !volume::is_volume_id(&arg) => {
                if req.snapshot.is_empty() {
                    return Err(PropelError::InvalidArgument(format!(
                        "volume {arg:?} doesn't exist; name a snapshot to create it from"
                    )));
                }
                volume::check_name(&arg)?;
                let _l = store.lock_shared()?;
                let (m, why) = crate::snapshots::find_to_start(
                    store,
                    &req.snapshot,
                    Some(&self.cfg.host),
                    jiff::Timestamp::now(),
                )?;
                older = why;
                crate::logln!("propel-engine serve: creating volume {arg:?} from {}", m.id);
                self.new_volume(m, Some(&arg), propel_proto::api::DEFAULT_VOLUME_MIB, deadline)?
            }
            Err(e) => return Err(e),
        };
        let started = instance::mono_ns();
        if let Some(l) = &taken {
            // Saved above, so this save is quick; a volume made for this spawn stays if it fails
            // (only `volumes rm` deletes one).
            self.end_instance(&l.id, false)?;
        }
        // Named like any spawn's instance when the client asked for it: after the snapshot the
        // volume came from (`survival-1`).
        let claim =
            (req.name.is_none() && req.auto_name).then(|| self.claim_names(vol.template.name.as_deref(), 1));
        let name = claim
            .as_ref()
            .and_then(|c| c.names.first().cloned())
            .or_else(|| req.name.clone());
        let (id, rx) = {
            // The lease is tried under the table lock (no one attaches the volume meanwhile),
            // but waited for outside it: every other request needs the table.
            let held_until = Instant::now() + volume::LOCK_PATIENCE;
            let (mut t, lease) = loop {
                let t = guard(&self.table);
                let users = t.attached(&vol.id);
                if !users.is_empty() {
                    return Err(PropelError::InUse {
                        kind: "volume".into(),
                        id: vol.id.clone(),
                        dependents: users,
                    });
                }
                if let Some(l) = volume::try_acquire(store, &vol.id)? {
                    break (t, l);
                }
                drop(t);
                if Instant::now() >= held_until {
                    return Err(volume::held(&vol.id));
                }
                std::thread::sleep(volume::LOCK_RETRY);
            };
            let vol = lease.record()?;
            let path = durable::wake_path(
                store,
                &vol,
                InstanceState::Ready,
                &self.cfg.host,
                self.wake_backing(),
            );
            let mut record = self.new_record(&vol, name, req.clock_offset_ms, req.inject_entropy);
            record.metadata.clone_from(&req.metadata);
            record.instance.owner.clone_from(&req.owner);
            set_policy(&mut record, policy);
            let id = record.instance.id.clone();
            let rx = self.start_durable(
                &mut t,
                Boot {
                    record,
                    lease,
                    vol,
                    path,
                    timeout_ms: req.timeout_ms,
                    wait_ready: req.wait == WaitMode::Ready,
                    started_mono_ns: started,
                    deadline,
                    want_slot: None,
                    forget_on_failure: true,
                    prior: None,
                },
            )?;
            (id, rx)
        };
        // A client that went away takes its spawn with it (as `start_all`): the instance is
        // stopped and forgotten, its volume kept (a world that got as far as `ready` is saved).
        let mut i = match super::report_or_cancel(&id, &rx) {
            Ok(r) => r?,
            Err(e) => {
                if let Err(e) = self.forget_instance(&id, true) {
                    crate::logln!("propel-engine serve: {id}: {e}");
                }
                return Err(e);
            }
        };
        drop(claim);
        i.older_snapshot_reason = older;
        Ok(vec![i])
    }

    /// A fresh record of a volume's new instance (`starting`).
    fn new_record(
        &self,
        vol: &VolumeRecord,
        name: Option<String>,
        clock_offset_ms: i64,
        inject_entropy: bool,
    ) -> Record {
        let spec = SpawnSpec {
            id: instance::instance_id(),
            name,
            owner: None,
            snapshot: vol.template.id.clone(),
            snapshot_name: None,
            program: PathBuf::new(),
            vmstate: PathBuf::new(),
            hot: PathBuf::new(),
            memory_backing: MemoryBacking::File4k,
            backing_reason: None,
            mem_mib: 0,
            loads: Default::default(),
            nonzero_bytes: 0,
            ports: Vec::new(),
            egress: durable::egress(vol),
            slot: None,
            clock_offset_ms,
            clock_from: ClockFrom::Host,
            inject_entropy,
            wait_ready: true,
            timeout_ms: 1,
            up_by_line: None,
            started_mono_ns: 0,
            warm_ms: None,
            queued_ms: None,
            created_at: None,
            log_offset: None,
            run_dir: self.run().to_path_buf(),
            cgroup: false,
            chunks: None,
            huge_blocks: false,
            drives: Vec::new(),
            volume_disk: None,
            keep_slot: false,
            metadata: None,
            metadata_version: 1,
            pages: None,
            gvisor: None,
        };
        let mut r = instance::initial_record(&spec);
        r.cold_boot = true;
        r.instance.volume = Some(vol.id.clone());
        r.instance.volume_name.clone_from(&vol.name);
        r
    }

    /// `wake`: an asleep or stopped instance started (one start however many ask); a waking one
    /// waited for; a ready one returned as it is, a hibernate that would still take it down called off.
    pub(super) fn wake(self: &Arc<Self>, arg: &str, req: WakeRequest) -> Result<Instance> {
        // Disk-tier compression yields until the wake reported (it pages from the disk tier).
        let _restoring = self.disk.restores().begin();
        match self.begin_wake(arg, req)? {
            Woken::Ready(i) => Ok(*i),
            Woken::Report(rx) => rx.recv().unwrap_or_else(|_| {
                Err(PropelError::Internal(
                    "the instance's thread ended without a report".into(),
                ))
            }),
        }
    }

    /// [`Inner::wake`] up to its VM thread's report: an `Err` here means no VM thread started
    /// (nothing else gives the instance its gateway back); a failure after is the thread's to
    /// handle.
    fn begin_wake(self: &Arc<Self>, arg: &str, req: WakeRequest) -> Result<Woken> {
        // Before any lease or generation moves: the gateway's hook calls this directly.
        self.require(features::VOLUMES, "wake (durable volumes)")?;
        // The start's pre-warm gives way: its hot file is nothing this wake can use or evict.
        self.yield_prewarm(None);
        let store = &self.cfg.store;
        let started = instance::mono_ns();
        let patience = Instant::now() + Duration::from_millis(req.timeout_ms.max(1)) + KILL_FLUSH;
        // Once the volume's lock is found held: how long to keep trying (outside the table lock).
        let mut held_until: Option<Instant> = None;
        loop {
            let mut t = guard(&self.table);
            let listed = t.listed(self.run());
            let l = instance::find(&listed, arg)?.clone();
            if let Some(r) = t.sleeping.get(&l.id).cloned() {
                let vol_id = r
                    .instance
                    .volume
                    .clone()
                    .ok_or_else(|| volume::no_volume(&r.instance.id))?;
                let Some(lease) = volume::try_acquire(store, &vol_id)? else {
                    drop(t);
                    if Instant::now()
                        >= *held_until.get_or_insert_with(|| Instant::now() + volume::LOCK_PATIENCE)
                    {
                        return Err(volume::held(&vol_id));
                    }
                    std::thread::sleep(volume::LOCK_RETRY);
                    continue;
                };
                let vol = lease.record()?;
                if self.cfg.remote.is_none()
                    && let Some(snap) = durable::store_needed(store, &vol, r.instance.state, &self.cfg.host)
                {
                    // Left asleep: a cold boot would drop the RAM it slept with.
                    return Err(crate::daemon::remote::no_store(&format!(
                        "waking {} (its hibernate snapshot {snap} is in an object store only)",
                        r.instance.id
                    )));
                }
                let path =
                    durable::wake_path(store, &vol, r.instance.state, &self.cfg.host, self.wake_backing());
                let mut record = r.clone();
                record.instance.state = InstanceState::Waking;
                record.instance.error = None;
                if let Some(w) = record.instance.wake.as_mut() {
                    w.gateway = None;
                }
                record.instance.timings_ms = Timings::default();
                record.instance.clock = None;
                if let Some(o) = req.clock_offset_ms {
                    record.clock_offset_ms = o;
                }
                record.holder_pid = std::process::id();
                // Its own slot while that is its gateway (the players' address stays); any
                // free one otherwise — another instance may have taken the old one.
                let gatewayed = r.instance.wake.as_ref().is_some_and(|w| w.gateway.is_some());
                let slot = slot_of(&r).filter(|_| gatewayed);
                t.sleeping.remove(&l.id);
                let boot = Boot {
                    record,
                    lease,
                    vol,
                    path,
                    timeout_ms: req.timeout_ms,
                    wait_ready: true,
                    started_mono_ns: started,
                    deadline: None,
                    want_slot: slot,
                    forget_on_failure: false,
                    prior: Some(r.clone()),
                };
                match self.start_durable(&mut t, boot) {
                    Ok(rx) => return Ok(Woken::Report(rx)),
                    Err(e) => {
                        t.sleeping.insert(l.id.clone(), r);
                        return Err(e);
                    }
                }
            }
            let Some(live) = t.live.get(&l.id) else {
                return Err(PropelError::InvalidArgument(format!(
                    "instance {} is {}: only an asleep or stopped instance wakes",
                    l.id,
                    state_str(l.state())
                )));
            };
            let Some(ctl) = &live.durable else {
                return Err(PropelError::InvalidArgument(format!(
                    "instance {} has no volume: it is never asleep",
                    l.id
                )));
            };
            if let Some(rx) = ctl.wait() {
                return Ok(Woken::Report(rx));
            }
            // It is to be up now, whatever an idle server's keeper asked for before.
            let stays = ctl.call_off(Later::Wake);
            let r = live.recorder.get();
            if stays && r.instance.state == InstanceState::Ready {
                return Ok(Woken::Ready(Box::new(r.instance)));
            }
            // Between two states (hibernating, called off or not, or ending): look again shortly.
            drop(t);
            if Instant::now() >= patience {
                return Err(PropelError::timeout(
                    format!("instance {} to settle ({})", l.id, state_str(r.instance.state)),
                    Duration::from_millis(req.timeout_ms),
                ));
            }
            std::thread::sleep(WAKE_POLL);
        }
    }

    /// `hibernate`: hands the request to the instance's thread and relays its phases.
    pub(super) fn hibernate(
        &self,
        arg: &str,
        req: HibernateRequest,
        progress: &mut dyn FnMut(HibernatePhase, Option<String>),
    ) -> Result<Instance> {
        self.refuse_if_shut()?;
        if req.push {
            crate::daemon::remote::require(self.cfg.remote.as_ref(), "`hibernate --push`")?;
        }
        // Its staging is admitted beside nothing the pre-warm holds.
        self.yield_prewarm(None);
        let (tx, rx) = mpsc::channel();
        {
            let t = guard(&self.table);
            let listed = t.listed(self.run());
            let l = instance::find(&listed, arg)?;
            let Some(live) = t.live.get(&l.id) else {
                return match t.sleeping.get(&l.id) {
                    Some(r) => Err(volume::not_ready(&l.id, r.instance.state)),
                    None => Err(super::not_running(l)),
                };
            };
            let Some(ctl) = &live.durable else {
                return Err(volume::no_volume(&l.id));
            };
            let state = live.recorder.get().instance.state;
            if state != InstanceState::Ready {
                return Err(volume::not_ready(&l.id, state));
            }
            let mut job = guard(&ctl.job);
            let mut hibernate = guard(&ctl.hibernate);
            // Taken from `job`, it still runs, `ready` for most of its time.
            if !matches!(*hibernate, Hibernate::None) {
                return Err(PropelError::InUse {
                    kind: "instance".into(),
                    id: l.id.clone(),
                    dependents: vec!["a hibernate already running".into()],
                });
            }
            let off = Arc::new(AtomicBool::new(false));
            *hibernate = Hibernate::Running {
                off: off.clone(),
                by: None,
            };
            drop(hibernate);
            *job = Some(Job { req, events: tx, off });
            drop(job);
            crate::bell::ring();
        }
        loop {
            match rx.recv() {
                Ok(Event::Phase(p, m)) => progress(p, m),
                Ok(Event::Done(r)) => return *r,
                Err(_) => {
                    return Err(PropelError::Internal(
                        "the instance's thread ended without answering the hibernate".into(),
                    ));
                }
            }
        }
    }

    /// Forgets a non-live (asleep or stopped) instance, or saves a live one's world and kills it
    /// (its thread then forgets it). The volume stays. A save that fails leaves the instance
    /// running (`flush_failed`) unless `force`, which kills it with what its volume holds.
    pub(super) fn forget_instance(&self, id: &str, force: bool) -> Result<()> {
        loop {
            // Asleep (or stopped) and gone in one step, so a wake can't take it live in between;
            // a hibernate that finished as the kill came in left it asleep: forgotten all the same.
            let mut t = guard(&self.table);
            let asleep = t.sleeping.remove(id);
            if let Some(n) = asleep.as_ref().and_then(slot_of) {
                self.pool.unkeep(n, id);
            }
            if asleep.is_some() || !t.live.contains_key(id) {
                t.exited.retain(|i| i.id != id);
                drop(t);
                let _ = instance::forget(&self.cfg.store, id);
                return Ok(());
            }
            drop(t);
            match self.flush_before_kill(id, force) {
                Ok(()) => {}
                Err(e) if force => {
                    crate::logln!("propel-engine serve: {id}: stopped all the same (--force): {e}")
                }
                Err(e) => return Err(e),
            }
            self.kill_id(id);
        }
    }

    /// Ends instance `id` for good, as `kill` does: [`Inner::forget_instance`] (a failed save
    /// refuses it unless `force`), then it leaves its network (whose links to it came down with
    /// its slot).
    pub(super) fn end_instance(&self, id: &str, force: bool) -> Result<()> {
        self.forget_instance(id, force)?;
        self.groups.forget(id);
        Ok(())
    }

    /// Saves the worlds of the volume-backed instances among `ids` that run (in parallel, each
    /// bounded), before something slow is held: the first failure (the scope still waits for
    /// every save).
    pub(super) fn save_worlds(&self, ids: &[String]) -> Result<()> {
        std::thread::scope(|s| {
            let saves: Vec<_> = ids
                .iter()
                .map(|id| s.spawn(move || self.flush_before_kill(id, false)))
                .collect();
            saves.into_iter().try_for_each(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(PropelError::Internal("a world save panicked".into())))
            })
        })
    }

    /// `r` has no VM: its slot becomes its wake-on-join gateway (with `on_join`; the slot kept or
    /// taken again), or is let go. The gateway's address (or none, past `--max-asleep` or with
    /// the slot taken) goes into `r`.
    pub(super) fn gateway(self: &Arc<Self>, r: &mut Record) {
        let id = r.instance.id.clone();
        let Some(n) = slot_of(r) else {
            return;
        };
        let policy = r.instance.wake.as_ref().map(|w| w.policy.clone());
        let address = match policy.filter(|p| p.on_join) {
            None => {
                self.pool.unkeep(n, &id);
                None
            }
            Some(p) => {
                let status = r.gateway_status.clone().unwrap_or_else(|| {
                    let name = r.instance.name.as_deref().unwrap_or(&id);
                    crate::mc::handshake::placeholder_status(&format!("{name} is asleep"))
                });
                let sleep = Arc::new(Sleep::new(&status, &p, self.wake_hook(&id)));
                // Its ports are open still, unless this daemon has just started.
                let ports = match r.instance.volume.as_deref() {
                    Some(v) => volume::load(&self.cfg.store, v).map(|v| durable::ports(&v).len()),
                    None => Ok(1),
                };
                match ports
                    .and_then(|ports| self.pool.adopt(n, &id, ports))
                    .and_then(|()| self.pool.sleep(n, &id, sleep))
                {
                    Ok(a) => Some(a),
                    Err(e) => {
                        crate::logln!("propel-engine serve: {id}: no wake-on-join gateway on slot {n}: {e}");
                        self.pool.unkeep(n, &id);
                        None
                    }
                }
            }
        };
        if let Some(w) = r.instance.wake.as_mut() {
            w.gateway = address;
        }
    }

    /// What instance `id`'s gateway calls on the first admitted login: [`Inner::wake`] on a
    /// thread of its own (the login's connection thread only waits for the gate).
    fn wake_hook(self: &Arc<Self>, id: &str) -> WakeHook {
        let weak = Arc::downgrade(self);
        let id = id.to_owned();
        Arc::new(move |name: &str| {
            let Some(inner) = weak.upgrade().filter(|i| !i.shut.load(Ordering::SeqCst)) else {
                return WakeDecision::Refuse(SHUTTING_DOWN.into());
            };
            crate::logln!("propel-engine serve: {id}: {name} is joining; waking it");
            let id = id.clone();
            // Busy from now (an idle exit mustn't cut it off before its VM thread is listed).
            let busy = WakeInFlight::new(&inner);
            let spawned = std::thread::Builder::new()
                .name("wake-on-join".into())
                .spawn(move || {
                    let _busy = busy;
                    let _restoring = inner.disk.restores().begin();
                    match inner.begin_wake(&id, WakeRequest::default()) {
                        // No VM thread: the gateway comes back here.
                        Err(e) => {
                            crate::logln!("propel-engine serve: {id}: the wake on join failed: {e}");
                            inner.regateway(&id);
                        }
                        // Its VM thread hands the gateway back should it fail.
                        Ok(Woken::Report(rx)) => {
                            if let Ok(Err(e)) = rx.recv() {
                                crate::logln!("propel-engine serve: {id}: the wake on join failed: {e}");
                            }
                        }
                        Ok(Woken::Ready(_)) => {}
                    }
                });
            match spawned {
                Ok(_) => WakeDecision::Waking,
                Err(e) => WakeDecision::Refuse(format!("The server could not start: {e}")),
            }
        })
    }

    /// A wake on join that failed before any VM thread started (the volume busy, no capacity…):
    /// the instance, still asleep, gets its gateway back, so the next login tries again (the held
    /// ones get the cold-boot message). A no-op for one that runs or is gone.
    pub(super) fn regateway(self: &Arc<Self>, id: &str) {
        let mut t = guard(&self.table);
        if let Some(r) = t.sleeping.get_mut(id).filter(|r| on_join(r)) {
            self.gateway(r);
            self.persist(r);
        }
    }

    /// The gateways of every instance kept asleep (or stopped) across a daemon restart, on the
    /// slots they had. Those that had a gateway go first: one that lost its slot (or was past
    /// `--max-asleep`) may name a slot another sleeper's gateway holds now, and must neither
    /// take that address nor use up the budget before it.
    pub(super) fn reconcile_gateways(self: &Arc<Self>) -> u32 {
        // A sandbox never wakes (no volumes on gVisor): its sleepers stay asleep, unbound.
        if self.cfg.gvisor.is_some() {
            return 0;
        }
        let mut t = guard(&self.table);
        let up = |r: &Record| r.instance.wake.as_ref().is_some_and(|w| w.gateway.is_some());
        let mut order: Vec<(bool, String)> = t
            .sleeping
            .values()
            .filter(|r| on_join(r))
            .map(|r| (!up(r), r.instance.id.clone()))
            .collect();
        order.sort();
        let mut n = 0;
        for (_, id) in order {
            if let Some(r) = t.sleeping.get_mut(&id) {
                self.gateway(r);
                self.persist(r);
                n += u32::from(up(r));
            }
        }
        n
    }

    /// `PUT /v1/instances/{id}/wake`: a volume-backed instance's wake policy; an asleep one's
    /// gateway takes it at once, a running one's when its VM ends.
    pub(super) fn set_wake_policy(self: &Arc<Self>, arg: &str, p: WakePolicy) -> Result<Instance> {
        if let Some(why) = p.problem() {
            return Err(PropelError::InvalidArgument(why));
        }
        let mut t = guard(&self.table);
        let listed = t.listed(self.run());
        let l = instance::find(&listed, arg)?.clone();
        if let Some(r) = t.sleeping.get_mut(&l.id) {
            set_policy(r, p);
            self.gateway(r);
            self.persist(r);
            return Ok(r.instance.clone());
        }
        let ctl = t
            .live
            .get(&l.id)
            .and_then(|live| live.durable.clone().map(|c| (c, live.recorder.get())));
        let Some((ctl, mut r)) = ctl else {
            return Err(volume::no_volume(&l.id));
        };
        *guard(&ctl.policy) = Some(p);
        ctl.overlay(&mut r);
        self.persist(&r);
        Ok(r.instance)
    }

    pub(super) fn create_volume(&self, req: CreateVolumeRequest) -> Result<Volume> {
        let store = &self.cfg.store;
        let _l = store.lock_shared()?;
        let m = crate::snapshots::find(
            store,
            &req.from_snapshot,
            Some(&self.cfg.host),
            jiff::Timestamp::now(),
        )?;
        let size = req.size_mib.unwrap_or(propel_proto::api::DEFAULT_VOLUME_MIB);
        let deadline = Instant::now() + IMAGE_ROOM;
        let v = self.new_volume(m, req.name.as_deref(), size, Some(deadline))?;
        Ok(v.view(None))
    }

    /// A volume made from `m`, with an image of all its plugins ([`Inner::as_template`], which may wait for
    /// room until `deadline`): what would refuse it anyway does so before that is made. The caller holds the
    /// store.
    fn new_volume(
        &self,
        m: Manifest,
        name: Option<&str>,
        size_mib: u64,
        deadline: Option<Instant>,
    ) -> Result<VolumeRecord> {
        let store = &self.cfg.store;
        volume::check_new(store, &m, name, size_mib)?;
        let m = self.as_template(m, deadline)?;
        volume::create(store, &m, name, size_mib, &volume::E2fsVolumes)
    }

    fn volume_view(&self, v: &VolumeRecord) -> Volume {
        let attached = guard(&self.table).attached(&v.id).into_iter().next();
        v.view(attached)
    }

    pub(super) fn list_volumes(&self) -> Vec<Volume> {
        let scan = volume::scan(&self.cfg.store);
        let mut logged = guard(&self.broken_volumes);
        for (id, e) in &scan.broken {
            if logged.insert(id.clone()) {
                crate::logln!("propel-engine serve: volume {id} not listed: its record is unreadable: {e}");
            }
        }
        if let Some(why) = &scan.listing
            && logged.insert(String::new())
        {
            crate::logln!("propel-engine serve: volumes not listed in full: {why}");
        }
        drop(logged);
        scan.ok.iter().map(|v| self.volume_view(v)).collect()
    }

    pub(super) fn get_volume(&self, arg: &str) -> Result<Volume> {
        Ok(self.volume_view(&volume::find(&self.cfg.store, arg)?))
    }

    /// `DELETE /v1/volumes/{id}`: refused while attached unless `force` (which removes the
    /// instances first); the volume's hibernate snapshots go with it.
    pub(super) fn delete_volume(&self, arg: &str, force: bool) -> Result<DeleteVolumeResponse> {
        let store = &self.cfg.store;
        let v = match volume::find(store, arg) {
            // A record that can't be read can still be removed, by its full id and forced (what
            // it held is unknowable): its instances go first, as with any forced removal.
            Err(e) if force && volume::is_volume_id(arg) && !matches!(e, PropelError::NotFound { .. }) => {
                let users = guard(&self.table).attached(arg);
                for u in &users {
                    self.end_instance(u, true)?;
                }
                volume::rm_unreadable(store, arg)?;
                crate::logln!("propel-engine serve: volume {arg} removed (its record was unreadable: {e})");
                return Ok(DeleteVolumeResponse {
                    id: arg.to_owned(),
                    instances_removed: users,
                });
            }
            r => r?,
        };
        let users = guard(&self.table).attached(&v.id);
        if !users.is_empty() && !force {
            return Err(PropelError::InUse {
                kind: "volume".into(),
                id: v.id,
                dependents: users,
            });
        }
        // Forced: the volume goes, so there is no world to save.
        for u in &users {
            self.end_instance(u, true)?;
        }
        // An attach that raced the kills holds the lease: `in_use`.
        volume::rm(store, &v.id)?;
        let snaps: Vec<String> = crate::snapshots::list(store)
            .unwrap_or_default()
            .into_iter()
            .filter_map(crate::snapshots::Entry::ok)
            .filter(|m| {
                m.lifecycle == crate::manifest::Lifecycle::Durable
                    && m.fingerprint
                        .disk_generation
                        .as_ref()
                        .is_some_and(|g| g.volume_id == v.id)
            })
            .map(|m| m.id)
            .collect();
        if !snaps.is_empty() {
            // The pre-warm holds the store (shared), and this lock is never waited for.
            self.yield_prewarm(None);
            let r = self.lock_alone().map(|_l| {
                for s in &snaps {
                    if let Err(e) = crate::snapshots::remove(store, s, None, &self.hot_env()) {
                        crate::logln!(
                            "propel-engine serve: volume {} removed; its snapshot {s} kept: {e}",
                            v.id
                        );
                    }
                }
            });
            if let Err(e) = r {
                crate::logln!(
                    "propel-engine serve: volume {} removed; its hibernate snapshots are left to prune: {e}",
                    v.id
                );
            }
        }
        crate::logln!("propel-engine serve: volume {} ({}) removed", v.id, v.label());
        Ok(DeleteVolumeResponse {
            id: v.id,
            instances_removed: users,
        })
    }
}

#[cfg(test)]
mod tests;
