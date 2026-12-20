//! Instances on Linux (root + KVM): the capacity admission every restore runs first, the restore
//! itself and the monitor loop that holds a ready VM — each instance on its own daemon thread —
//! and the cleanup of what a previous daemon left.
//!
//! The restore, in order (spec §6.4): admission ([`Prepared`]: a pooled slot with its netns and
//! bound forwarder, capacity) → forwarder holding (`starting`) → cgroup → UFFD handler
//! (uffd-4k) → `fc-spawner` forks Firecracker → `PUT /snapshot/load` with `resume_vm: true` →
//! two-phase STEP over vsock with host entropy → SLP polled every millisecond on the direct
//! address, and beside it the guest's new random numbers and then its metadata ([`Arrival`]) →
//! forwarder live. Every step's resources live in one [`Held`] guard, so any failure —
//! or the instance's end — releases them in order.

use super::{
    HOLDER_LOCK, ID_PREFIX, RESERVED, Record, Recorder, Reservation, SpawnSpec, anon_bytes,
    hugetlb_anon_pages, is_instance_id, load_body, lock_held, mono_ns, outstanding,
};
use crate::boot::SlotRelease;
use crate::boot::linux::{API_TIMEOUT, CGROUP_DESTROY_TIMEOUT, Held, check_alive, running};
use crate::boot::{boot_failure, ms, retire_sockets, stop_requested};
use crate::fc::api::FcApi;
use crate::fc::cgroup::{self, InstanceCgroup};
use crate::fc::config;
use crate::fc::spawner::{SpawnSpec as FcSpawn, Spawner};
use crate::mc::slp;
use crate::net::forward::Forwarder;
use crate::net::slots::{SLOT_LOCK_DIR, Slot, SlotManager, SlotNet};
use crate::pagesource::{ChunkSource, MappedFile, PageSource};
use crate::setup::RealRunner;
use crate::store::{hot_lock_path, instances_dir};
use crate::uffd::linux::UffdServer;
use crate::{PropelError, Result};
use propel_proto::api::{ClockInfo, InstancePort, InstanceState, MemoryBacking, PortProto, PortRole};
use std::fs::File;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// `PUT /snapshot/load`: Firecracker maps the memory and loads device state (tens of ms).
const LOAD_TIMEOUT: Duration = Duration::from_secs(30);
/// The clock step's whole exchange (connect included).
const STEP_TIMEOUT: Duration = Duration::from_secs(10);
/// The readiness poll: one SLP attempt per millisecond, each connect given up quickly.
const SLP_POLL: Duration = Duration::from_millis(1);
const SLP_CONNECT: Duration = Duration::from_millis(20);
const SLP_TIMEOUT: Duration = Duration::from_millis(500);
/// How often a restoring sandbox's control port is tried.
const GVISOR_CONTROL_RETRY: Duration = Duration::from_millis(2);
/// The metadata push's whole exchange (connect included).
const MDS_TIMEOUT: Duration = Duration::from_secs(10);
/// The random renewal's whole exchange (connect included): the guest's own limit and a margin.
const RENEW_TIMEOUT: Duration = propel_proto::control::RENEW_TIMEOUT.saturating_add(Duration::from_secs(1));
/// How long [`Live::status_json`] gives the server (a loaded one may answer slower).
pub const STATUS_TIMEOUT: Duration = Duration::from_secs(2);
/// How often a ready instance's thread checks its VM and its stop flag.
const MONITOR: Duration = Duration::from_millis(50);
/// How often a ready instance refreshes the UFFD counters in its record.
const STATS_EVERY: Duration = Duration::from_secs(1);

// ---- capacity ---------------------------------------------------------------------------------

/// What a live instance's Firecracker has consumed of its reservation so far: copy-on-write
/// hugepages, or anonymous bytes (a sandbox's: its own cgroup's anon and shmem). 0 when unknown (no
/// pid yet, or `/proc` unreadable), which only ever over-reserves.
pub fn consumed(r: &Reservation) -> u64 {
    match *r {
        Reservation::Hugepages { fc_pid: Some(p), .. } => {
            std::fs::read_to_string(format!("/proc/{p}/numa_maps"))
                .map(|s| hugetlb_anon_pages(&s))
                .unwrap_or(0)
        }
        Reservation::Ram { fc_pid: Some(p), .. } => {
            std::fs::read_to_string(format!("/proc/{p}/smaps_rollup"))
                .map(|s| anon_bytes(&s))
                .unwrap_or(0)
        }
        Reservation::Sandbox { pid: Some(p), .. } => std::fs::read_to_string(format!("/proc/{p}/cgroup"))
            .ok()
            .and_then(|c| {
                let cg = super::sandbox_cgroup(&c)?;
                std::fs::read_to_string(Path::new(cgroup::CGROUP_ROOT).join(cg).join("memory.stat")).ok()
            })
            .map_or(0, |s| super::sandbox_bytes(&s)),
        _ => 0,
    }
}

/// The reservations of every live instance under `root` but those in `except`.
pub fn live_reservations(root: &Path, except: &[&str]) -> Vec<Reservation> {
    let Ok(rd) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    rd.flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| is_instance_id(n) && !except.contains(&n))
        })
        .map(|e| e.path())
        .filter(|d| lock_held(d))
        .filter_map(|d| serde_json::from_slice(&std::fs::read(d.join(RESERVED)).ok()?).ok())
        .collect()
}

/// `(hugepages, ram bytes)` live instances under `root` (but those in `except`) were promised and
/// haven't consumed.
pub fn outstanding_here(root: &Path, except: &[&str]) -> (u64, u64) {
    outstanding(&live_reservations(root, except), &consumed)
}

/// An admitted instance's reservation (`reserved.json`). Dropping it removes the record: the
/// promise is gone, while the pages it was promised stay in the pool for the next spawn (the
/// memory keeper hands them back once nothing has run for a while, or the host is short; a RAM
/// admission that is short without them, `snapshots rm`/`prune` and the daemon's stop do too).
#[derive(Debug)]
pub struct Admission {
    dir: PathBuf,
    res: Reservation,
}

impl Admission {
    /// Records Firecracker's pid, so others read what it has consumed.
    pub fn set_pid(&mut self, pid: u32) {
        self.res = self.res.with_pid(pid);
        let _ = crate::fsx::write_json(&self.dir.join(RESERVED), &self.res, 0o644);
    }

    pub fn reservation(&self) -> Reservation {
        self.res
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.dir.join(RESERVED));
    }
}

fn hot_lock(run_dir: &Path) -> Result<crate::fsx::FileLock> {
    crate::fsx::lock_file(&hot_lock_path(run_dir))
}

/// Hands back grown hugepages that neither a hot file nor a live instance's promise needs,
/// beyond `linger` pages.
pub fn release_pool(run_dir: &Path, linger: u64) {
    if let Ok(_l) = hot_lock(run_dir) {
        let (promised, _) = outstanding_here(&instances_dir(run_dir), &[]);
        crate::hugepool::Pool::host(run_dir).release(promised + linger);
    }
}

/// [`release_pool`], keeping nothing, of at most `most` pages.
pub fn release_up_to(run_dir: &Path, most: u64) {
    if let Ok(_l) = hot_lock(run_dir) {
        let (promised, _) = outstanding_here(&instances_dir(run_dir), &[]);
        crate::hugepool::release_up_to(&crate::hugepool::Pool::host(run_dir), promised, most);
    }
}

/// What [`release_pool`] would hand back now, in pages. Read without the lock: a hint, not a
/// promise.
pub fn spare_pages(run_dir: &Path) -> u64 {
    let pool = crate::hugepool::Pool::host(run_dir);
    if pool.grown() == 0 {
        // Spares reading what every VM has consumed.
        return 0;
    }
    let (promised, _) = outstanding_here(&instances_dir(run_dir), &[]);
    crate::hugepool::spare(&pool, promised)
}

/// Admits instance `id` (directory `dir`) under the host-wide hot-tier lock: its worst case on
/// top of every live instance's unconsumed promise must fit — the 2 MiB pool is grown for it
/// (never past what 4 KiB guests were promised in RAM), RAM is checked against `MemAvailable`,
/// where it is short once the pool handed back what nothing holds — else `capacity_exhausted`.
pub fn admit(run_dir: &Path, dir: &Path, id: &str, res: Reservation) -> Result<Admission> {
    admit_over(run_dir, dir, id, res, &mut None)
}

/// [`admit`], taking over the room `over` held for it ([`hold_room`]): the placeholder goes
/// under the same lock the admission takes, so nothing admitted meanwhile (a build's hot tier,
/// a warm) gets what it held. Taken even when the admission is refused.
pub fn admit_over(
    run_dir: &Path,
    dir: &Path,
    id: &str,
    res: Reservation,
    over: &mut Option<Placeholder>,
) -> Result<Admission> {
    let _l = hot_lock(run_dir)?;
    let root = instances_dir(run_dir);
    let pool = crate::hugepool::Pool::host(run_dir);
    // The held room is the successor's own: not counted against it, yet kept (counted by every
    // other admission) until it is admitted — a refusal, then a wait or a retry, never lets a
    // build, a warm or a spawn take it meanwhile.
    let held = over.as_ref().map(Placeholder::name);
    let except: Vec<&str> = std::iter::once(id).chain(held.as_deref()).collect();
    super::admit_on(&pool, &|| outstanding_here(&root, &except), res)?;
    crate::fsx::write_json(&dir.join(RESERVED), &res, 0o644)?;
    drop(over.take());
    Ok(Admission {
        dir: dir.to_path_buf(),
        res,
    })
}

/// Room reserved ahead of the instances that will take it (a checkpoint's forks): an instance
/// dir of its own, held and recording the reservation, so every other admission counts it
/// until it is dropped — right before those instances admit themselves.
#[derive(Debug)]
pub struct Placeholder {
    dir: PathBuf,
    res: Reservation,
    _lock: crate::fsx::FileLock,
}

impl Placeholder {
    /// Its instance dir's name.
    pub fn name(&self) -> String {
        self.dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// Says what fills the room it holds ([`crate::snapshots::hot::Filler`]): `Some` as a VM starts
    /// in it, so others count only what that VM hasn't taken yet, and `None` again before that VM
    /// ends, for whoever takes the room over. That one waits for the admission under way: one
    /// that read how little the VM had left to take, and then the RAM its end gave back, would
    /// admit against room that is still held.
    pub fn filler(&self, run_dir: &Path) -> impl Fn(Option<Reservation>) + Send + Sync + 'static {
        let (run, path) = (run_dir.to_path_buf(), self.dir.join(RESERVED));
        let whole = self.res;
        move |vm| {
            let _l = match vm {
                Some(_) => None,
                None => hot_lock(&run).ok(),
            };
            let _ = crate::fsx::write_json(&path, &vm.unwrap_or(whole), 0o644);
        }
    }
}

impl Drop for Placeholder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Checks, under the hot-tier lock, that `ram` more bytes of RAM for `what` (where it is short,
/// once the pool handed back what nothing holds) and then `pages` more 2 MiB pages (the pool grown
/// for them, leaving that RAM) fit on top of every live instance's unconsumed promise: a
/// checkpoint's staging copy, hot tier and forks, admitted before it drains anyone. Each of `hold`
/// (the staging copy, each fork's reservation) is then recorded as a [`Placeholder`], under the
/// same lock, until what it was for is done or admits itself.
pub fn check_room(
    run_dir: &Path,
    pages: u64,
    ram: u64,
    what: super::RamUse,
    hold: &[Reservation],
) -> Result<Vec<Placeholder>> {
    let _l = hot_lock(run_dir)?;
    let root = instances_dir(run_dir);
    let pool = crate::hugepool::Pool::host(run_dir);
    super::room_on(&pool, &|| outstanding_here(&root, &[]), pages, ram, what)?;
    hold.iter().map(|res| placeholder(&root, *res)).collect()
}

/// Records `res` for the instance that replaces a live one (a reset's or a checkpoint's
/// successor), before the old one goes: what it held stays promised — counted by every other
/// admission, a build's or a warm's included — until the successor takes it over
/// ([`admit_over`]). No check: it is the old instance's own room.
pub fn hold_room(run_dir: &Path, res: Reservation) -> Result<Placeholder> {
    let _l = hot_lock(run_dir)?;
    hold_room_locked(run_dir, res)
}

/// [`hold_room`] for a caller that already holds `hot.lock` (and admitted `res` under it).
pub fn hold_room_locked(run_dir: &Path, res: Reservation) -> Result<Placeholder> {
    placeholder(&instances_dir(run_dir), res)
}

fn placeholder(root: &Path, res: Reservation) -> Result<Placeholder> {
    let dir = root.join(super::instance_id());
    std::fs::create_dir_all(&dir).map_err(|e| PropelError::io("create", &dir, e))?;
    let lock = match hold_lock(&dir) {
        Ok(l) => l,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(e);
        }
    };
    let p = Placeholder {
        dir,
        res,
        _lock: lock,
    };
    crate::fsx::write_json(&p.dir.join(RESERVED), &res, 0o644)?;
    Ok(p)
}

// ---- restore ----------------------------------------------------------------------------------

/// What an admission granted a restore: a pooled slot (netns built, egress set) with its bound
/// forwarder, and the capacity reservation. Dropped unused, the slot goes back.
pub struct Prepared {
    pub slot: Slot,
    forwarder: Option<Forwarder>,
    release: Option<SlotRelease>,
    pub admission: Option<Admission>,
    /// How long the admission took (its queue included).
    pub admit_ms: f64,
    /// Of that, how long it queued: until the attempt that succeeded began.
    pub queued_ms: f64,
}

impl std::fmt::Debug for Prepared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Prepared")
            .field("slot", &self.slot.n)
            .field("admission", &self.admission)
            .finish_non_exhaustive()
    }
}

impl Prepared {
    pub fn new(slot: Slot, forwarder: Forwarder, release: SlotRelease, admission: Admission) -> Prepared {
        Prepared {
            slot,
            forwarder: Some(forwarder),
            release: Some(release),
            admission: Some(admission),
            admit_ms: 0.0,
            queued_ms: 0.0,
        }
    }

    /// Adds its times to `t` (its queue to what the spawn queued before).
    fn record(&self, t: &mut propel_proto::api::Timings) {
        t.admit = Some(self.admit_ms);
        t.queued = Some(t.queued.unwrap_or_default() + self.queued_ms);
    }
}

impl Drop for Prepared {
    fn drop(&mut self) {
        self.admission.take();
        if let Some(release) = self.release.take() {
            release(self.forwarder.take());
        }
    }
}

/// A restored VM and everything it holds.
#[derive(Debug)]
pub struct Live {
    held: Held,
    record: Record,
    recorder: Recorder,
    pid: u32,
    direct: SocketAddr,
    t_load: Instant,
    t_stepped: Instant,
    targets: Vec<Option<SocketAddr>>,
    /// From the clock step (a cold boot: `InstanceStart`) to the first SLP answer.
    ready_timeout: Duration,
    /// What a restored guest is being given since its clock step. `None` for a cold boot: nothing
    /// in it repeats a snapshot's numbers, and it gets its metadata once the server answers.
    arrival: Option<Arrival>,
}

/// A boot-style failure (with the logs' tails) relabelled for an instance by `as_kind`;
/// `infra_kvm_entry_failed` and every other code stay as they are.
fn relabel(e: PropelError, as_kind: fn(String, Vec<String>) -> PropelError) -> PropelError {
    match e {
        PropelError::BootFailed { message, log_tail } => as_kind(message, log_tail),
        other => other,
    }
}

fn restore_failed(message: String, log_tail: Vec<String>) -> PropelError {
    PropelError::RestoreFailed { message, log_tail }
}

fn guest_crashed(message: String, log_tail: Vec<String>) -> PropelError {
    PropelError::GuestCrashed { message, log_tail }
}

/// `boot_failure` (the logs' tails; `KVM_EXIT_FAIL_ENTRY` in `fc.log` is the retryable
/// `infra_kvm_entry_failed`) as `restore_failed`.
fn restore_failure(message: String, dir: &Path) -> PropelError {
    relabel(boot_failure(message, dir, &[]), restore_failed)
}

/// Fails once the VM died (checked first: its exit explains a handler that lost its memory), its
/// UFFD handler stopped serving, or a stop was requested.
fn check_restoring(held: &Held, pid: u32, what: &str) -> Result<()> {
    check_alive(pid, &held.dir, what, &[]).map_err(|e| relabel(e, restore_failed))?;
    match held.uffd.as_ref().and_then(UffdServer::failed) {
        Some(why) => Err(remote_cause(held)
            .unwrap_or_else(|| restore_failure(format!("the UFFD handler failed {what}: {why}"), &held.dir))),
        None => Ok(()),
    }
}

/// The page source's `remote_fetch_failed` behind a failed UFFD handler: it names the chunk,
/// which explains the VM's end better than the handler's stop.
fn remote_cause(held: &Held) -> Option<PropelError> {
    held.uffd
        .as_ref()
        .and_then(UffdServer::cause)
        .filter(|e| e.code() == propel_proto::ErrorCode::RemoteFetchFailed)
}

/// What a restored guest is given while its server comes back, on a thread of its own: new random
/// numbers, then who it is now. In this order, since the metadata wakes plugins that may draw
/// numbers. [`Live::await_ready`] lets no client in before both are there.
#[derive(Debug)]
struct Arrival {
    thread: std::thread::JoinHandle<(Option<f64>, Result<u64>)>,
    cancel: CancelOnDrop,
}

/// Ends an [`Arrival`] whose restore is over. A retry boots another VM behind the same `v.sock`,
/// which must not get this one's metadata, nor any before its own random numbers.
///
/// Nobody joins the thread: what it has connected to by then is the old VM, and it looks at the
/// flag after each connect.
#[derive(Debug, Default)]
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl CancelOnDrop {
    /// An error once this was dropped.
    fn check(&self) -> impl Fn() -> Result<()> + Clone + Send + 'static {
        let over = self.0.clone();
        move || match over.load(Ordering::SeqCst) {
            true => Err(PropelError::Internal("the restore is over".into())),
            false => Ok(()),
        }
    }
}

impl Arrival {
    fn start(dir: &Path, spec: &SpawnSpec, record: &Record) -> Result<Arrival> {
        let renew = spec.inject_entropy.then(|| {
            let timeout = RENEW_TIMEOUT.min(Duration::from_millis(spec.timeout_ms));
            (dir.join(config::VSOCK_UDS), spec.id.clone(), timeout)
        });
        let cancel = CancelOnDrop::default();
        let check = cancel.check();
        let push = mds_push(dir, spec, record, check.clone());
        std::thread::Builder::new()
            .name("arrival".into())
            .spawn(move || {
                (
                    renew.map(|(uds, id, timeout)| renew_random(&uds, &id, timeout, check)),
                    push(),
                )
            })
            .map(|thread| Arrival { thread, cancel })
            .map_err(|e| PropelError::Internal(format!("spawn the arrival thread: {e}")))
    }
}

/// The metadata service's state ([`crate::vsock::mds_set`]) at `spec.metadata_version`, ready to be
/// pushed; the push answers the version. An error from `abort` ends it.
fn mds_push(
    dir: &Path,
    spec: &SpawnSpec,
    record: &Record,
    abort: impl Fn() -> Result<()> + Send + 'static,
) -> impl FnOnce() -> Result<u64> + Send + 'static {
    let uds = dir.join(config::VSOCK_UDS);
    let version = spec.metadata_version.max(1);
    let (instance, metadata) = (record.mds_instance(), record.metadata_or_empty());
    move || crate::vsock::mds_set(&uds, version, instance, metadata, MDS_TIMEOUT, abort).map(|_| version)
}

/// Has the guest's JVM renew its random generators ([`crate::vsock::renew_random`]), which go on
/// from the snapshot's state, the same in every clone; how long that took. A server that can't is
/// logged and goes on: it only shares its random numbers with its siblings.
fn renew_random(uds: &Path, id: &str, timeout: Duration, abort: impl Fn() -> Result<()>) -> f64 {
    let t = Instant::now();
    match crate::vsock::renew_random(uds, timeout, &abort) {
        Ok(r) if matches!(r.server.as_str(), "renewed" | "queued" | "none") => {}
        Ok(r) => crate::logln!("instance {id}: Minecraft's random generators: {}", r.server),
        Err(_) if abort().is_err() => {} // Its VM is gone, and what ended it is reported.
        Err(e) => crate::logln!("instance {id}: its random numbers may repeat the snapshot's: {e}"),
    }
    ms(t.elapsed())
}

/// Restores `spec` in the slot `p` grants, up to the clock step; [`Live::await_ready`] finishes
/// it. A stop (this thread's cancel flag, or the daemon's shutdown) ends it at the next step.
pub fn restore(spec: &SpawnSpec, dir: &Path, recorder: &Recorder, mut p: Prepared) -> Result<Live> {
    let timeout = Duration::from_millis(spec.timeout_ms);
    let slot = p.slot;
    let forwarder = p.forwarder.take().expect("a fresh admission holds its forwarder");
    let release = p.release.take().expect("a fresh admission holds its slot");
    let mut held = Held::leased(slot, dir.to_path_buf(), release);
    // Clients wait (not refused) until the guest answers an SLP.
    forwarder.starting(Instant::now() + API_TIMEOUT + LOAD_TIMEOUT + timeout);
    held.forwarder = Some(forwarder);
    held.admission = p.admission.take();
    let mut record = recorder.get();
    record.instance.slot = Some(u32::from(slot.n));
    p.record(&mut record.instance.timings_ms);
    recorder.put(&record);
    crate::boot::stop_checkpoint("before the restore")?;

    let fc_log = dir.join(config::FC_LOG);
    File::create(&fc_log).map_err(|e| PropelError::io("create", &fc_log, e))?;
    let serial_path = dir.join(config::SERIAL_LOG);
    let serial = File::create(&serial_path).map_err(|e| PropelError::io("create", &serial_path, e))?;
    if spec.cgroup {
        held.cgroup = InstanceCgroup::create(Path::new(cgroup::CGROUP_ROOT), &spec.id).ok();
    }
    if let Some(g) = &spec.gvisor {
        return restore_gvisor(spec, g, held, record, recorder, serial, timeout);
    }
    if let Some(disk) = &spec.volume_disk {
        link_volume(dir, disk)?;
    }
    if spec.memory_backing == MemoryBacking::Uffd4k {
        // A durable wake pages its memory straight out of the disk tier's chunks: nothing of an
        // asleep instance stays in RAM.
        // A lazy remote restore's source was opened before the fork (`spec.pages`).
        let source: Arc<dyn PageSource> = match (&spec.pages, &spec.chunks) {
            (Some(p), _) => p.source.clone(),
            (None, Some(chunks)) => Arc::new(ChunkSource::open(chunks)?),
            (None, None) => Arc::new(MappedFile::open(&spec.hot)?),
        };
        held.uffd = Some(UffdServer::start(
            &dir.join(crate::uffd::SOCKET),
            source,
            API_TIMEOUT + LOAD_TIMEOUT,
        )?);
    }

    let spawner = Spawner::start().map_err(|e| PropelError::Internal(format!("fc-spawner: {e}")))?;
    let child = spawner
        .spawn(FcSpawn {
            exe: spec.firecracker.clone(),
            args: config::args(),
            cwd: dir.to_path_buf(),
            netns: Some(slot.netns_path()),
            cgroup: held.cgroup.as_ref().map(|c| c.path.clone()),
            output: Some(serial),
        })
        .map_err(|e| PropelError::Internal(format!("spawn firecracker: {e}")))?;
    held.spawner = Some(spawner);
    let pid = child.id();
    held.child = Some(child);
    if let Some(a) = held.admission.as_mut() {
        a.set_pid(pid);
    }
    record.instance.pid = Some(pid);
    recorder.put(&record);

    let api = FcApi::new(&dir.join(config::API_SOCK), API_TIMEOUT);
    let spawn = api
        .wait_listening(API_TIMEOUT, || running(pid) && !stop_requested())
        .map_err(|m| {
            // A stop, or a VM that died, explains the wait's end better than the wait itself.
            check_restoring(&held, pid, "before the snapshot load")
                .err()
                .unwrap_or_else(|| restore_failure(m, dir))
        })?;

    let t_load = Instant::now();
    FcApi::new(&dir.join(config::API_SOCK), LOAD_TIMEOUT)
        .put(
            "/snapshot/load",
            &load_body(&spec.vmstate, spec.memory_backing, &spec.hot),
        )
        // Firecracker touches guest memory while it loads (device state): a remote chunk that
        // couldn't be fetched fails the load, and is the reason, not the load's EAGAIN.
        .map_err(|e| remote_cause(&held).unwrap_or_else(|| restore_failure(e.to_string(), dir)))?;
    let load = t_load.elapsed();
    check_restoring(&held, pid, "during the snapshot load")?;

    let t_step = Instant::now();
    let step = crate::vsock::step_clock(
        &dir.join(config::VSOCK_UDS),
        crate::vsock::GuestClock::new(spec.clock_from, spec.clock_offset_ms),
        spec.inject_entropy,
        STEP_TIMEOUT,
    )
    .map_err(|e| {
        // A dead VM explains a failed step better than the step's own error. Firecracker
        // closes the vsock as it exits, before it is reaped: `fc.log` may already name a
        // KVM_EXIT_FAIL_ENTRY (retryable) while its pid still runs.
        check_restoring(&held, pid, "during the clock step")
            .err()
            .unwrap_or_else(|| match restore_failure(e.to_string(), dir) {
                k @ PropelError::InfraKvmEntryFailed { .. } => k,
                _ => e,
            })
    })?;
    let t_stepped = Instant::now();
    let arrival = Arrival::start(dir, spec, &record)?;

    let (direct, _) = slot.game();
    let ports = ports_of(spec, &slot);
    let targets = spec
        .ports
        .iter()
        .map(|&g| Some(SocketAddr::from(slot.direct(g))))
        .collect();
    record.instance.ports = ports;
    record.instance.clock = Some(ClockInfo {
        offset_ms: step.offset_ns / 1_000_000,
        from: spec.clock_from,
        target_ns: step.target_ns,
        guest_wall_delta_ms: step.guest_wall_delta_ns / 1_000_000,
        steps: step.steps,
        rng_injected: step.rng_injected,
        first_delta_ms: Some(step.first_delta_ns as f64 / 1e6),
        ur0: Some(hex::encode(step.first.ur0)),
    });
    let t = &mut record.instance.timings_ms;
    t.vmm_spawn = Some(ms(spawn));
    t.load = Some(ms(load));
    t.step = Some(ms(t_stepped - t_step));
    recorder.put(&record);
    Ok(Live {
        held,
        record,
        recorder: recorder.clone(),
        pid,
        direct: direct.into(),
        t_load,
        t_stepped,
        targets,
        ready_timeout: timeout,
        arrival: Some(arrival),
    })
}

/// [`restore`] on gVisor: the sandbox netns rebuilt, the restore's image dir (hard links into
/// the hot tier), then `runsc restore --background=false` in the foreground; it is restored
/// once its guest's control port answers (every page is loaded by then). No clock step: a
/// sandbox's clock is the host's.
fn restore_gvisor(
    spec: &SpawnSpec,
    g: &super::GvisorRestore,
    mut held: Held,
    mut record: super::Record,
    recorder: &Recorder,
    serial: File,
    timeout: Duration,
) -> Result<Live> {
    let dir = held.dir.clone();
    let slot = held.slot;
    let sb = crate::gvisor::SandboxSpec {
        id: spec.id.clone(),
        dir: dir.clone(),
        root: g.root.clone(),
        server_bind: None,
        mode: propel_proto::guest::GuestMode::Run,
        vcpus: g.vcpus,
        mem_mib: spec.mem_mib,
        run_mib: g.run_mib,
        tmp_mib: g.tmp_mib,
        slot: slot.n,
        cgroup: held.cgroup.as_ref().map(|c| c.path.clone()),
    };
    let mut sandbox = crate::gvisor::linux::Sandbox::prepare(&g.runsc, &sb, &slot)?;
    sandbox.image = Some(g.image_dir.clone());
    held.sandbox = Some(sandbox);
    crate::gvisor::linux::restore_image(&g.image_dir, &spec.vmstate, &g.pages_meta, &spec.hot)?;

    let spawner = Spawner::start().map_err(|e| PropelError::Internal(format!("fc-spawner: {e}")))?;
    let t_load = Instant::now();
    let child = spawner
        .spawn(FcSpawn {
            exe: g.runsc.clone(),
            args: sb.restore_args(&g.image_dir),
            cwd: dir.clone(),
            netns: None,
            cgroup: held.cgroup.as_ref().map(|c| c.path.clone()),
            output: Some(serial),
        })
        .map_err(|e| PropelError::Internal(format!("spawn runsc: {e}")))?;
    held.spawner = Some(spawner);
    let pid = child.id();
    held.child = Some(child);
    if let Some(a) = held.admission.as_mut() {
        a.set_pid(pid);
    }
    record.instance.pid = Some(pid);
    recorder.put(&record);

    let restored = crate::vsock::connect_with(
        &dir.join(config::VSOCK_UDS),
        propel_proto::vsock::CONTROL_PORT,
        API_TIMEOUT + LOAD_TIMEOUT,
        GVISOR_CONTROL_RETRY,
        || check_restoring(&held, pid, "during the restore"),
    )
    .map_err(|e| match e {
        PropelError::Timeout { .. } => {
            restore_failure(format!("the restored guest never answered: {e}"), &dir)
        }
        other => other,
    })?;
    drop(restored);
    let load = t_load.elapsed();
    let t_stepped = Instant::now();
    let arrival = Arrival::start(&dir, spec, &record)?;

    let (direct, _) = slot.game();
    record.instance.ports = ports_of(spec, &slot);
    let t = &mut record.instance.timings_ms;
    t.vmm_spawn = Some(0.0);
    t.load = Some(ms(load));
    recorder.put(&record);
    let targets = spec
        .ports
        .iter()
        .map(|&p| Some(SocketAddr::from(slot.direct(p))))
        .collect();
    Ok(Live {
        held,
        record,
        recorder: recorder.clone(),
        pid,
        direct: direct.into(),
        t_load,
        t_stepped,
        targets,
        ready_timeout: timeout,
        arrival: Some(arrival),
    })
}

/// How a held instance ended.
#[derive(Debug)]
pub enum Ended {
    /// Stopped (killed, or the daemon is shutting down): everything released.
    Stopped,
    /// Its VM exited or its UFFD handler failed: the record says `crashed`, with the logs' tails.
    Crashed(Box<Record>),
    /// [`Live::hold_until`]'s `interrupt` said so: the VM still runs, handed back.
    Interrupted(Box<Live>),
}

/// Links the volume's `disk` as the instance dir's `vol.ext4`, the relative drive path a
/// durable VM's server drive names (in its config and so in its vmstate).
pub fn link_volume(dir: &Path, disk: &Path) -> Result<()> {
    let link = dir.join(propel_proto::guest::VOLUME_DRIVE);
    crate::fsx::remove_any(&link)?;
    std::os::unix::fs::symlink(disk, &link).map_err(|e| PropelError::io("link", &link, e))
}

/// The host half of a durable cold boot: the runtime's kernel and root filesystem.
#[derive(Debug, Clone)]
pub struct ColdBoot {
    pub kernel: PathBuf,
    pub rootfs: PathBuf,
    pub vcpus: u32,
}

pub use crate::durable::COLD_BOOT_READY;

/// Boots volume-backed `spec` from scratch in the slot `p` grants (`propel.mode=durable`: the
/// volume, linked as `vol.ext4`, is the server dir), up to `InstanceStart`;
/// [`Live::await_ready`] finishes it. No clock step: the guest booted with the host's clock.
pub fn cold_boot(
    spec: &SpawnSpec,
    boot: &ColdBoot,
    dir: &Path,
    recorder: &Recorder,
    mut p: Prepared,
) -> Result<Live> {
    let disk = spec
        .volume_disk
        .as_ref()
        .ok_or_else(|| PropelError::Internal("a durable cold boot without a volume".into()))?;
    let timeout = Duration::from_millis(spec.timeout_ms).max(COLD_BOOT_READY);
    let slot = p.slot;
    let forwarder = p.forwarder.take().expect("a fresh admission holds its forwarder");
    let release = p.release.take().expect("a fresh admission holds its slot");
    let mut held = Held::leased(slot, dir.to_path_buf(), release);
    forwarder.starting(Instant::now() + API_TIMEOUT + timeout);
    held.forwarder = Some(forwarder);
    held.admission = p.admission.take();
    let mut record = recorder.get();
    record.instance.slot = Some(u32::from(slot.n));
    p.record(&mut record.instance.timings_ms);
    recorder.put(&record);
    crate::boot::stop_checkpoint("before the boot")?;

    let fc_log = dir.join(config::FC_LOG);
    File::create(&fc_log).map_err(|e| PropelError::io("create", &fc_log, e))?;
    let serial_path = dir.join(config::SERIAL_LOG);
    let serial = File::create(&serial_path).map_err(|e| PropelError::io("create", &serial_path, e))?;
    link_volume(dir, disk)?;
    if spec.cgroup {
        held.cgroup = InstanceCgroup::create(Path::new(cgroup::CGROUP_ROOT), &spec.id).ok();
    }
    let spawner = Spawner::start().map_err(|e| PropelError::Internal(format!("fc-spawner: {e}")))?;
    let child = spawner
        .spawn(FcSpawn {
            exe: spec.firecracker.clone(),
            args: config::args(),
            cwd: dir.to_path_buf(),
            netns: Some(slot.netns_path()),
            cgroup: held.cgroup.as_ref().map(|c| c.path.clone()),
            output: Some(serial),
        })
        .map_err(|e| PropelError::Internal(format!("spawn firecracker: {e}")))?;
    held.spawner = Some(spawner);
    let pid = child.id();
    held.child = Some(child);
    if let Some(a) = held.admission.as_mut() {
        a.set_pid(pid);
    }
    record.instance.pid = Some(pid);
    recorder.put(&record);
    let api = FcApi::new(&dir.join(config::API_SOCK), API_TIMEOUT);
    let spawn = api
        .wait_listening(API_TIMEOUT, || running(pid) && !stop_requested())
        .map_err(|m| {
            check_alive(pid, dir, "before the boot", &[])
                .err()
                .unwrap_or_else(|| boot_failure(m, dir, &[]))
        })?;
    let cfg = config::BootConfig {
        kernel: boot.kernel.clone(),
        rootfs: boot.rootfs.clone(),
        server: PathBuf::from(propel_proto::guest::VOLUME_DRIVE),
        mode: propel_proto::guest::GuestMode::Durable,
        vcpus: boot.vcpus,
        mem_mib: spec.mem_mib,
        fast_boot: false,
    };
    let t_load = Instant::now();
    for c in cfg.calls() {
        api.put(c.path, &c.body)
            .map_err(|e| boot_failure(format!("{}: {e}", c.path), dir, &[]))?;
    }
    let (direct, _) = slot.game();
    record.instance.ports = ports_of(spec, &slot);
    record.instance.timings_ms.vmm_spawn = Some(ms(spawn));
    record.instance.timings_ms.load = Some(ms(t_load.elapsed()));
    recorder.put(&record);
    let targets = spec
        .ports
        .iter()
        .map(|&g| Some(SocketAddr::from(slot.direct(g))))
        .collect();
    Ok(Live {
        held,
        record,
        recorder: recorder.clone(),
        pid,
        direct: direct.into(),
        t_load,
        t_stepped: Instant::now(),
        targets,
        ready_timeout: timeout,
        arrival: None,
    })
}

fn ports_of(spec: &SpawnSpec, slot: &Slot) -> Vec<InstancePort> {
    spec.ports
        .iter()
        .zip(0u16..)
        .map(|(&g, i)| InstancePort {
            guest: g,
            proto: PortProto::Tcp,
            role: (i == 0).then_some(PortRole::Game),
            host: Some(format!("127.0.0.1:{}", slot.host_port(i))),
            direct: Some(slot.direct(g).to_string()),
        })
        .collect()
}

impl Live {
    /// The record as of now.
    pub fn record(&self) -> &Record {
        &self.record
    }

    /// Polls SLP on the direct address every millisecond until Paper answers, waits for the
    /// guest's [`Arrival`], then opens the forwarder: `ready`.
    pub fn await_ready(&mut self, spec: &SpawnSpec) -> Result<()> {
        let deadline = self.t_stepped + self.ready_timeout;
        loop {
            check_restoring(&self.held, self.pid, "before the server answered")?;
            if slp::ping_with(self.direct, SLP_CONNECT, SLP_TIMEOUT).is_ok() {
                break;
            }
            if Instant::now() >= deadline {
                return Err(restore_failure(
                    format!(
                        "no SLP answer on {} within {} ms of the clock step",
                        self.direct,
                        self.ready_timeout.as_millis()
                    ),
                    &self.held.dir,
                ));
            }
            std::thread::sleep(SLP_POLL);
        }
        self.arrive(spec)?;
        let now = Instant::now();
        if let Some(f) = &self.held.forwarder {
            f.live(self.targets.clone());
        }
        let t = &mut self.record.instance.timings_ms;
        t.slp = Some(ms(now - self.t_stepped));
        t.load_to_slp = Some(ms(now - self.t_load));
        t.api_to_ready = Some((mono_ns() - spec.started_mono_ns) as f64 / 1e6);
        self.record.instance.state = InstanceState::Ready;
        self.refresh_stats();
        self.record = self.recorder.put(&self.record);
        Ok(())
    }

    /// Waits for what the guest must have before any client is let in ([`Arrival`]), and records
    /// it. A guest that doesn't take its metadata fails the restore: a clone answering with its
    /// snapshot's (or another instance's) identity is worse than no clone.
    fn arrive(&mut self, spec: &SpawnSpec) -> Result<()> {
        const WHAT: &str = "before the guest had its metadata";
        let pushed = match self.arrival.take() {
            None => mds_push(&self.held.dir, spec, &self.record, || Ok(()))(),
            Some(Arrival { thread, cancel }) => {
                while !thread.is_finished() {
                    check_restoring(&self.held, self.pid, WHAT)?;
                    std::thread::sleep(SLP_POLL);
                }
                let (renew, pushed) = thread
                    .join()
                    .map_err(|_| PropelError::Internal("the arrival thread panicked".into()))?;
                drop(cancel);
                self.record.instance.timings_ms.renew = renew;
                pushed
            }
        };
        let version = pushed.map_err(|e| {
            check_restoring(&self.held, self.pid, WHAT)
                .err()
                .unwrap_or_else(|| restore_failure(format!("the metadata push failed: {e}"), &self.held.dir))
        })?;
        self.record.metadata_version = version;
        self.recorder.set_mds(self.record.metadata.clone(), version);
        Ok(())
    }

    fn refresh_stats(&mut self) -> bool {
        let Some(u) = &self.held.uffd else {
            return false;
        };
        if self.record.instance.uffd.as_ref().is_some_and(|s| {
            s.demand_faults == u.demand_faults()
                && s.remote
                    .as_ref()
                    .or(s.disk.as_ref())
                    .is_none_or(|c| c.bytes_before_login.is_some() || self.first_joined().is_none())
        }) {
            return false;
        }
        let s = Some(u.stats(self.first_joined()));
        let changed = s != self.record.instance.uffd;
        self.record.instance.uffd = s;
        changed
    }

    /// Marks a restored instance that never became ready `failed` with `e`, and releases it.
    pub fn fail(mut self, e: &PropelError) -> Record {
        self.record.instance.state = InstanceState::Failed;
        self.record.instance.error = Some(e.to_object());
        self.record = self.recorder.put(&self.record);
        drop(self.held);
        self.record
    }

    /// Holds the VM until a stop or its end. A stop releases everything (`killing`, then gone);
    /// a crash is recorded (`crashed`, with the logs' tails) and released.
    pub fn hold(self) -> Ended {
        self.hold_until(&|tick| {
            std::thread::sleep(tick);
            false
        })
    }

    /// [`Live::hold`], also handing the live VM back once `wait` returns `true`. `wait` is the
    /// pause between two checks of the stop flag and the VM's health: it blocks for the tick it is
    /// given, or until it has a reason to return `true` (both are checked once more before the VM
    /// is handed back).
    pub fn hold_until(mut self, wait: &dyn Fn(Duration) -> bool) -> Ended {
        let mut last_stats = Instant::now();
        let mut interrupted = false;
        loop {
            if stop_requested() {
                self.record.instance.state = InstanceState::Killing;
                self.record = self.recorder.put(&self.record);
                drop(self.held);
                return Ended::Stopped;
            }
            let exited = self.held.child.as_mut().and_then(|c| c.try_wait().ok().flatten());
            let uffd_failed = self.held.uffd.as_ref().and_then(UffdServer::failed);
            if exited.is_some() || uffd_failed.is_some() {
                let why = match (exited, uffd_failed) {
                    (Some(st), _) => {
                        format!("{} exited ({st})", crate::boot::linux::vmm_name(&self.held.dir))
                    }
                    (None, Some(e)) => format!("the UFFD handler failed: {e}"),
                    (None, None) => unreachable!(),
                };
                let e = remote_cause(&self.held)
                    .unwrap_or_else(|| relabel(boot_failure(why, &self.held.dir, &[]), guest_crashed));
                self.refresh_stats();
                self.record.instance.state = InstanceState::Crashed;
                self.record.instance.error = Some(e.to_object());
                self.record = self.recorder.put(&self.record);
                drop(self.held);
                return Ended::Crashed(Box::new(self.record));
            }
            if last_stats.elapsed() >= STATS_EVERY {
                last_stats = Instant::now();
                if self.refresh_stats() {
                    self.record = self.recorder.put(&self.record);
                }
            }
            if interrupted {
                return Ended::Interrupted(Box::new(self));
            }
            interrupted = wait(MONITOR);
        }
    }

    /// The record as of now, mutable (the caller [`Live::save`]s it).
    pub fn record_mut(&mut self) -> &mut Record {
        &mut self.record
    }

    /// Writes the record through the recorder (and takes back its metadata).
    pub fn save(&mut self) {
        self.record = self.recorder.put(&self.record);
    }

    /// The instance's `v.sock` (control on 52).
    pub fn vsock(&self) -> PathBuf {
        self.held.dir.join(config::VSOCK_UDS)
    }

    /// Its Firecracker's pid.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// When the first player joined it (its forwarder's [`crate::net::forward::JOINED_AFTER`]).
    fn first_joined(&self) -> Option<Instant> {
        self.held
            .forwarder
            .as_ref()
            .and_then(|f| f.handle().first_joined())
    }

    /// The players its slot's forwarder has spliced in.
    pub fn players(&self) -> Vec<crate::net::forward::ConnectedPlayer> {
        self.held
            .forwarder
            .as_ref()
            .map(|f| f.handle().players())
            .unwrap_or_default()
    }

    /// The status JSON the server answers SLP with right now (`None` when it doesn't in
    /// [`STATUS_TIMEOUT`]): what its wake-on-join gateway serves once it sleeps.
    pub fn status_json(&self) -> Option<serde_json::Value> {
        slp::status_json(self.direct, STATUS_TIMEOUT).ok()
    }

    /// Holds new connections (they wait, unrefused) until `until`.
    pub fn hold_clients(&self, until: Instant) {
        if let Some(f) = &self.held.forwarder {
            f.starting(until);
        }
    }

    /// Lets clients through to the guest again.
    pub fn open_clients(&self) {
        if let Some(f) = &self.held.forwarder {
            f.live(self.targets.clone());
        }
    }

    /// The VM, as the typestate sees it: it can be paused (then only snapshotted or killed) or
    /// killed, never resumed.
    pub fn into_vm(self, mem_mib: u32) -> Box<dyn crate::vm::RunningVm> {
        let handle = crate::vm::VmHandle {
            id: self.record.instance.id.clone(),
            dir: self.held.dir.clone(),
            pid: self.pid,
            slot: self.held.slot.n,
            direct: self.direct,
            log_offset: self.record.instance.log_offset.unwrap_or(0),
            boot_ms: 0.0,
            paper_done_secs: None,
            slp: None,
        };
        Box::new(LiveVm {
            live: self,
            handle,
            mem_mib,
        })
    }
}

/// A held VM under the [`crate::vm`] typestate.
#[derive(Debug)]
struct LiveVm {
    live: Live,
    handle: crate::vm::VmHandle,
    mem_mib: u32,
}

#[derive(Debug)]
struct LivePaused {
    vm: LiveVm,
    pause_ms: f64,
}

/// SIGKILLs and reaps `live`'s VM and releases everything it held.
fn kill_live(mut live: Live) -> crate::vm::Exited {
    let st = live.held.child.take().and_then(|mut c| {
        let _ = c.kill();
        c.wait().ok()
    });
    drop(live.held);
    st.map_or_else(crate::vm::Exited::default, crate::vm::Exited::from_status)
}

impl crate::vm::RunningVm for LiveVm {
    fn handle(&self) -> &crate::vm::VmHandle {
        &self.handle
    }

    fn pause(self: Box<Self>) -> Result<Box<dyn crate::vm::PausedVm>> {
        let t = Instant::now();
        let dir = self.handle.dir.clone();
        let paused = match &self.live.held.sandbox {
            Some(sb) => sb.pause(),
            None => FcApi::new(&dir.join(config::API_SOCK), API_TIMEOUT)
                .pause()
                .map_err(|e| PropelError::Internal(e.to_string())),
        };
        if let Err(e) = paused {
            let err = boot_failure(format!("pause: {}", e.bare_message()), &dir, &[]);
            kill_live(self.live);
            return Err(err);
        }
        Ok(Box::new(LivePaused {
            vm: *self,
            pause_ms: ms(t.elapsed()),
        }))
    }

    fn kill(self: Box<Self>) -> Result<crate::vm::Exited> {
        Ok(kill_live(self.live))
    }
}

impl crate::vm::PausedVm for LivePaused {
    fn handle(&self) -> &crate::vm::VmHandle {
        &self.vm.handle
    }

    fn pause_ms(&self) -> f64 {
        self.pause_ms
    }

    fn snapshot_and_kill(
        self: Box<Self>,
        dst: &crate::vm::StagingDir,
        dumped: &mut dyn FnMut(),
    ) -> Result<(crate::vm::SnapshotFiles, crate::vm::Exited)> {
        let dir = self.vm.handle.dir.clone();
        let created = crate::boot::linux::snapshot_held(&self.vm.live.held, dst, self.vm.mem_mib)
            .inspect(|_| dumped())
            .map_err(|e| boot_failure(e.bare_message(), &dir, &[]));
        let ex = kill_live(self.vm.live);
        Ok((created?, ex))
    }

    fn kill(self: Box<Self>) -> Result<crate::vm::Exited> {
        Ok(kill_live(self.vm.live))
    }
}

/// Takes `dir/holder.lock` for an instance's whole life: held = live, for every reader of the
/// instance directories (snapshot `rm`/`prune` dependents, capacity accounting).
pub fn hold_lock(dir: &Path) -> Result<crate::fsx::FileLock> {
    crate::fsx::try_lock_file(&dir.join(HOLDER_LOCK))?.ok_or_else(|| PropelError::InUse {
        kind: "instance".into(),
        id: dir.display().to_string(),
        dependents: vec!["another daemon".into()],
    })
}

// ---- cleanup ----------------------------------------------------------------------------------

/// The process names an instance's VMM runs as: Firecracker, or the foreground `runsc` whose
/// sandbox and gofer die with it (PDEATHSIG).
const VMM_COMMS: [&str; 2] = ["firecracker", "runsc"];

fn is_vmm(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|c| VMM_COMMS.contains(&c.trim()))
}

/// Whether `pid` is a Firecracker (or `runsc`) running in `dir` (its cwd), not a recycled pid —
/// possibly another instance's.
fn is_firecracker_of(pid: u32, dir: &Path) -> bool {
    running(pid) && is_vmm(pid) && std::fs::read_link(format!("/proc/{pid}/cwd")).is_ok_and(|cwd| cwd == dir)
}

/// Every process named `firecracker` (or `runsc`) whose cwd is under `root` (reconcile: a
/// previous daemon's VMs or sandboxes that outlived it, their cgroup gone or never made).
pub fn stray_firecrackers(root: &Path) -> Vec<u32> {
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    rd.flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter(|&pid| {
            is_vmm(pid)
                && std::fs::read_link(format!("/proc/{pid}/cwd")).is_ok_and(|cwd| cwd.starts_with(root))
        })
        .collect()
}

/// Removes what an instance whose owner died left: its Firecracker (PDEATHSIG normally got
/// it), slot netns (when nobody holds the slot), cgroup, sockets, reservation and directory.
/// Returns how many processes it had to kill.
pub fn cleanup(dir: &Path) -> u32 {
    let mut killed = 0;
    if let Some(r) = super::read_record(dir) {
        if let Some(pid) = r.instance.pid
            && is_firecracker_of(pid, dir)
        {
            // SAFETY: SIGKILL to the instance's own Firecracker.
            unsafe { libc::kill(pid as i32, libc::SIGKILL) };
            killed += 1;
        }
        let net = SlotNet::default();
        if let Some(slot) = r.instance.slot.and_then(|n| net.slot(n as u16).ok())
            && let Ok(_l) = slot.lock(Path::new(SLOT_LOCK_DIR))
        {
            SlotManager {
                net,
                runner: &RealRunner,
            }
            .teardown(&slot);
        }
    }
    if let Some(id) = dir
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| n.starts_with(ID_PREFIX))
    {
        let cg = InstanceCgroup::of(Path::new(cgroup::CGROUP_ROOT), id);
        if cg.path.is_dir() {
            killed += u32::try_from(cg.procs().len()).unwrap_or(0);
            let _ = cg.destroy(CGROUP_DESTROY_TIMEOUT);
        }
    }
    retire_sockets(dir);
    let _ = std::fs::remove_dir_all(dir);
    killed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dropped_arrival_is_cancelled() {
        let cancel = CancelOnDrop::default();
        let check = cancel.check();
        assert!(check().is_ok());
        let arrival = Arrival {
            thread: std::thread::spawn(|| (None, Ok(1))),
            cancel,
        };
        assert!(check().is_ok());
        drop(arrival);
        assert!(check().unwrap_err().to_string().contains("the restore is over"));
    }

    #[test]
    fn a_held_room_counts_until_its_successor_takes_it_over() {
        let run = tempfile::tempdir().unwrap();
        let root = instances_dir(run.path());
        std::fs::create_dir_all(&root).unwrap();
        let res = Reservation::Ram {
            bytes: 1 << 20,
            fc_pid: None,
        };
        let held = hold_room(run.path(), res).unwrap();
        // Counted by everyone else, as the instance it replaces was.
        assert_eq!(outstanding_here(&root, &[]), (0, 1 << 20));
        let id = super::super::instance_id();
        let dir = root.join(&id);
        std::fs::create_dir_all(&dir).unwrap();
        let _holder = hold_lock(&dir).unwrap();
        let mut over = Some(held);
        let a = admit_over(run.path(), &dir, &id, res, &mut over).unwrap();
        // Handed over: the placeholder is gone, the successor's own reservation counts once.
        assert!(over.is_none());
        assert_eq!(outstanding_here(&root, &[]), (0, 1 << 20));
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        drop(a);
        assert_eq!(outstanding_here(&root, &[]), (0, 0));
        // A plain admission takes nothing over.
        let a = admit(run.path(), &dir, &id, res).unwrap();
        assert_eq!(a.reservation(), res);
    }

    /// What a build's VM has taken of its room isn't promised any more, and all of it is again
    /// once the VM is about to go.
    #[test]
    fn a_held_room_counts_what_its_vm_has_not_taken() {
        let run = tempfile::tempdir().unwrap();
        let root = instances_dir(run.path());
        let bytes = 1 << 40;
        let held = hold_room(run.path(), Reservation::Ram { bytes, fc_pid: None }).unwrap();
        let filler = held.filler(run.path());
        // Our own process stands in for Firecracker.
        let vm = Reservation::Ram {
            bytes,
            fc_pid: Some(std::process::id()),
        };
        filler(Some(vm));
        let (_, left) = outstanding_here(&root, &[]);
        assert!(left > 0 && left < bytes, "{left}");
        filler(None);
        assert_eq!(outstanding_here(&root, &[]), (0, bytes));
        drop(held);
        assert_eq!(outstanding_here(&root, &[]), (0, 0));
    }

    #[test]
    fn reservations_count_only_live_instances_but_the_one_asking() {
        let root = tempfile::tempdir().unwrap();
        let mk = |id: &str, r: Reservation, live: bool| {
            let d = root.path().join(id);
            std::fs::create_dir_all(&d).unwrap();
            crate::fsx::write_json(&d.join(RESERVED), &r, 0o644).unwrap();
            live.then(|| crate::fsx::try_lock_file(&d.join(HOLDER_LOCK)).unwrap().unwrap())
        };
        let a = "ins_01JAAAAAAAAAAAAAAAAAAAAAAA";
        let b = "ins_01JBBBBBBBBBBBBBBBBBBBBBBB";
        let c = "ins_01JCCCCCCCCCCCCCCCCCCCCCCC";
        let _la = mk(
            a,
            Reservation::Hugepages {
                pages: 1024,
                fc_pid: None,
            },
            true,
        );
        let _lb = mk(
            b,
            Reservation::Ram {
                bytes: 1 << 30,
                fc_pid: None,
            },
            true,
        );
        let _lc = mk(
            c,
            Reservation::Hugepages {
                pages: 7,
                fc_pid: None,
            },
            false,
        );
        std::fs::create_dir_all(root.path().join("not-an-instance")).unwrap();
        assert_eq!(outstanding_here(root.path(), &[]), (1024, 1 << 30));
        assert_eq!(outstanding_here(root.path(), &[a]), (0, 1 << 30));
        assert_eq!(outstanding_here(&root.path().join("missing"), &[]), (0, 0));
        // Our own process stands in for Firecracker: its numa_maps has no hugetlb pages.
        let me = std::process::id();
        assert_eq!(
            consumed(&Reservation::Hugepages {
                pages: 4,
                fc_pid: Some(me)
            }),
            0
        );
        assert!(
            consumed(&Reservation::Ram {
                bytes: 4,
                fc_pid: Some(me)
            }) > 0
        );
        assert_eq!(
            consumed(&Reservation::Ram {
                bytes: 4,
                fc_pid: Some(u32::MAX)
            }),
            0
        );
    }

    #[test]
    fn only_an_instances_own_firecracker_is_killed_by_pid() {
        let d = tempfile::tempdir().unwrap();
        assert!(
            !is_firecracker_of(std::process::id(), d.path()),
            "not named firecracker"
        );
        assert!(!is_firecracker_of(u32::MAX, d.path()));
        assert!(stray_firecrackers(d.path()).is_empty());
        assert!(!is_vmm(std::process::id()) && !is_vmm(u32::MAX));
    }

    /// A `runsc` running in an instance dir is the instance's: a script of that name (its comm)
    /// blocked on its stdin stands in for one.
    #[test]
    fn a_runsc_in_an_instance_dir_is_found_and_matched() {
        let d = tempfile::tempdir().unwrap();
        let bin = d.path().join("runsc");
        crate::testkit::write_exe(&bin, "#!/bin/sh\nread -r _ || :\n");
        let dir = d.path().join("ins");
        std::fs::create_dir(&dir).unwrap();
        let mut child = std::process::Command::new(&bin)
            .current_dir(&dir)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id();
        // `spawn` returns as the exec closes its files, just before the kernel renames the process.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !is_vmm(pid) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(is_vmm(pid));
        assert!(is_firecracker_of(pid, &dir));
        assert!(!is_firecracker_of(pid, d.path()), "another instance's dir");
        assert_eq!(stray_firecrackers(d.path()), vec![pid]);
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn a_dead_instances_leftovers_are_removed() {
        let run = tempfile::tempdir().unwrap();
        let dir = run.path().join("instances/ins_01JAAAAAAAAAAAAAAAAAAAAAAA");
        std::fs::create_dir_all(&dir).unwrap();
        crate::fsx::write_json(
            &dir.join(RESERVED),
            &Reservation::Ram {
                bytes: 1,
                fc_pid: None,
            },
            0o644,
        )
        .unwrap();
        std::fs::write(dir.join(config::VSOCK_UDS), "").unwrap();
        assert_eq!(cleanup(&dir), 0);
        assert!(!dir.exists());
    }

    #[test]
    fn the_holder_lock_has_one_holder_at_a_time() {
        let d = tempfile::tempdir().unwrap();
        let _l = hold_lock(d.path()).unwrap();
        assert!(lock_held(d.path()));
        assert_eq!(
            hold_lock(d.path()).unwrap_err().code(),
            propel_proto::ErrorCode::InUse
        );
    }

    #[test]
    fn an_admission_removes_its_record_when_dropped() {
        let d = tempfile::tempdir().unwrap();
        let res = Reservation::Ram {
            bytes: 1,
            fc_pid: None,
        };
        crate::fsx::write_json(&d.path().join(RESERVED), &res, 0o644).unwrap();
        let mut a = Admission {
            dir: d.path().to_path_buf(),
            res,
        };
        a.set_pid(7);
        assert_eq!(
            a.reservation(),
            Reservation::Ram {
                bytes: 1,
                fc_pid: Some(7)
            }
        );
        let on_disk: Reservation =
            serde_json::from_slice(&std::fs::read(d.path().join(RESERVED)).unwrap()).unwrap();
        assert_eq!(on_disk, a.reservation());
        drop(a);
        assert!(!d.path().join(RESERVED).exists());
    }
}
