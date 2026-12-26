//! Instances: the capacity admission every restore runs first, the restore itself and the monitor
//! loop that holds a ready VM — each instance on its own daemon thread — and the cleanup of what a
//! previous daemon left.
//!
//! The restore, in order (spec §6.4): admission ([`Prepared`]: a pooled slot with its bound
//! forwarder, capacity) → forwarder holding (`starting`) → the VM, its snapshot loaded and running
//! ([`Vm::restore`]) → two-phase STEP over vsock with host entropy → SLP polled every millisecond
//! on the direct address, and beside it the guest's new random numbers and then its metadata
//! ([`Arrival`]) → forwarder live. Every step's resources live in one [`Held`] guard, so any
//! failure — or the instance's end — releases them in order.

use super::{
    Claim, HOLDER_LOCK, RESERVED, Record, Recorder, Reservation, SpawnSpec, is_instance_id, lock_held,
    mono_ns, outstanding,
};
use crate::boot::SlotRelease;
use crate::boot::host::Held;
use crate::boot::{ms, retire_sockets, stop_requested};
use crate::fc::config;
use crate::mc::slp;
use crate::net::forward::Forwarder;
use crate::net::groups::Groups;
use crate::net::slots::{Slot, SlotManager, SlotNet, lock_dir};
use crate::setup::RealRunner;
use crate::store::{hot_lock_path, instances_dir};
use crate::vmm::{
    API_TIMEOUT, LOAD_TIMEOUT, Place, Started, Vm, consumed, guest_crashed, relabel, restore_failure,
};
use crate::vsock::{ClockStep, GuestClock};
use crate::{PropelError, Result};
use propel_proto::api::{
    ClockFrom, ClockInfo, InstancePort, InstanceState, MemoryBacking, PortProto, PortRole,
};
use propel_proto::guest::GAME_PORT;
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// The clock step's whole exchange (connect included).
const STEP_TIMEOUT: Duration = Duration::from_secs(10);
/// The readiness poll: one SLP attempt per millisecond, each connect given up quickly.
const SLP_POLL: Duration = Duration::from_millis(1);
const SLP_CONNECT: Duration = Duration::from_millis(20);
/// The metadata push's whole exchange (connect included).
const MDS_TIMEOUT: Duration = Duration::from_secs(10);
/// The random renewal's whole exchange (connect included): the guest's own limit and a margin.
const RENEW_TIMEOUT: Duration = propel_proto::control::RENEW_TIMEOUT.saturating_add(Duration::from_secs(1));
/// How often a server is asked for its status until it is the one waited for.
const STATUS_POLL: Duration = Duration::from_millis(20);
/// How often a ready instance's VM is looked at: how late its end is noticed at most, where that
/// doesn't ring the bell itself (as a stop does, and on a Mac the VM's end).
const MONITOR: Duration = Duration::from_millis(if cfg!(target_os = "macos") { 250 } else { 50 });
/// How often a ready instance refreshes the UFFD counters in its record.
const STATS_EVERY: Duration = Duration::from_secs(1);

// ---- capacity ---------------------------------------------------------------------------------

/// What every live instance under `root` holds, but those in `except`.
fn live(root: &Path, except: &[&str]) -> Vec<Claim> {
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
        .filter_map(|d| claim_in(&d))
        .collect()
}

/// What the instance in `dir` holds.
fn claim_in(dir: &Path) -> Option<Claim> {
    serde_json::from_slice(&std::fs::read(dir.join(RESERVED)).ok()?).ok()
}

/// `(hugepages, ram bytes)` live instances under `root` (but those in `except`) are promised and
/// haven't taken, with what they may fill of the hot files they map ([`super::promised_to_holes`]).
pub fn outstanding_here(root: &Path, except: &[&str]) -> (u64, u64) {
    let live = live(root, except);
    let (pages, ram) = outstanding(live.iter().map(|h| &h.res), &consumed);
    (pages, ram + super::promised_to_holes(&live, &hot_file(root)))
}

/// Reads the hot files beside the instances under `root`.
fn hot_file(root: &Path) -> impl Fn(&str) -> Option<(u64, u64)> {
    move |name| crate::snapshots::hot::len_and_holes(root.parent()?, name)
}

/// An admitted instance's reservation (`reserved.json`). Dropping it removes the record: the
/// promise is gone, while the pages it was promised stay in the pool for the next spawn (the
/// memory keeper hands them back once nothing has run for a while, or the host is short; a RAM
/// admission that is short without them, `snapshots rm`/`prune` and the daemon's stop do too). Unless
/// they are to be its successor's RAM ([`Admission::give_pages_back`]).
#[derive(Debug)]
pub struct Admission {
    dir: PathBuf,
    claim: Claim,
    gives_pages_back: bool,
}

impl Admission {
    /// Records Firecracker's pid, so others read what it has consumed.
    pub fn set_pid(&mut self, pid: u32) {
        self.now(self.claim.res.with_pid(pid));
    }

    /// Its server answers, with all of its memory that it asked for there ([`Reservation::started`]). Unless the
    /// rest still comes `over_network`: that is all fetched, whether it is asked for or not.
    pub fn answers(&mut self, over_network: bool) {
        if !over_network {
            self.now(self.claim.res.started());
        }
    }

    fn now(&mut self, res: Reservation) {
        self.claim.res = res;
        let _ = crate::fsx::write_json_volatile(&self.dir.join(RESERVED), &self.claim, 0o644);
    }

    /// Its successor is on small pages, in the RAM that its 2 MiB ones take
    /// ([`crate::checkpoint::leaves_the_pool`]): the kernel gets them back as it ends.
    pub fn give_pages_back(&mut self) {
        self.gives_pages_back = true;
    }

    pub fn reservation(&self) -> Reservation {
        self.claim.res
    }

    /// Its pages leave `pool` in one step with its claim to them. Between the two they would be free ones for
    /// whoever waits for some, and nobody checks the RAM for those: it would be promised twice.
    fn end_with_its_pages(&self, run_dir: &Path, pool: &dyn crate::hugepool::PoolSys) {
        let locked = hot_lock(run_dir);
        self.remove();
        if locked.is_ok() {
            crate::hugepool::release(pool, outstanding_here(&instances_dir(run_dir), &[]).0);
        }
    }

    fn remove(&self) {
        let _ = std::fs::remove_file(self.dir.join(RESERVED));
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        // It is in the run directory's `instances`.
        match self.dir.ancestors().nth(2).filter(|_| self.gives_pages_back) {
            Some(run) => self.end_with_its_pages(run, &crate::hugepool::Pool::host(run)),
            None => self.remove(),
        }
    }
}

/// Every spawn takes it.
fn hot_lock(run_dir: &Path) -> Result<(crate::fsx::FileLock, crate::behind::UpFront)> {
    let up_front = crate::behind::up_front();
    Ok((crate::fsx::lock_file(&hot_lock_path(run_dir))?, up_front))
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
pub fn admit(run_dir: &Path, dir: &Path, id: &str, what: Claim) -> Result<Admission> {
    admit_over(run_dir, dir, id, what, &mut None)
}

/// [`admit`], taking over the room `over` held for it ([`hold_room`]): the placeholder goes
/// under the same lock the admission takes, so nothing admitted meanwhile (a build's hot tier,
/// a warm) gets what it held. Taken even when the admission is refused.
///
/// RAM it held isn't checked again ([`Reservation::has_ram_for`]): on a host short of memory a check would
/// end a server that only starts over.
pub fn admit_over(
    run_dir: &Path,
    dir: &Path,
    id: &str,
    what: Claim,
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
    if !over.as_ref().is_some_and(|p| p.claim.res.has_ram_for(&what.res)) {
        let share = super::share_of_holes(&live(&root, &except), &what, &hot_file(&root));
        super::admit_on(&pool, &|| outstanding_here(&root, &except), what.res, share)?;
    }
    crate::fsx::write_json_volatile(&dir.join(RESERVED), &what, 0o644)?;
    drop(over.take());
    Ok(Admission {
        dir: dir.to_path_buf(),
        claim: what,
        gives_pages_back: false,
    })
}

/// Room reserved ahead of the instances that will take it (a checkpoint's forks): an instance
/// dir of its own, held and recording the reservation, so every other admission counts it
/// until it is dropped — right before those instances admit themselves.
#[derive(Debug)]
pub struct Placeholder {
    dir: PathBuf,
    claim: Claim,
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
        let whole = self.claim.clone();
        move |vm| {
            let _l = match vm {
                Some(_) => None,
                None => hot_lock(&run).ok(),
            };
            let now = Claim {
                res: vm.unwrap_or(whole.res),
                ..whole.clone()
            };
            let _ = crate::fsx::write_json_volatile(&path, &now, 0o644);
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
    hold: &[Claim],
) -> Result<Vec<Placeholder>> {
    let _l = hot_lock(run_dir)?;
    let root = instances_dir(run_dir);
    let pool = crate::hugepool::Pool::host(run_dir);
    super::room_on(&pool, &|| outstanding_here(&root, &[]), pages, ram, what)?;
    hold.iter().map(|h| placeholder(&root, h.clone())).collect()
}

/// Holds room for all of its memory that the live server `id` doesn't have yet, so that it may touch any of
/// it until the answer is dropped, or says that there isn't as much ([`super::all_of_on`]).
///
/// It is dropped once the server's garbage collection is done, or was waited for in vain. In that case the
/// guest goes on with it, and may still load what somebody else is promised by then. That takes a collection
/// of more than half a minute, and the server stays up: it is only counted with less than it takes.
pub fn hold_all_of(run_dir: &Path, id: &str) -> Result<Placeholder> {
    let _l = hot_lock(run_dir)?;
    let root = instances_dir(run_dir);
    let claim = claim_in(&root.join(id)).ok_or_else(|| PropelError::NotFound {
        kind: "instance".into(),
        id: id.to_owned(),
    })?;
    let holes = super::holes_of(&live(&root, &[]), &claim, &hot_file(&root));
    let pool = crate::hugepool::Pool::host(run_dir);
    let promised = || outstanding_here(&root, &[]);
    let rest = super::all_of_on(&pool, &promised, &claim.res, consumed(&claim.res), holes)?;
    let rest = Reservation::Ram {
        bytes: rest,
        fc_pid: None,
    };
    placeholder(&root, rest.into())
}

/// Records `what` for the instance that replaces a live one (a reset's or a checkpoint's
/// successor), before the old one goes: what it held stays promised — counted by every other
/// admission, a build's or a warm's included — until the successor takes it over
/// ([`admit_over`]). No check: it is the old instance's own room.
pub fn hold_room(run_dir: &Path, what: Claim) -> Result<Placeholder> {
    let _l = hot_lock(run_dir)?;
    hold_room_locked(run_dir, what)
}

/// [`hold_room`] for a successor on `on` of another snapshot than live server `old`, which is on `was`: what it
/// needs beyond what that one leaves ([`Reservation::lacks_for`]) has to fit beside everything that runs, `old`
/// with it.
pub fn hold_room_after(
    run_dir: &Path,
    (old, was): (&str, MemoryBacking),
    (what, on): (Claim, MemoryBacking),
) -> Result<Placeholder> {
    let _l = hot_lock(run_dir)?;
    let root = instances_dir(run_dir);
    let pool = crate::hugepool::Pool::host(run_dir);
    let its = claim_in(&root.join(old)).ok_or_else(|| PropelError::NotFound {
        kind: "running instance".into(),
        id: old.to_owned(),
    })?;
    let go_back =
        crate::checkpoint::leaves_the_pool(was, on) && !crate::checkpoint::needs_room_beside(was, on, &pool);
    let (pages, ram) = its.res.lacks_for(consumed(&its.res), &what.res, go_back);
    let holes = super::share_of_holes(&live(&root, &[]), &what, &hot_file(&root));
    let used_for = super::RamUse::of(&what.res).unwrap_or(super::RamUse::Guest4k);
    super::room_on(
        &pool,
        &|| outstanding_here(&root, &[]),
        pages,
        ram + holes,
        used_for,
    )
    .map_err(|e| {
        let more = (ram + holes).div_ceil(1 << 20) + pages * crate::backing::HUGEPAGE_MIB;
        e.noting(format_args!(
            "the new server needs {more} MiB more than the old one frees; the old server runs on"
        ))
    })?;
    placeholder(&root, what)
}

/// [`hold_room`] for a caller that already holds `hot.lock` (and admitted `what` under it).
pub fn hold_room_locked(run_dir: &Path, what: Claim) -> Result<Placeholder> {
    placeholder(&instances_dir(run_dir), what)
}

fn placeholder(root: &Path, claim: Claim) -> Result<Placeholder> {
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
        claim,
        _lock: lock,
    };
    crate::fsx::write_json_volatile(&p.dir.join(RESERVED), &p.claim, 0o644)?;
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
    /// The daemon's network groups, one of which the instance may be in.
    groups: Arc<Groups>,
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
    pub fn new(
        slot: Slot,
        forwarder: Forwarder,
        release: SlotRelease,
        admission: Admission,
        groups: Arc<Groups>,
    ) -> Prepared {
        Prepared {
            slot,
            forwarder: Some(forwarder),
            release: Some(release),
            admission: Some(admission),
            groups,
            admit_ms: 0.0,
            queued_ms: 0.0,
        }
    }

    /// `spec`'s `vm` runs: from here on, and until the slot is released, its guest reaches whom its network
    /// group says, where that is its program's matter.
    fn started(&self, spec: &SpawnSpec, vm: &Vm) -> Result<()> {
        match vm.network() {
            Some(program) => self.groups.started(&spec.id, self.slot.n, program),
            None => Ok(()),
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
    /// Its server answers no status pings.
    is_silent: bool,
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

/// What `p` grants, held; and the record that says so.
fn take(p: &mut Prepared, dir: &Path, recorder: &Recorder, most: Duration) -> (Held, Record) {
    let forwarder = p.forwarder.take().expect("a fresh admission holds its forwarder");
    let release = p.release.take().expect("a fresh admission holds its slot");
    let mut held = Held::leased(p.slot, dir.to_path_buf(), release);
    // Clients wait (not refused) until the guest answers an SLP.
    forwarder.starting(Instant::now() + most);
    held.forwarder = Some(forwarder);
    held.admission = p.admission.take();
    let mut record = recorder.get();
    record.instance.slot = Some(u32::from(p.slot.n));
    p.record(&mut record.instance.timings_ms);
    recorder.put(&record);
    (held, record)
}

fn place<'a>(spec: &'a SpawnSpec, dir: &'a Path, slot: &'a Slot) -> Place<'a> {
    Place {
        id: &spec.id,
        dir,
        slot,
        program: &spec.program,
        cgroup: spec.cgroup,
        behind: None,
        egress: spec.egress,
        ports: &spec.ports,
    }
}

/// Tells the world the pid of a VM that starts: the admission, so others read what it has
/// consumed, and the record.
fn tell<'a>(
    admission: &'a mut Option<Admission>,
    record: &'a mut Record,
    recorder: &'a Recorder,
) -> impl FnMut(u32) + 'a {
    move |pid| {
        if let Some(a) = admission {
            a.set_pid(pid);
        }
        record.instance.pid = Some(pid);
        recorder.put(record);
    }
}

/// Restores `spec` in the slot `p` grants, up to the clock step; [`Live::await_ready`] finishes
/// it. A stop (this thread's cancel flag, or the daemon's shutdown) ends it at the next step.
pub fn restore(spec: &SpawnSpec, dir: &Path, recorder: &Recorder, mut p: Prepared) -> Result<Live> {
    let timeout = Duration::from_millis(spec.timeout_ms);
    let slot = p.slot;
    let (mut held, mut record) = take(&mut p, dir, recorder, API_TIMEOUT + LOAD_TIMEOUT + timeout);
    crate::boot::stop_checkpoint("before the restore")?;
    if let Some(disk) = &spec.volume_disk {
        link_volume(dir, disk)?;
    }
    let (vm, started) = Vm::restore(
        &place(spec, dir, &slot),
        spec,
        &mut tell(&mut held.admission, &mut record, recorder),
    )?;
    let vm = held.vm.insert(vm);
    p.started(spec, vm)?;
    // A sandbox's clock is the host's.
    if spec.gvisor.is_none() {
        let t = Instant::now();
        let clock = GuestClock::new(spec.clock_from, spec.clock_offset_ms);
        let step = step_clock(vm, clock, spec.inject_entropy)?;
        record.instance.timings_ms.step = Some(ms(t.elapsed()));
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
    }
    let arrival = Arrival::start(dir, spec, &record)?;
    Ok(Live::new(
        spec,
        held,
        record,
        recorder,
        &started,
        timeout,
        Some(arrival),
    ))
}

/// The clock step of the restored `vm`, with host entropy as `inject` says.
fn step_clock(vm: &Vm, clock: GuestClock, inject: bool) -> Result<ClockStep> {
    let uds = vm.dir().join(config::VSOCK_UDS);
    crate::vsock::step_clock(&uds, clock, inject, STEP_TIMEOUT).map_err(|e| {
        // A dead VM explains a failed step better than the step's own error. Firecracker
        // closes the vsock as it exits, before it is reaped: `fc.log` may already name a
        // KVM_EXIT_FAIL_ENTRY (retryable) while its pid still runs.
        vm.check_restoring("during the clock step")
            .err()
            .unwrap_or_else(|| match restore_failure(e.to_string(), vm.dir()) {
                k @ PropelError::InfraKvmEntryFailed { .. } => k,
                _ => e,
            })
    })
}

/// [`Live::status_when`] of instance `id`, by what `ask` gets from its server while it is `alive`. One that
/// `is_silent` is asked once all the same: its build may only have been too busy to answer.
fn first_status(
    id: &str,
    is_silent: bool,
    within: Duration,
    ask: impl Fn() -> Option<serde_json::Value>,
    alive: impl Fn() -> Result<()>,
    wanted: impl Fn(&serde_json::Value) -> bool,
) -> Result<serde_json::Value> {
    let until = Instant::now() + within;
    let mut last = None;
    alive()?;
    loop {
        match ask() {
            Some(s) if wanted(&s) => return Ok(s),
            None if is_silent && last.is_none() => {
                return Err(PropelError::InUse {
                    kind: "instance".into(),
                    id: id.to_owned(),
                    dependents: vec![NO_COUNT.into()],
                });
            }
            s => last = s.or(last),
        }
        alive()?;
        if Instant::now() >= until {
            return last.ok_or_else(|| crate::vm::silent(id, within));
        }
        std::thread::sleep(STATUS_POLL);
    }
}

/// Why the memory of a server without status pings isn't saved.
const NO_COUNT: &str = "players that nobody can count: its server answers no status pings (set \
                        `enable-status = true` in its server.properties, or `kill` it, which saves a volume's world)";

/// What the server at `direct` answers a status ping, if it does. One that `is_silent` is only connected to.
fn ask(direct: SocketAddr, is_silent: bool) -> Option<Option<slp::SlpResult>> {
    if is_silent {
        let taken = TcpStream::connect_timeout(&direct, SLP_CONNECT);
        return taken.ok().map(|_| None);
    }
    slp::ping_with(direct, SLP_CONNECT, slp::ANSWER_TIMEOUT)
        .ok()
        .map(Some)
}

/// Asks the restored `vm`'s server every millisecond until it answers, at most `timeout` from its clock
/// step at `stepped`. Of one that `is_silent` ([`crate::manifest::GuestInfo::up_by_line`]) it is enough that its
/// port takes a connection: it was up when it was saved.
fn await_answer(
    vm: &Vm,
    direct: SocketAddr,
    stepped: Instant,
    timeout: Duration,
    is_silent: bool,
) -> Result<Option<slp::SlpResult>> {
    loop {
        vm.check_restoring("before the server answered")?;
        if let Some(answer) = ask(direct, is_silent) {
            return Ok(answer);
        }
        if stepped.elapsed() >= timeout {
            let what = if is_silent {
                "connection taken"
            } else {
                "SLP answer"
            };
            return Err(restore_failure(
                format!(
                    "no {what} on {direct} within {} ms of the clock step",
                    timeout.as_millis()
                ),
                vm.dir(),
            ));
        }
        std::thread::sleep(SLP_POLL);
    }
}

/// A build's clone, just restored: gives it the host's time and new random numbers, and waits for its
/// server ([`crate::vm::Hypervisor::restore`]).
pub(crate) fn settle_in(
    vm: &Vm,
    id: &str,
    timeout: Duration,
    is_silent: bool,
) -> Result<Option<slp::SlpResult>> {
    step_clock(vm, GuestClock::new(ClockFrom::Host, 0), true)?;
    let stepped = Instant::now();
    let over = || vm.check_restoring("while its random generators were renewed");
    renew_random(&vm.dir().join(config::VSOCK_UDS), id, RENEW_TIMEOUT, over);
    let answer = await_answer(vm, vm.direct(GAME_PORT), stepped, timeout, is_silent)?;
    vm.settle();
    Ok(answer)
}

/// How a held instance ended.
#[derive(Debug)]
pub enum Ended {
    /// Stopped (killed, or the daemon is shutting down): everything released.
    Stopped,
    /// Its VM exited, or its memory can't be served any more: the record says `crashed`, and why.
    Crashed(Box<Crash>),
    /// [`Live::hold_until`]'s `interrupt` said so: the VM still runs, handed back.
    Interrupted(Box<Live>),
}

/// An instance that crashed, and still holds its VM and everything else it had, so that whoever talks to
/// the guest can hear why ([`Crash::error`]) before that stops answering.
#[derive(Debug)]
pub struct Crash {
    pub error: PropelError,
    record: Record,
    held: Held,
}

impl Crash {
    /// Kills and reaps the VM, if it still runs, and releases everything; the record is what stays.
    pub fn end(self) -> Record {
        drop(self.held);
        self.record
    }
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
    let (mut held, mut record) = take(&mut p, dir, recorder, API_TIMEOUT + timeout);
    crate::boot::stop_checkpoint("before the boot")?;
    link_volume(dir, disk)?;
    let cfg = config::BootConfig {
        kernel: boot.kernel.clone(),
        rootfs: boot.rootfs.clone(),
        server: PathBuf::from(propel_proto::guest::VOLUME_DRIVE),
        mode: propel_proto::guest::GuestMode::Durable,
        vcpus: boot.vcpus,
        mem_mib: spec.mem_mib,
        fast_boot: false,
    };
    let (vm, started) = Vm::boot(
        &place(spec, dir, &slot),
        &cfg,
        None,
        &mut tell(&mut held.admission, &mut record, recorder),
    )?;
    p.started(spec, held.vm.insert(vm))?;
    let timeout = started.allow(timeout);
    if let Some(f) = &held.forwarder {
        f.starting(Instant::now() + timeout);
    }
    Ok(Live::new(spec, held, record, recorder, &started, timeout, None))
}

/// Where `spec`'s ports are: on the host, and at the running `vm` itself.
fn ports_of(spec: &SpawnSpec, slot: &Slot, vm: &Vm) -> Vec<InstancePort> {
    spec.ports
        .iter()
        .zip(0u16..)
        .map(|(&g, i)| InstancePort {
            guest: g,
            proto: PortProto::Tcp,
            role: (i == 0).then_some(PortRole::Game),
            host: Some(format!("127.0.0.1:{}", slot.host_port(i))),
            direct: Some(vm.direct(g).to_string()),
        })
        .collect()
}

impl Live {
    /// A VM whose guest runs again, or for the first time, since just now.
    fn new(
        spec: &SpawnSpec,
        held: Held,
        mut record: Record,
        recorder: &Recorder,
        started: &Started,
        ready_timeout: Duration,
        arrival: Option<Arrival>,
    ) -> Live {
        let vm = held.vm();
        record.instance.ports = ports_of(spec, &held.slot, vm);
        record.instance.timings_ms.vmm_spawn = Some(ms(started.spawn));
        record.instance.timings_ms.load = Some(ms(started.configure + started.run));
        recorder.put(&record);
        Live {
            pid: vm.pid(),
            direct: vm.direct(GAME_PORT),
            targets: spec.ports.iter().map(|&g| Some(vm.direct(g))).collect(),
            held,
            record,
            recorder: recorder.clone(),
            t_load: started.at,
            t_stepped: Instant::now(),
            ready_timeout,
            arrival,
            is_silent: spec.up_by_line.is_some(),
        }
    }

    /// The record as of now.
    pub fn record(&self) -> &Record {
        &self.record
    }

    /// Polls SLP on the direct address every millisecond until Paper answers, waits for the
    /// guest's [`Arrival`], then opens the forwarder: `ready`. A server that answers no pings goes by its log if it
    /// was booted: its port is open long before it is up.
    pub fn await_ready(&mut self, spec: &SpawnSpec) -> Result<()> {
        let vm = self.held.vm();
        if let (Some(line), None) = (&spec.up_by_line, &self.arrival) {
            crate::boot::host::await_line(vm, line, self.t_stepped, self.ready_timeout)?;
        }
        let is_silent = spec.up_by_line.is_some();
        await_answer(vm, self.direct, self.t_stepped, self.ready_timeout, is_silent)?;
        self.arrive(spec)?;
        let now = Instant::now();
        self.held.vm().settle();
        // Over a network the rest comes in for minutes: promised until it is there.
        let over_network = self.held.vm().loads_over_network();
        if let Some(a) = &mut self.held.admission {
            a.answers(over_network);
        }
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
                    self.held.vm().check_restoring(WHAT)?;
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
        let version =
            pushed.map_err(|e| {
                self.held.vm().check_restoring(WHAT).err().unwrap_or_else(|| {
                    restore_failure(format!("the metadata push failed: {e}"), &self.held.dir)
                })
            })?;
        self.record.metadata_version = version;
        self.recorder.set_mds(self.record.metadata.clone(), version);
        Ok(())
    }

    fn refresh_stats(&mut self) -> bool {
        let vm = self.held.vm();
        let Some((faults, ahead)) = vm.served() else {
            return false;
        };
        if self.record.instance.uffd.as_ref().is_some_and(|s| {
            let chunks = s.remote.as_ref().or(s.disk.as_ref());
            s.demand_faults == faults
                && chunks.is_none_or(|c| {
                    c.prefetch.chunks == ahead
                        && (c.bytes_before_login.is_some() || self.first_joined().is_none())
                })
        }) {
            return false;
        }
        let s = vm.stats(self.first_joined());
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
    /// a crash is recorded (`crashed`, with the reason) and handed back ([`Crash`]).
    pub fn hold(self) -> Ended {
        self.hold_until(&|| false)
    }

    /// [`Live::hold`], also handing the live VM back once `wanted` returns `true`, unless it has to
    /// stop or ended by then. Whoever makes `wanted` true rings [`crate::bell`].
    pub fn hold_until(mut self, wanted: &dyn Fn() -> bool) -> Ended {
        let mut last_stats = Instant::now();
        loop {
            let heard = crate::bell::heard();
            let interrupted = wanted();
            if stop_requested() {
                self.record.instance.state = InstanceState::Killing;
                self.record = self.recorder.put(&self.record);
                drop(self.held);
                return Ended::Stopped;
            }
            let vm = self.held.vm_mut();
            let exited = vm.exited().map(|st| format!("{} exited ({st})", vm.name()));
            let over = exited.map(|why| vm.crashed(why)).or_else(|| vm.memory_failure());
            if let Some(error) = over {
                self.refresh_stats();
                self.record.instance.state = InstanceState::Crashed;
                self.record.instance.error = Some(error.to_object());
                return Ended::Crashed(Box::new(Crash {
                    error,
                    record: self.recorder.put(&self.record),
                    held: self.held,
                }));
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
            crate::bell::wait(heard, MONITOR);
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

    /// What it asked for first of its memory ([`Vm::first`](crate::vmm::Vm::first)).
    pub fn first(&self) -> Option<crate::first::First> {
        self.held.vm().first()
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
    /// [`slp::ANSWER_TIMEOUT`]): what its wake-on-join gateway serves once it sleeps.
    pub fn status_json(&self) -> Option<serde_json::Value> {
        slp::status_json(self.direct, slp::ANSWER_TIMEOUT).ok()
    }

    /// [`Live::status_json`], asked for up to `within`: a server whose memory is about to be saved has
    /// to answer, or it won't after its restore either ([`crate::vm::silent`]).
    pub fn answer(&self, within: Duration) -> Result<serde_json::Value> {
        self.status_when(within, |_| true)
    }

    /// The first status that is `wanted`, or the last one there was after `within`; `server_busy` if
    /// there was none, and `in_use` at once for a server that gave its build none and gives none now. A stop and the
    /// VM's end cut it short.
    pub fn status_when(
        &self,
        within: Duration,
        wanted: impl Fn(&serde_json::Value) -> bool,
    ) -> Result<serde_json::Value> {
        let alive = || {
            let r = self.held.vm().check("before its memory was saved", &[]);
            r.map_err(|e| match stop_requested() {
                true => e,
                false => relabel(e, guest_crashed),
            })
        };
        let id = &self.record.instance.id;
        first_status(id, self.is_silent, within, || self.status_json(), alive, wanted)
    }

    /// Set once its memory can't be served any more: whatever waits for its guest then waits in vain
    /// ([`crate::boot::with_cancel`]), and only [`Live::hold_until`] still looks after it.
    pub fn lost(&self) -> Arc<AtomicBool> {
        self.held.vm().lost()
    }

    /// Why ([`Vm::memory_failure`]).
    pub fn memory_failure(&self) -> Option<PropelError> {
        self.held.vm().memory_failure()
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

    /// [`Admission::give_pages_back`].
    pub fn give_pages_back(&mut self) {
        if let Some(a) = &mut self.held.admission {
            a.give_pages_back();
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
        Box::new(crate::vm::host::HeldVm {
            handle,
            _control: None,
            held: self.held,
            mem_mib,
        })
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

/// Removes what an instance whose owner died left: its VM ([`crate::vmm::end_of`]), slot netns
/// (of `net`, when nobody holds the slot), sockets, reservation and directory. Returns how many
/// processes it had to kill.
pub fn cleanup(dir: &Path, net: SlotNet) -> u32 {
    let r = super::read_record(dir);
    let killed = crate::vmm::end_of(dir, r.as_ref().and_then(|r| r.instance.pid));
    if let Some(slot) = r
        .and_then(|r| r.instance.slot)
        .and_then(|n| net.slot(n as u16).ok())
        && let Ok(_l) = slot.lock(&lock_dir())
    {
        SlotManager {
            net,
            runner: &RealRunner,
        }
        .teardown(&slot);
    }
    retire_sockets(dir);
    let _ = std::fs::remove_dir_all(dir);
    killed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instance::HotUse;
    use propel_proto::api::MemoryBacking;

    #[test]
    fn a_silent_servers_open_port_is_an_answer_only_where_its_build_had_none() {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = port.local_addr().unwrap();
        assert!(matches!(ask(at, true), Some(None)));
        // Taken, and closed unanswered.
        let closes = std::thread::spawn(move || {
            port.set_nonblocking(false).unwrap();
            for _ in 0..2 {
                drop(port.accept().unwrap());
            }
        });
        assert!(ask(at, false).is_none());
        closes.join().unwrap();
        assert!(ask(at, true).is_none(), "nothing listens");
    }

    #[test]
    fn a_server_that_was_silent_as_it_was_built_is_asked_once_more() {
        use std::cell::Cell;
        let asked = Cell::new(0);
        // Its first `misses` pings get no answer.
        let status = |is_silent, misses, within| {
            asked.set(0);
            let ask = || {
                asked.set(asked.get() + 1);
                (asked.get() > misses).then(|| serde_json::json!({"nth": asked.get()}))
            };
            let within = Duration::from_millis(within);
            first_status("ins_a", is_silent, within, ask, || Ok(()), |s| s["nth"] != 1)
        };
        // Only its build was too busy to answer: it is one like any other, asked until the answer is wanted.
        assert_eq!(status(true, 0, 60_000).unwrap()["nth"], 2);
        assert_eq!(status(true, 0, 0).unwrap()["nth"], 1, "the last one there was");
        // It gives none now either, and isn't waited for.
        let e = status(true, u32::MAX, 60_000).unwrap_err();
        assert_eq!((e.code(), asked.get()), (propel_proto::ErrorCode::InUse, 1));
        let m = e.to_string();
        assert!(
            m.contains("`enable-status = true`") && m.contains("`kill`"),
            "{m}"
        );
        // One that answered its build has its time to answer.
        assert_eq!(status(false, 2, 60_000).unwrap()["nth"], 3);
        let e = status(false, u32::MAX, 0).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::ServerBusy);
    }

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
        let held = hold_room(run.path(), res.into()).unwrap();
        // Counted by everyone else, as the instance it replaces was.
        assert_eq!(outstanding_here(&root, &[]), (0, 1 << 20));
        let id = super::super::instance_id();
        let dir = root.join(&id);
        std::fs::create_dir_all(&dir).unwrap();
        let _holder = hold_lock(&dir).unwrap();
        let mut over = Some(held);
        let a = admit_over(run.path(), &dir, &id, res.into(), &mut over).unwrap();
        // Handed over: the placeholder is gone, the successor's own reservation counts once.
        assert!(over.is_none());
        assert_eq!(outstanding_here(&root, &[]), (0, 1 << 20));
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        drop(a);
        assert_eq!(outstanding_here(&root, &[]), (0, 0));
        // A plain admission takes nothing over.
        let a = admit(run.path(), &dir, &id, res.into()).unwrap();
        assert_eq!(a.reservation(), res);
    }

    const MIB: u64 = 1 << 20;

    /// A hot file of `len` bytes for the daemon at `run`, all of it holes.
    fn put_hot(run: &Path, name: &str, len: u64) {
        let dir = crate::store::Store::new(Path::new(""), run).shm_hot_dir();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::File::create(dir.join(name))
            .unwrap()
            .set_len(len)
            .unwrap();
    }

    /// The admission of a server of 16 MiB that maps hot file `name`, with what its spawn says of it.
    fn admit_on_file(run: &Path, name: &str) -> Result<(String, crate::fsx::FileLock, Admission)> {
        let spec = SpawnSpec {
            id: super::super::instance_id(),
            hot: Path::new("/x").join(name),
            memory_backing: MemoryBacking::File4k,
            mem_mib: 16,
            loads: Default::default(),
            ..crate::instance::tests::spec()
        };
        let dir = instances_dir(run).join(&spec.id);
        std::fs::create_dir_all(&dir).unwrap();
        let lock = hold_lock(&dir).unwrap();
        let claim = spec.claim(propel_proto::api::RoomPolicy::Expected);
        Ok((spec.id.clone(), lock, admit(run, &dir, &spec.id, claim)?))
    }

    /// A server is let in with its share of the holes of the hot file that it maps, and is promised them from
    /// then on.
    #[test]
    fn a_server_is_admitted_with_the_holes_of_its_hot_file() {
        let run = tempfile::tempdir().unwrap();
        let (run, root) = (run.path(), instances_dir(run.path()));
        put_hot(run, "a.mem", 300 * MIB);
        let one = admit_on_file(run, "a.mem").unwrap();
        assert_eq!(outstanding_here(&root, &[]), (0, (16 + 256) * MIB));
        let two = admit_on_file(run, "a.mem").unwrap();
        assert_eq!(
            outstanding_here(&root, &[]),
            (0, (32 + 300) * MIB),
            "no more than there are"
        );
        drop((one, two));
        assert_eq!(outstanding_here(&root, &[]), (0, 0));
        // A quarter of these is more than any host has. (On a Mac nothing is refused.)
        put_hot(run, "vast.mem", 1 << 42);
        let e = admit_on_file(run, "vast.mem").err().map(|e| e.code());
        let refused = cfg!(target_os = "linux").then_some(propel_proto::ErrorCode::CapacityExhausted);
        assert_eq!(e, refused);
        assert_eq!(outstanding_here(&root, &[]), (0, 0));
        // One whose file isn't there yet has none.
        admit_on_file(run, "gone.mem").unwrap();
    }

    /// What is held for a server to touch all of its memory has the holes of its own hot file with it that
    /// nobody is promised, whatever is promised of others.
    #[test]
    fn all_of_a_servers_memory_has_the_holes_of_its_own_hot_file_with_it() {
        let run = tempfile::tempdir().unwrap();
        let (run, root) = (run.path(), instances_dir(run.path()));
        for name in ["a.mem", "b.mem"] {
            put_hot(run, name, 300 * MIB);
        }
        let a = admit_on_file(run, "a.mem").unwrap();
        let held = |id: &str| {
            let before = outstanding_here(&root, &[]).1;
            let held = hold_all_of(run, id).unwrap();
            let more = outstanding_here(&root, &[]).1 - before;
            drop(held);
            assert_eq!(outstanding_here(&root, &[]).1, before);
            more / MIB
        };
        assert_eq!(held(&a.0), 300 - 256);
        let _b = admit_on_file(run, "b.mem").unwrap();
        assert_eq!(held(&a.0), 300 - 256);
        let _a = admit_on_file(run, "a.mem").unwrap();
        assert_eq!(held(&a.0), 0);
        assert!(matches!(
            hold_all_of(run, "ins_01JAAAAAAAAAAAAAAAAAAAAAAA"),
            Err(PropelError::NotFound { .. })
        ));
    }

    /// RAM that was held isn't checked again, so what starts over on a host short of memory starts; more
    /// than that is.
    #[cfg(target_os = "linux")]
    #[test]
    fn what_was_held_is_never_refused_and_more_is() {
        let run = tempfile::tempdir().unwrap();
        let id = super::super::instance_id();
        let dir = instances_dir(run.path()).join(&id);
        std::fs::create_dir_all(&dir).unwrap();
        // More than any host has.
        let of = |bytes| {
            Claim::from(Reservation::Server {
                bytes,
                loads: 0,
                fc_pid: None,
            })
        };
        let huge = 1 << 50;
        let admit = |over: &mut Option<Placeholder>, res| admit_over(run.path(), &dir, &id, res, over);
        let refused = |r: Result<Admission>| r.err().map(|e| e.code());
        let full = Some(propel_proto::ErrorCode::CapacityExhausted);

        assert_eq!(refused(admit(&mut None, of(huge))), full);
        let held = || Some(hold_room(run.path(), of(huge)).unwrap());
        assert_eq!(refused(admit(&mut held(), of(huge))), None);
        assert_eq!(refused(admit(&mut held(), of(2 * huge))), full);
    }

    /// What a build's VM has taken of its room isn't promised any more, and all of it is again
    /// once the VM is about to go.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_held_room_counts_what_its_vm_has_not_taken() {
        let run = tempfile::tempdir().unwrap();
        let root = instances_dir(run.path());
        let bytes = 1 << 40;
        let held = hold_room(run.path(), Reservation::Ram { bytes, fc_pid: None }.into()).unwrap();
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
        assert_eq!(
            consumed(&Reservation::Ram {
                bytes: 4,
                fc_pid: Some(me)
            }) > 0,
            cfg!(target_os = "linux")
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
        assert_eq!(cleanup(&dir, SlotNet::default()), 0);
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

    /// Whoever waits for pages asks for them under the lock, and is woken before a server's thread is through with
    /// its end: the claim stays until the pages are gone, all but those that others are promised.
    #[test]
    fn pages_that_become_a_successors_ram_go_in_one_step_with_the_claim_to_them() {
        let d = tempfile::tempdir().unwrap();
        let (run, root) = (d.path(), instances_dir(d.path()));
        for (name, pages) in [
            ("nr_hugepages", 1100),
            ("free_hugepages", 1100),
            ("resv_hugepages", 0),
            ("surplus_hugepages", 0),
            ("grown", 1100),
        ] {
            std::fs::write(run.join(name), pages.to_string()).unwrap();
        }
        // The record is this pool's alone: beside the host's own it would give back somebody's pages.
        let pool = crate::hugepool::Pool {
            sysfs: run.to_path_buf(),
            grown_file: run.join("grown"),
            vm: None,
            ..crate::hugepool::Pool::host(run)
        };
        let server = |pages| {
            let dir = root.join(super::super::instance_id());
            std::fs::create_dir_all(&dir).unwrap();
            let mut a = Admission {
                claim: Reservation::Hugepages { pages, fc_pid: None }.into(),
                gives_pages_back: false,
                dir,
            };
            a.now(a.claim.res);
            (hold_lock(&a.dir).unwrap(), a)
        };
        let promised = || outstanding_here(&root, &[]).0;
        let _other = server(76);
        // As it ends by itself, on this host's pool, which Propel hasn't grown here, and on one that it has.
        for grown in [None, Some(&pool)] {
            let (_holder, mut a) = server(1024);
            let locked = hot_lock(run).unwrap();
            std::thread::scope(|s| {
                let ended = s.spawn(|| match grown {
                    None => {
                        a.give_pages_back();
                        drop(a);
                    }
                    Some(pool) => a.end_with_its_pages(run, pool),
                });
                std::thread::sleep(Duration::from_millis(50));
                assert_eq!((promised(), pool.total().unwrap()), (1100, 1100));
                drop(locked);
                ended.join().unwrap();
            });
            assert_eq!(promised(), 76);
        }
        assert_eq!((pool.total().unwrap(), pool.grown()), (76, 76));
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
            claim: Claim::restoring(res, MemoryBacking::File4k, Path::new("/x/a.mem")),
            gives_pages_back: false,
        };
        a.set_pid(7);
        assert_eq!(
            a.reservation(),
            Reservation::Ram {
                bytes: 1,
                fc_pid: Some(7)
            }
        );
        let on_disk = || {
            let c: Claim = serde_json::from_slice(&std::fs::read(d.path().join(RESERVED)).unwrap()).unwrap();
            assert_eq!(
                c.hot,
                Some(HotUse::Maps("a.mem".into())),
                "it maps the same file all along"
            );
            c.res
        };
        assert_eq!(on_disk(), a.reservation());
        // A server that answers is told of the same way.
        let of = |loads| Reservation::Server {
            bytes: 2 << 30,
            loads,
            fc_pid: Some(7),
        };
        a.claim.res = of(1 << 30);
        crate::fsx::write_json_volatile(&d.path().join(RESERVED), &a.claim, 0o644).unwrap();
        a.answers(true);
        assert_eq!(
            (on_disk(), a.reservation()),
            (of(1 << 30), of(1 << 30)),
            "the rest is on its way"
        );
        a.answers(false);
        assert_eq!((on_disk(), a.reservation()), (of(0), of(0)));
        drop(a);
        assert!(!d.path().join(RESERVED).exists());
    }
}
