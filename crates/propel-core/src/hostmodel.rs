//! A simulated host for the capacity rules (spec §3.3): its RAM, the 2 MiB pool and what holds
//! them — hot files, what guests faulted in, tmpfs staging copies — driven through the code the
//! daemon runs: the admissions ([`crate::instance::admit_on`], [`crate::instance::room_on`],
//! [`crate::snapshots::hot::admit_hot`]), the pool's grows and hand-backs
//! ([`crate::hugepool::ensure_usable`], [`crate::hugepool::release`]) and the eviction of idle
//! hot tiers ([`crate::snapshots::evict_one`], [`crate::snapshots::rm`]) over a real store.
//!
//! A seeded chaos driver ([`Model::step`]) builds, spawns, faults, kills, checkpoints,
//! hibernates, wakes, removes, drops idle hot tiers ([`Model::tend`]) and reboots at random, and
//! after every step checks what must always hold ([`Model::check`]): no 2 MiB page Propel grew goes
//! unrecorded, nothing is promised that the host can't deliver (below), a refusal leaves instances,
//! reservations and the pool's growth as they were and names its own resource in its own unit,
//! and no hot file a live instance maps is ever removed or written — tracked by the file, not
//! the manifest: a checkpoint may hand its parent's hot file to the new snapshot
//! ([`crate::snapshots::rehome_take`]) while the instance maps it, and writes it only once that
//! instance is gone.
//!
//! **What is promised** depends on how servers are counted ([`crate::room`], [`Model::counting`]).
//!
//! - *Whole* (`full`, and in 2 MiB pages always): `MemAvailable` stays ≥ 256 MiB past every live
//!   guest's untouched memory, and the pool covers its guests' untouched pages. The kernel never has to
//!   end anything.
//! - *As expected*: a server may take more than it was counted with, so that isn't true. What is: when
//!   somebody is let in, all that run can take what they are counted with at that moment, all at once, and
//!   as much stays free. That goes for the holes of their hot files too, each server filling others.
//!   From then on whatever they take within that was there for them; only what one
//!   takes beyond it ([`Model::beyond`]) comes out of what is free. So the kernel ends a server only
//!   after servers took more than they were counted with, by more than those 256 MiB, and once a server is
//!   gone the same holds for the others.
//!
//! In 2 MiB pages the servers and snapshots are where the pool grows for them. Where the daemon has a
//! [fallback](crate::backing::BackingDecision::fallback) ([`Model::falling_back`]), those it can't grow for are in
//! small ones, each by itself, as in the daemon ([`BackingDecision::first`], [`BackingDecision::first_or`]).
//!
//! A checkpoint runs the daemon's own admission ([`crate::checkpoint::admit`], the model being its
//! [`PlanHost`]): a fresh hot tier or the parent's handed over, the dump staged in RAM (a tmpfs
//! copy) or on disk (no RAM: its page cache counts as available, written back and dropped as
//! guests need it). Builds and hibernates stage theirs the same two ways
//! ([`crate::staging::admit`]).
//!
//! Spawns also queue (`--wait-capacity`): planned, their record `queued`, holding nothing, until
//! the head of the queue takes its turn ([`Model::admit_head`]); so do builds
//! (`wait_capacity_ms`), holding nothing at all: the bake VM's admission, then, queued anew at the
//! back, the snapshot VM's. The liveness property: the head is never refused
//! room that only the hot tiers of requests queued behind it hold — a queued request holds
//! nothing the head needs, else both would wait until the later one's deadline.

use crate::backing::{BackingDecision, For, On};
use crate::checkpoint::{MemPlan, NewHot, PlanCtx, PlanHost};
use crate::hugepool::{PAGE_BYTES, PoolSys};
use crate::instance::{Claim, RamUse, Reservation};
use crate::manifest::{HotKind, HotTier, Manifest};
use crate::oom::Who;
use crate::room::{self, Loads};
use crate::snapshots::hot::{Hold, HotEnv, HotFile};
use crate::staging::{DumpHost, DumpOf};
use crate::store::Store;
use crate::{PropelError, Result};
use propel_proto::ErrorCode;
use propel_proto::api::{DumpStaging, MemoryBacking, RoomPolicy};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};

pub const MIB: u64 = 1 << 20;
/// The floor `MemAvailable` never goes below past every promise: the kernel's OOM killer stays away.
pub const OOM_FLOOR: u64 = 256 * MIB;

/// The snapshot of a server that sleeps: only on disk.
const WOKEN: &str = "snp_durable";

/// What happens while a checkpoint runs ([`Model::checkpoint_racing`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Race {
    /// RAM something else frees right after its admission (without it, wherever a restore of the
    /// parent fits, a fresh hot tier would have).
    pub frees: u64,
    /// A restore of the parent snapshot starts after its admission.
    pub spawn_parent: bool,
    /// The server tidies up first (`prep`).
    pub prep: bool,
    /// It is refused before the pause (players stay online).
    pub refuse: bool,
    /// Another start of the parent waits for room, and is woken as soon as the server's VM is gone.
    pub waits: bool,
}

/// splitmix64: small, seedable, good enough to pick steps.
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed)
    }
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    /// Uniform in `0..n` (`n > 0`).
    pub fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n
    }
    pub fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

/// The kernel's side of the host: RAM and the 2 MiB pool.
#[derive(Debug)]
pub struct Host {
    /// `MemTotal`.
    pub ram: u64,
    /// What the OS and everything but Propel hold.
    pub os: u64,
    /// `nr_hugepages` before Propel grew anything (a static share).
    pub baseline: u64,
    /// The most pages a grow still finds (fragmentation), beyond what RAM allows.
    pub frag: Cell<u64>,
    /// The store's disk has no room for a dump.
    pub disk_full: Cell<bool>,
    /// The pages a write of `nr_hugepages` left in the pool for good: those in use beyond them
    /// are surplus, the kernel's once their user lets go.
    persistent: Cell<u64>,
    grown: Cell<u64>,
    /// Pages hugetlb-2m guests faulted in.
    guest_pages: Cell<u64>,
    /// Bytes 4 KiB guests and build VMs faulted in.
    anon: Cell<u64>,
    /// Bytes of tmpfs staging copies.
    staging: Cell<u64>,
    /// Pages of hot files removed while a live instance still maps them (the kernel frees them
    /// with its VM).
    unlinked: Cell<u64>,
    /// How much of each tmpfs hot file is holes as it is made, and what servers filled of them since.
    pub holes: Cell<u64>,
    filled: RefCell<BTreeMap<PathBuf, u64>>,
    hugetlbfs: PathBuf,
    tmpfs_hot: PathBuf,
}

impl Host {
    pub fn new(store: &Store, ram: u64, os: u64, baseline: u64) -> Host {
        Host {
            ram,
            os,
            baseline,
            frag: Cell::new(u64::MAX),
            disk_full: Cell::new(false),
            persistent: Cell::new(baseline),
            grown: Cell::new(0),
            guest_pages: Cell::new(0),
            anon: Cell::new(0),
            staging: Cell::new(0),
            unlinked: Cell::new(0),
            holes: Cell::new(0),
            filled: RefCell::default(),
            hugetlbfs: store.hot_dir(&HotKind::Hugetlbfs),
            tmpfs_hot: store.hot_dir(&HotKind::Tmpfs),
        }
    }

    /// Pages hugetlbfs hot files hold (removed ones a VM still maps too).
    pub fn hot_pages(&self) -> u64 {
        crate::hugepool::files_pages(&self.hugetlbfs) + self.unlinked.get()
    }

    /// The tmpfs hot files: each one's path, length, and the holes it still has.
    fn tmpfs_hot_files(&self) -> Vec<(PathBuf, u64, u64)> {
        let filled = self.filled.borrow();
        let files = std::fs::read_dir(&self.tmpfs_hot).into_iter().flatten().flatten();
        files
            .filter_map(|e| Some((e.path(), e.metadata().ok()?.len())))
            .map(|(p, len)| {
                let holes = self.holes.get().min(len) - filled.get(&p).copied().unwrap_or(0);
                (p, len, holes)
            })
            .collect()
    }

    /// The length of the tmpfs hot file at `path` and the holes it still has.
    fn tmpfs_hot_file(&self, path: &Path) -> Option<(u64, u64)> {
        let files = self.tmpfs_hot_files();
        files.iter().find(|(p, ..)| p == path).map(|f| (f.1, f.2))
    }

    /// Bytes tmpfs hot files hold.
    pub fn tmpfs_hot_bytes(&self) -> u64 {
        self.tmpfs_hot_files()
            .iter()
            .map(|(_, len, holes)| len - holes)
            .sum()
    }

    /// `MemAvailable`: what is left once the pool, faulted memory and tmpfs are taken.
    pub fn available(&self) -> u64 {
        self.ram
            .saturating_sub(self.os)
            .saturating_sub(self.pool() * PAGE_BYTES)
            .saturating_sub(self.anon.get())
            .saturating_sub(self.staging.get())
            .saturating_sub(self.tmpfs_hot_bytes())
    }

    /// Pages in the pool nothing holds.
    pub fn free_pages(&self) -> u64 {
        self.pool().saturating_sub(self.used_pages())
    }

    fn used_pages(&self) -> u64 {
        self.hot_pages() + self.guest_pages.get()
    }

    /// `nr_hugepages`, surplus pages included.
    pub fn pool(&self) -> u64 {
        self.persistent.get().max(self.used_pages())
    }
}

impl PoolSys for Host {
    fn total(&self) -> Result<u64> {
        Ok(self.pool())
    }
    fn persistent(&self) -> Result<u64> {
        Ok(self.persistent.get())
    }
    fn usable(&self) -> Result<u64> {
        Ok(self.free_pages())
    }
    /// Grows by what RAM and fragmentation allow (the kernel's partial grant), surplus pages
    /// taken back first, or shrinks: pages in use beyond `n` are surplus.
    fn set_total(&self, n: u64) -> Result<()> {
        let now = self.pool();
        if n > now {
            let can = (self.available() / PAGE_BYTES).min(self.frag.get());
            self.persistent.set(now + (n - now).min(can));
        } else {
            self.persistent.set(n);
        }
        Ok(())
    }
    fn grown(&self) -> u64 {
        self.grown.get()
    }
    fn set_grown(&self, n: u64) -> Result<()> {
        self.grown.set(n);
        Ok(())
    }
    fn fixed(&self) -> bool {
        false
    }
    fn mem_available(&self) -> Option<u64> {
        Some(self.available())
    }
    /// `frag` is what compaction can't help.
    fn defragment(&self, _: crate::hugepool::Defragment) -> bool {
        false
    }
    fn compact_again(&self) -> bool {
        false
    }
    fn compacting_helps(&self) {}
}

/// A [`HotEnv`] over the simulated host: a removed hot file hands the pool back what nothing
/// holds beyond `keep` (live instances' untouched pages), as the daemon's does.
struct Env<'a> {
    host: &'a Host,
    keep: u64,
    falls_back: bool,
    /// A hot file a live instance maps, and its pages: removed, they stay taken until it ends.
    mapped: Option<(&'a Path, u64)>,
}

impl HotEnv for Env<'_> {
    fn mount(&self, _: &HotKind) -> Result<()> {
        Ok(())
    }
    fn check(&self, _: &HotKind) -> Result<()> {
        Ok(())
    }
    fn create(&self, kind: &HotKind, path: &Path, bytes: u64, _: &mut Option<Hold>) -> Result<HotFile> {
        Err(PropelError::Internal(format!(
            "the model creates its hot files itself ({kind:?} {} of {bytes})",
            path.display()
        )))
    }
    fn release(&self, _: &HotKind, _: u64) {
        if let Some((file, pages)) = self.mapped
            && !file.exists()
        {
            self.host.unlinked.set(self.host.unlinked.get() + pages);
        }
        crate::hugepool::release(self.host, self.keep);
    }
    fn falls_back(&self) -> bool {
        self.falls_back
    }
    fn given_back_by(&self, hot: &HotTier) -> u64 {
        match self.host.tmpfs_hot_file(Path::new(&hot.path)) {
            Some((len, holes)) => len - holes,
            None => crate::snapshots::given_back_by(hot),
        }
    }
}

/// Something holding capacity: an instance or a build's VM (its pid known, so what it faulted in is
/// read), or a hold ahead of them (no pid: admissions count it whole).
#[derive(Debug)]
struct Holder {
    res: Reservation,
    /// What it really faulted in (the truth the invariants check).
    consumed: u64,
    /// What it may still take of what it was counted with as somebody was last let in
    /// ([`Model::counted`]).
    credit: Cell<u64>,
    /// The same of the holes of the hot file it maps ([`Holder::may_fill`]).
    holes_credit: Cell<u64>,
    /// An instance: its id, snapshot and record lock (its record makes it live to the store).
    instance: Option<(String, String, crate::fsx::FileLock)>,
    /// What an instance is on, and why if it fell back.
    on: On,
    /// The hot file an instance maps (followed when it is handed over).
    maps: Option<PathBuf>,
    /// Pages of a hot file it maps that was removed meanwhile ([`Host::unlinked`]).
    unlinked: u64,
    /// Which hold it is ([`Model::hold`]); none for an instance.
    hold: Option<u64>,
    /// A hold a running VM fills, its pid known ([`crate::snapshots::hot::Filler`]).
    filled: bool,
}

impl Holder {
    fn new(res: Reservation) -> Holder {
        Holder {
            res,
            consumed: 0,
            credit: res.need().1.into(),
            holes_credit: Cell::new(0),
            instance: None,
            on: On {
                backing: MemoryBacking::Uffd4k,
                reason: None,
            },
            maps: None,
            unlinked: 0,
            hold: None,
            filled: false,
        }
    }
    fn is_instance(&self) -> bool {
        self.instance.is_some()
    }
    fn snapshot(&self) -> Option<&str> {
        self.instance.as_ref().map(|(_, s, _)| s.as_str())
    }
    fn size(&self) -> u64 {
        match self.res {
            Reservation::Hugepages { pages, .. } => pages,
            Reservation::Ram { bytes, .. }
            | Reservation::Server { bytes, .. }
            | Reservation::Sandbox { bytes, .. } => bytes,
        }
    }

    /// How much of a hot file as long as its memory it may fill, as an admission counts it.
    fn may_fill(&self) -> u64 {
        room::of_holes(self.size(), self.size(), [&self.res])
    }

    /// What it can count on: `(2 MiB pages, RAM bytes)`. A server that is counted as expected, on its
    /// credit; anyone else on all of its reservation.
    fn sure_of(&self) -> (u64, u64) {
        match self.res {
            Reservation::Server { .. } => (0, self.credit.get()),
            whole => whole.left(self.consumed),
        }
    }
}

/// A request waiting in the capacity gate.
#[derive(Debug)]
enum Queued {
    /// A spawn: planned, its record `queued` (live: `lock`), holding nothing else.
    Spawn {
        id: String,
        snapshot: String,
        lock: crate::fsx::FileLock,
    },
    /// A build (its snapshot `durable` or not): resolved and packed, holding nothing, `baked`
    /// once its bake VM ran (or its image was cached), when it waits for its snapshot VM.
    Build { durable: bool, baked: bool },
}

impl Queued {
    /// The snapshot a queued spawn restores (none for a build).
    fn snapshot(&self) -> Option<&str> {
        match self {
            Queued::Spawn { snapshot, .. } => Some(snapshot),
            Queued::Build { .. } => None,
        }
    }
}

/// A build whose snapshot VM was admitted: that VM's hold ([`Model::hold`]), and where its dump goes.
#[derive(Debug)]
struct Building {
    vm: u64,
    staged: DumpStaging,
}

/// What a step did, for the log a failure prints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Done,
    Refused(String),
    Skipped,
}

/// The simulated host, a real store on it, and everything holding capacity.
pub struct Model {
    _dir: tempfile::TempDir,
    pub store: Store,
    pub host: Host,
    pub backing: BackingDecision,
    pub room: RoomPolicy,
    /// Every instance's memory.
    pub mem: u64,
    holders: Vec<Holder>,
    /// What servers took beyond their credit since somebody was last let in.
    beyond: Cell<u64>,
    /// How many servers the kernel had to end.
    pub ended: usize,
    /// Requests (spawns, builds) queued for capacity, the head first.
    queue: VecDeque<Queued>,
    clock: i64,
    /// Holds made so far (their names).
    holds: u64,
    pub log: Vec<String>,
}

impl std::fmt::Debug for Model {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Model")
            .field("host", &self.host)
            .field("backing", &self.backing.mode)
            .finish_non_exhaustive()
    }
}

impl Model {
    pub fn new(ram: u64, os: u64, baseline: u64, backing: MemoryBacking, mem: u64) -> Model {
        let d = tempfile::tempdir().unwrap();
        let store = Store::new(&d.path().join("home"), &d.path().join("run"));
        for dir in [
            store.snapshots_dir(),
            store.instances(),
            store.hot_dir(&HotKind::Hugetlbfs),
            store.hot_dir(&HotKind::Tmpfs),
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let host = Host::new(&store, ram, os, baseline);
        Model {
            _dir: d,
            store,
            host,
            backing: BackingDecision::only(backing, "the model's"),
            room: RoomPolicy::Full,
            mem,
            holders: Vec::new(),
            beyond: Cell::new(0),
            ended: 0,
            queue: VecDeque::new(),
            clock: 0,
            holds: 0,
            log: Vec::new(),
        }
    }

    /// This host with its servers counted as `room` says (whole, unless told).
    pub fn counting(self, room: RoomPolicy) -> Model {
        Model { room, ..self }
    }

    /// This host with something to fall back to where the pool can't grow.
    pub fn falling_back(mut self) -> Model {
        self.backing.fallback = Some(MemoryBacking::Uffd4k);
        self
    }

    /// The hot tier that `backing` keeps snapshots on.
    fn kind(backing: MemoryBacking) -> HotKind {
        if backing == MemoryBacking::Hugetlb2m {
            HotKind::Hugetlbfs
        } else {
            HotKind::Tmpfs
        }
    }

    /// The hot tier of the daemon's own backing.
    fn hot_kind(&self) -> HotKind {
        Self::kind(self.backing.mode)
    }

    /// What servers restored from `m` are tried on first, as the daemon's plan does.
    fn first(&self, m: &Manifest, held: Option<&On>) -> On {
        let hot = crate::snapshots::hot_there(m);
        let all = crate::instance::list_here(&self.store.instances());
        let in_use = crate::instance::dependents_in(&all, &m.id).next().is_some();
        self.backing
            .first(hot.as_ref(), held.map_or(For::New { in_use }, For::Held))
    }

    fn env(&self) -> Env<'_> {
        Env {
            host: &self.host,
            keep: self.live().0,
            falls_back: self.backing.fallback.is_some(),
            mapped: None,
        }
    }

    fn on(&self, backing: MemoryBacking) -> Reservation {
        let loads = Loads::of_restore(backing, self.mem / 5 * 2);
        room::of_server(self.room, backing, u32::try_from(self.mem / MIB).unwrap(), loads)
    }

    /// What a server on the daemon's own backing holds.
    fn reservation(&self) -> Reservation {
        self.on(self.backing.mode)
    }

    /// What an instance or a hold of `res` that restores from hot file `maps` holds.
    fn claim(&self, res: Reservation, maps: Option<&Path>) -> Claim {
        match maps {
            Some(file) => Claim::restoring(res, self.backing.mode, file),
            None => res.into(),
        }
    }

    fn claims(&self) -> Vec<Claim> {
        let holders = self.holders.iter();
        holders.map(|h| self.claim(h.res, h.maps.as_deref())).collect()
    }

    /// The hot file `name` in RAM, as an admission reads it: its length and its holes.
    fn file(&self, name: &str) -> Option<(u64, u64)> {
        self.host.tmpfs_hot_file(&self.host.tmpfs_hot.join(name))
    }

    /// Live holders' promises `(pages, bytes)` as an admission reads them: what an instance or a
    /// build's VM faulted in is known, what else fills a hold isn't (counted whole).
    fn live(&self) -> (u64, u64) {
        let (rs, used) = self.views();
        let holes = crate::instance::promised_to_holes(&self.claims(), &|name| self.file(name));
        let (pages, bytes) = crate::instance::outstanding(&rs, &|r| match r {
            Reservation::Hugepages { fc_pid: Some(i), .. }
            | Reservation::Ram { fc_pid: Some(i), .. }
            | Reservation::Server { fc_pid: Some(i), .. } => used[*i as usize],
            _ => 0,
        });
        (pages, bytes + holes)
    }

    /// Somebody was let in, so all that was promised then was there.
    fn counted(&self) {
        for h in &self.holders {
            h.credit.set(h.res.left(h.consumed).1);
            h.holes_credit.set(h.may_fill());
        }
        self.beyond.set(0);
    }

    /// What everybody can count on, `(pages, bytes)`.
    fn sure(&self) -> (u64, u64) {
        let files = self.host.tmpfs_hot_files().into_iter();
        let files: u64 = files
            .filter(|_| self.backing.mode == MemoryBacking::File4k)
            .map(|(p, _, holes)| {
                let on_it = self.holders.iter().filter(|h| h.maps.as_ref() == Some(&p));
                on_it.map(|h| h.holes_credit.get()).sum::<u64>().min(holes)
            })
            .sum();
        self.holders
            .iter()
            .map(Holder::sure_of)
            .fold((0, files), |(p, b), (pages, bytes)| (p + pages, b + bytes))
    }

    /// Admits an instance of `snapshot` on `backing`, evicting idle hot tiers but its own.
    fn let_in(&self, snapshot: &str, backing: MemoryBacking) -> Result<()> {
        let res = self.on(backing);
        let new = self.claim(res, self.hot_file_of(snapshot).as_deref());
        crate::instance::with_eviction(
            || {
                let holes = crate::instance::share_of_holes(&self.claims(), &new, &|name| self.file(name));
                crate::instance::admit_on(&self.host, &|| self.live(), res, holes)
            },
            |e| self.evict(&[snapshot], e),
        )?;
        if res.need().1 > 0 {
            self.counted();
        }
        Ok(())
    }

    /// Reservations, those of instances and build VMs tagged with their index as a pid, and what
    /// each consumed.
    fn views(&self) -> (Vec<Reservation>, Vec<u64>) {
        let rs = self
            .holders
            .iter()
            .enumerate()
            .map(|(i, h)| {
                if h.is_instance() || h.filled {
                    h.res.with_pid(u32::try_from(i).unwrap())
                } else {
                    h.res
                }
            })
            .collect();
        (rs, self.holders.iter().map(|h| h.consumed).collect())
    }

    /// Evicts one idle hot tier (never one of `except`'s or a live instance's), checking the
    /// choice.
    fn evict(&self, except: &[&str], short: &PropelError) -> bool {
        let env = self.env();
        let kind = |id: &str| {
            let m = crate::snapshots::load(&self.store, id).ok()?;
            Some(m.artifacts.mem.tiers.hot?.kind)
        };
        let kinds: Vec<_> = self
            .snapshots()
            .into_iter()
            .map(|m| (kind(&m.id), m.id))
            .collect();
        match crate::snapshots::evict_one_for(&self.store, except, &env, short) {
            Some(id) => {
                assert!(!except.contains(&&*id), "evicted {id} it was told to keep");
                assert!(
                    !self.holders.iter().any(|h| h.snapshot() == Some(&*id)),
                    "evicted {id}, which a live instance maps"
                );
                assert!(
                    !env.falls_back
                        || crate::hugepool::in_pieces(short).is_none()
                        || kinds.contains(&(Some(HotKind::Hugetlbfs), id.clone())),
                    "evicted {id}, whose small pages make no 2 MiB ones\n{}",
                    self.log.join("\n")
                );
                true
            }
            None => false,
        }
    }

    fn snapshots(&self) -> Vec<Manifest> {
        crate::snapshots::list(&self.store)
            .unwrap()
            .into_iter()
            .filter_map(|e| e.manifest.ok())
            .collect()
    }

    /// A new snapshot of the model's memory with its hot file (already admitted) and, when
    /// `durable`, a ready disk tier.
    fn commit_snapshot(&mut self, durable: bool, kind: HotKind) -> String {
        self.commit_snapshot_as(crate::store::snapshot_id(), durable, kind)
    }

    /// [`Model::commit_snapshot`] as `id`, its hot file made unless it is there (handed over).
    fn commit_snapshot_as(&mut self, id: String, durable: bool, kind: HotKind) -> String {
        let mut m = crate::manifest::tests::sample_in(&self.store);
        self.clock += 1;
        let now = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(self.clock);
        m.id = id;
        m.name = None;
        m.created_at = now;
        m.expires_at = now + jiff::SignedDuration::from_hours(24 * 7);
        m.artifacts.mem.bytes = self.mem;
        let path = self.store.hot_path(&kind, &m.id);
        if !path.exists() {
            self.make_file(&path);
        }
        m.artifacts.mem.tiers.hot = Some(HotTier {
            kind,
            path: path.to_string_lossy().into_owned(),
            extra: Default::default(),
        });
        if !durable {
            m.artifacts.mem.tiers.disk = None;
        }
        crate::snapshots::write_manifest(&self.store, &m).unwrap();
        m.id
    }

    /// A new hot file, already admitted: its data is there, its holes aren't.
    fn make_file(&self, path: &Path) {
        std::fs::File::create(path).unwrap().set_len(self.mem).unwrap();
        self.host.filled.borrow_mut().remove(path);
    }

    /// Re-warms snapshot `m`'s evicted hot tier from its disk tier onto `kind` (as a spawn does), or moves it
    /// there from the other one.
    fn rewarm(&self, m: &mut Manifest, kind: HotKind) {
        let before = self.hot_file_of(&m.id);
        let path = self.store.hot_path(&kind, &m.id);
        self.make_file(&path);
        if let Some(before) = before {
            self.writes(&before);
            std::fs::remove_file(&before).unwrap();
        }
        m.artifacts.mem.tiers.hot = Some(HotTier {
            kind,
            path: path.to_string_lossy().into_owned(),
            extra: Default::default(),
        });
        crate::snapshots::write_manifest(&self.store, m).unwrap();
    }

    /// The hot file a restore of `snapshot` maps now (none for a wake from disk).
    fn hot_file_of(&self, snapshot: &str) -> Option<PathBuf> {
        let m = crate::snapshots::load(&self.store, snapshot).ok()?;
        Self::hot_ready(&m)
            .then(|| m.artifacts.mem.tiers.hot.map(|h| PathBuf::from(h.path)))
            .flatten()
    }

    /// Hot file `path` is about to be written: no live instance may map it.
    fn writes(&self, path: &Path) {
        assert!(
            !self.holders.iter().any(|h| h.maps.as_deref() == Some(path)),
            "{} is written while a live instance maps it\n{}",
            path.display(),
            self.log.join("\n")
        );
    }

    fn hot_ready(m: &Manifest) -> bool {
        crate::snapshots::hot_state(m) == crate::snapshots::HotState::Present
    }

    fn admit_hot(&self, except: &[&str], kind: &HotKind) -> Result<()> {
        crate::instance::with_eviction(
            || crate::snapshots::hot::admit_hot(&self.host, &|| self.live(), kind, self.mem),
            |e| self.evict(except, e),
        )?;
        if *kind != HotKind::Hugetlbfs {
            self.counted();
        }
        Ok(())
    }

    fn start_instance(&mut self, snapshot: &str, on: On) {
        let id = crate::instance::instance_id();
        let mut r = crate::instance::testing::record(&id, None, propel_proto::api::InstanceState::Ready);
        r.instance.snapshot = snapshot.to_owned();
        let lock = crate::instance::testing::put(&self.store.instances(), &id, Some(&r), true).unwrap();
        crate::snapshots::mark_restored(&self.store, snapshot);
        self.run_instance(id, snapshot.to_owned(), lock, on);
    }

    /// Instance `id` (its record there, held by `lock`) maps `snapshot`'s hot file from now on.
    fn run_instance(&mut self, id: String, snapshot: String, lock: crate::fsx::FileLock, on: On) {
        let (maps, res) = (self.hot_file_of(&snapshot), self.on(on.backing));
        let h = Holder {
            on,
            maps,
            instance: Some((id, snapshot, lock)),
            ..Holder::new(res)
        };
        h.holes_credit.set(h.may_fill());
        self.holders.push(h);
    }

    /// Ends holder `i`. An instance's faulted memory goes back to the host and its record goes
    /// (its lock with the returned holder); a hold's use is the step's own to account.
    fn end(&mut self, i: usize) -> Holder {
        let h = self.holders.remove(i);
        self.host.unlinked.set(self.host.unlinked.get() - h.unlinked);
        if let Some((id, _, _)) = &h.instance {
            match h.res {
                Reservation::Hugepages { .. } => self
                    .host
                    .guest_pages
                    .set(self.host.guest_pages.get() - h.consumed),
                _ => self.host.anon.set(self.host.anon.get() - h.consumed),
            }
            let _ = std::fs::remove_dir_all(self.store.instances().join(id));
        }
        h
    }

    /// Holds `res` (no pid: admissions count it whole) until [`Model::end_hold`] by the name
    /// returned.
    fn hold(&mut self, res: Reservation) -> u64 {
        self.hold_on(res, None)
    }

    /// [`Model::hold`] for a server that will map hot file `maps`.
    fn hold_on(&mut self, res: Reservation, maps: Option<PathBuf>) -> u64 {
        self.holds += 1;
        let h = Holder {
            hold: Some(self.holds),
            maps,
            ..Holder::new(res)
        };
        h.holes_credit.set(h.may_fill());
        self.holders.push(h);
        self.holds
    }

    fn held(&mut self, hold: u64) -> &mut Holder {
        let h = self.holders.iter_mut().find(|h| h.hold == Some(hold));
        h.expect("a hold still there")
    }

    fn end_hold(&mut self, hold: u64) {
        let i = self.holders.iter().position(|h| h.hold == Some(hold));
        self.end(i.expect("a hold still there"));
    }

    /// An instance's end: its reservation goes, the pool keeps one instance's worth.
    fn kill(&mut self, i: usize) {
        let h = self.end(i);
        drop(h);
        let linger = crate::backing::pages_for(self.mem / MIB);
        crate::hugepool::release(&self.host, self.live().0 + linger);
    }

    // ---- steps --------------------------------------------------------------------------------

    /// RAM for `parts`, idle hot tiers evicted for it.
    fn ram_room(&self, parts: &[u64], what: RamUse) -> Result<Vec<Reservation>> {
        let need = parts.iter().sum();
        crate::instance::with_eviction(
            || crate::instance::room_on(&self.host, &|| self.live(), 0, need, what),
            |e| self.evict(&[], e),
        )?;
        self.counted();
        let ram = |&bytes| Reservation::Ram { bytes, fc_pid: None };
        Ok(parts.iter().map(ram).collect())
    }

    /// A build's or a hibernate's dump, admitted as the daemon admits it
    /// ([`crate::staging::admit`]): the RAM to hold, and where it goes.
    fn admit_dump(&self, of: DumpOf) -> Result<crate::staging::Admitted<Reservation, DumpStaging>> {
        crate::staging::admit(&mut Dumping(self), of, self.mem)
    }

    /// Room for a dump on the store's disk, if it has any.
    fn dump_space(&self) -> Result<()> {
        if self.host.disk_full.get() {
            return Err(crate::snapshots::hot::no_dump_space("the store", self.mem, 0));
        }
        Ok(())
    }

    /// A build's VM, its room held by `hold`, faults its memory in up to `upto` bytes.
    fn vm_faults(&mut self, hold: u64, upto: u64) {
        let h = self.held(hold);
        let more = upto - h.consumed;
        h.filled = true;
        h.consumed = upto;
        self.host.anon.set(self.host.anon.get() + more);
    }

    /// A build's VM, its room held by `hold`: it faults all its memory in, and is gone.
    fn vm_ran(&mut self, hold: u64, what: &str) {
        self.vm_dumped(hold, what);
        self.vm_off(what);
        self.end_hold(hold);
    }

    /// A build's VM faulted all its memory in and was dumped: its room counts whole again, for
    /// what takes it over, while the VM still ends.
    fn vm_dumped(&mut self, hold: u64, what: &str) {
        self.vm_faults(hold, self.mem);
        self.check(&format!("{what}: the VM ran"));
        self.held(hold).filled = false;
    }

    /// A dumped VM's memory is back.
    fn vm_off(&mut self, what: &str) {
        self.host.anon.set(self.host.anon.get() - self.mem);
        self.check(&format!("{what}: the VM is gone"));
    }

    /// `propel-engine build`: the snapshot VM's RAM held and its memory's copy staged (in RAM, or
    /// on disk), then the hot tier, which takes the VM's room over: nobody is admitted between.
    pub fn build(&mut self, durable: bool) -> Result<String> {
        let b = self.start_build()?;
        self.finish_build(b, durable)
    }

    /// Two builds at once (both `durable` or not): the second's VM is admitted once the first's has
    /// faulted `early` bytes in, and has faulted `faulted` in as the first's hot tier is made.
    /// `false`: it wasn't admitted, and the first went on alone. One whose VM was admitted is never
    /// refused its hot tier.
    pub fn builds_at_once(&mut self, durable: bool, early: u64, faulted: u64) -> Result<bool> {
        let first = self.start_build()?;
        self.vm_faults(first.vm, early);
        let second = self.start_build();
        if let Ok(b) = &second {
            self.vm_faults(b.vm, faulted);
        }
        self.check("two builds at once");
        let mut made = vec![self.finish_build(first, durable)];
        let both = second.is_ok();
        if let Ok(b) = second {
            made.push(self.finish_build(b, durable));
        }
        for r in made {
            if let Err(e) = r {
                assert!(
                    self.host.frag.get() < u64::MAX,
                    "an admitted build was refused its hot tier: {e}\n{}",
                    self.log.join("\n")
                );
                return Err(e);
            }
        }
        Ok(both)
    }

    /// Two builds dumped at once, the second's hot tier made while the first's VM still ends.
    /// Whether that was refused; once that VM is gone, neither is. `None`: one wasn't admitted.
    pub fn builds_ending_at_once(&mut self, durable: bool) -> Result<Option<bool>> {
        let first = self.start_build()?;
        self.vm_faults(first.vm, self.mem);
        let Ok(second) = self.start_build() else {
            return self.finish_build(first, durable).map(|_| None);
        };
        self.vm_dumped(first.vm, "the first build");
        self.vm_dumped(second.vm, "the second build");
        self.vm_off("the second build");
        self.end_hold(second.vm);
        let refused = self.admit_hot(&[], &self.hot_kind()).is_err();
        self.vm_off("the first build");
        self.make_hot(&second, durable)?;
        self.end_hold(first.vm);
        self.make_hot(&first, durable)?;
        Ok(Some(refused))
    }

    fn start_build(&mut self) -> Result<Building> {
        let a = self.admit_dump(DumpOf::Build {
            disk: crate::staging::disk_for(&self.hot_kind(), self.backing.mode == MemoryBacking::File4k),
        })?;
        let vm = self.hold(a.vm.expect("a build's VM is admitted"));
        // The snapshot VM faults its memory in while the file for its copy is allocated, which
        // holds its RAM itself from then on; then the VM is dumped and killed.
        if let Some(copy) = a.copy {
            let copy = self.hold(copy);
            self.host.staging.set(self.host.staging.get() + self.mem);
            self.held(copy).consumed = self.mem;
            self.check("build: allocating the copy");
            self.end_hold(copy);
            self.check("build: the copy is allocated");
        }
        Ok(Building { vm, staged: a.staged })
    }

    fn finish_build(&mut self, b: Building, durable: bool) -> Result<String> {
        self.vm_ran(b.vm, "build");
        self.make_hot(&b, durable)
    }

    /// The hot tier of build `b`, whose VM is gone and its room let go for it.
    fn make_hot(&mut self, b: &Building, durable: bool) -> Result<String> {
        // A copy on tmpfs becomes the hot tier there; any other is filled from the copy.
        let renamed = self.hot_kind() == HotKind::Tmpfs && b.staged == DumpStaging::Ram;
        let admitted = self.backing.first_or(self.backing.mode, &mut |on| match renamed {
            true => Ok(()),
            false => self.admit_hot(&[], &Self::kind(on)),
        });
        if b.staged == DumpStaging::Ram {
            self.host.staging.set(self.host.staging.get() - self.mem);
        }
        admitted.map(|got| self.commit_snapshot(durable, Self::kind(got.on)))
    }

    /// `m`'s hot tier made ready for a server on `backing`, as a spawn's plan does (and a queued spawn again
    /// once it has its turn): room for it and an instance checked first, then re-warmed if it was evicted, or
    /// is of the other kind than what that maps. `false`: lost (memory-only, its hot tier gone).
    fn ensure_warm(&self, m: &mut Manifest, backing: MemoryBacking) -> Result<bool> {
        // As it is by now, as [`snapshots::pin_hot`](crate::snapshots::pin_hot) reads it.
        *m = crate::snapshots::load(&self.store, &m.id)?;
        let kind = Self::kind(backing);
        let there = Self::hot_ready(m);
        let reads_any = backing == MemoryBacking::Uffd4k;
        if there && (reads_any || m.artifacts.mem.tiers.hot.as_ref().is_some_and(|h| h.kind == kind)) {
            return Ok(true);
        }
        if !there && !crate::snapshots::disk_ready(m) {
            return Ok(false);
        }
        // Only for a better one than it has, nothing goes.
        let moves = self
            .backing
            .moves(crate::snapshots::hot_there(m).as_ref(), backing);
        let id = m.id.clone();
        let evict = |e: &PropelError| !moves && self.evict(&[id.as_str()], e);
        let each = self.on(backing);
        let (hot_pages, hot_ram) = crate::snapshots::hot::hot_room(&kind, self.mem);
        let (pages, ram) = crate::checkpoint::room(each, 1, hot_ram);
        let what = RamUse::of(&each).unwrap_or(RamUse::TmpfsHot);
        crate::instance::with_eviction(
            || crate::instance::room_on(&self.host, &|| self.live(), hot_pages + pages, ram, what),
            evict,
        )?;
        if ram > 0 {
            self.counted();
        }
        self.admit_hot(&[id.as_str()], &kind)?;
        self.rewarm(m, kind);
        Ok(true)
    }

    /// Snapshot `id`'s hot tier made ready for a server of it ([`Model::ensure_warm`]), and what that one is
    /// tried on. `None`: gone or lost.
    fn plan(&self, id: &str) -> Result<Option<On>> {
        match crate::snapshots::load(&self.store, id) {
            Ok(m) => self.plan_of(m),
            Err(_) => Ok(None),
        }
    }

    /// [`Model::plan`] of the snapshot whose manifest was read as `m`, a while ago maybe.
    fn plan_of(&self, mut m: Manifest) -> Result<Option<On>> {
        let first = self.first(&m, None);
        let id = m.id.clone();
        let hot = || crate::snapshots::hot_now(&self.store, &id);
        let got =
            (self.backing).first_or_for(first.backing, &hot, 1, &mut |on, _| self.ensure_warm(&mut m, on))?;
        Ok(got.it.then(|| On {
            backing: got.on,
            reason: got.instead.or(first.reason),
        }))
    }

    /// An instance of snapshot `id` admitted: its hot tier made ready ([`Model::plan`]),
    /// then its reservation, evicting idle tiers but `id`'s. What it is on; `None`: gone or lost.
    fn warm_and_admit(&self, id: &str) -> Result<Option<On>> {
        match self.plan(id)? {
            Some(first) => self.on_first_or(first, &mut |on| self.let_in(id, on)).map(Some),
            None => Ok(None),
        }
    }

    /// What a server is on that is tried on `first` first, once `take` got it what it needs.
    fn on_first_or(&self, first: On, take: &mut dyn FnMut(MemoryBacking) -> Result<()>) -> Result<On> {
        let got = self.backing.first_or(first.backing, take)?;
        Ok(On {
            backing: got.on,
            reason: got.instead.or(first.reason),
        })
    }

    /// `propel-engine spawn`: room for the hot tier and the instance checked first, the hot tier
    /// re-warmed if it was evicted, then the instance admitted.
    pub fn spawn(&mut self, id: &str) -> Result<()> {
        if let Some(on) = self.warm_and_admit(id)? {
            self.start_instance(id, on);
        }
        Ok(())
    }

    /// `propel-engine spawn --wait-capacity` behind other waiters: planned as [`Model::spawn`]
    /// (its hot tier made ready), then queued, its record `queued` and nothing pinned.
    pub fn enqueue(&mut self, snap: &str) -> Result<()> {
        if self.plan(snap)?.is_none() {
            return Ok(());
        }
        let (id, lock) = crate::instance::testing::instance_of(
            &self.store.instances(),
            snap,
            propel_proto::api::InstanceState::Starting,
            true,
        );
        self.queue.push_back(Queued::Spawn {
            id,
            snapshot: snap.to_owned(),
            lock,
        });
        Ok(())
    }

    /// `POST /v1/snapshots` with `wait_capacity_ms` behind other waiters (`bake`: its image isn't
    /// cached): it waits for its turn holding nothing.
    pub fn enqueue_build(&mut self, durable: bool, bake: bool) {
        self.queue.push_back(Queued::Build {
            durable,
            baked: !bake,
        });
    }

    /// A build's bake VM: its RAM admitted (idle hot tiers evicted for it), faulted in, gone.
    fn bake(&mut self) -> Result<()> {
        let room = self.ram_room(&[self.mem], RamUse::Build)?;
        let hold = self.hold(room[0]);
        self.vm_ran(hold, "bake");
        Ok(())
    }

    /// The head of the queue takes its turn: its hot tier pinned again (re-warmed if it was
    /// evicted while it queued), then its instance admitted. Refused, it stays the head; its
    /// refusal must be one the requests queued behind it couldn't have helped
    /// ([`Model::check_head_refusal`]).
    pub fn admit_head(&mut self) -> Result<()> {
        let Some(head) = self.queue.front() else {
            return Ok(());
        };
        let snap = match head {
            Queued::Spawn { snapshot, .. } => snapshot.clone(),
            &Queued::Build { durable, baked } => {
                // The bake VM, after which the build queues again at the back; or the snapshot
                // VM, then its hot tier (as [`Model::build`]).
                let r = if baked {
                    self.build(durable).map(drop)
                } else {
                    self.bake()
                };
                if let Err(e) = r {
                    self.check_head_refusal(None, &e);
                    return Err(e);
                }
                self.queue.pop_front();
                if !baked {
                    self.queue.push_back(Queued::Build { durable, baked: true });
                }
                return Ok(());
            }
        };
        match self.warm_and_admit(&snap) {
            Ok(None) => {
                self.give_up(0);
                Ok(())
            }
            Ok(Some(on)) => {
                let Some(Queued::Spawn { id, snapshot, lock }) = self.queue.pop_front() else {
                    unreachable!("the head is a spawn");
                };
                crate::instance::testing::set_record(&self.store.instances(), &id, |r| {
                    r.queued = false;
                    r.instance.state = propel_proto::api::InstanceState::Ready;
                });
                self.run_instance(id, snapshot, lock, on);
                Ok(())
            }
            Err(e) => {
                self.check_head_refusal(Some(&snap), &e);
                Err(e)
            }
        }
    }

    /// The liveness property: the head of the queue (restoring `head`; none for a build) refused `e` while the
    /// idle hot tiers left (none a live instance maps, its own aside) could cover the shortfall
    /// and some of them are only queued requests' — it waited on a request that waits on it.
    /// Which tiers can go is the daemon's rule; which are idle is the model's own truth (its
    /// holders), not the store's records, so a record wrongly counting as a user is caught.
    fn check_head_refusal(&self, head: Option<&str>, e: &PropelError) {
        let Some(short) = crate::snapshots::shortfall_mib(e) else {
            return;
        };
        let idle: Vec<Manifest> = self
            .snapshots()
            .into_iter()
            .filter(|m| {
                head != Some(m.id.as_str())
                    && crate::snapshots::hot_can_leave(&self.store, m, None, &[], None).is_ok()
                    && !self.holders.iter().any(|h| h.snapshot() == Some(m.id.as_str()))
            })
            .collect();
        // What each takes.
        let of = |m: &Manifest| {
            let path = self.store.hot_path(&HotKind::Tmpfs, &m.id);
            let file = self.host.tmpfs_hot_file(&path);
            file.map_or(self.mem, |(len, holes)| len - holes)
        };
        let idle_mib: u64 = idle.iter().map(of).sum::<u64>() / MIB;
        let queued: Vec<&str> = idle
            .iter()
            .map(|m| m.id.as_str())
            .filter(|id| self.queue.iter().any(|q| q.snapshot() == Some(*id)))
            .collect();
        assert!(
            idle_mib < short || queued.is_empty(),
            "the head of the queue was refused ({e}) while idle hot tiers of {idle_mib} MiB, \
             {queued:?} only queued requests', could have covered it\n{}",
            self.log.join("\n")
        );
    }

    /// A queued request whose `--wait-capacity` ran out (or whose client went away) leaves.
    pub fn give_up(&mut self, i: usize) {
        if let Some(Queued::Spawn { id, lock, .. }) = self.queue.remove(i) {
            drop(lock);
            let _ = std::fs::remove_dir_all(self.store.instances().join(&id));
        }
    }

    /// Every queued request leaves.
    fn drain_queue(&mut self) {
        while !self.queue.is_empty() {
            self.give_up(0);
        }
    }

    /// Requests queued for capacity.
    pub fn queued(&self) -> usize {
        self.queue.len()
    }

    /// `propel-engine reset` of instance `i`: its room held for the successor before its VM goes
    /// (the daemon's placeholder), the snapshot's hot tier pinned by the plan (its tier lock), and
    /// whatever the race lets in meanwhile (`build`: a concurrent build, refused or not); then the
    /// successor takes the room over. It is never refused: what its predecessor held is its own.
    pub fn reset(&mut self, i: usize, build: Option<bool>) -> Result<()> {
        let snap = self.holders[i].snapshot().unwrap().to_owned();
        let was = self.holders[i].on.clone();
        let m = crate::snapshots::load(&self.store, &snap)?;
        let first = self.first(&m, Some(&was));
        let each = self.on(first.backing);
        let _plan =
            crate::fsx::lock_file_shared(&crate::snapshots::tier_lock_path(&self.store, &snap)).unwrap();
        let held = self.hold_on(each, self.hot_file_of(&snap));
        // Its memory is back once it is gone, but not what it filled of the hot file, which the successor maps too: that
        // one goes on with what is left of what the server was counted with.
        let left = self.holders[i].holes_credit.get();
        self.held(held).holes_credit.set(left);
        self.kill(i);
        self.hand_over_ram(was.backing, first.backing);
        if let Some(durable) = build {
            let _ = self.build(durable);
        }
        // More again if somebody was let in, beside all of it.
        let left = self.held(held).holes_credit.get();
        self.end_hold(held);
        let on = (self.on_first_or(first, &mut |on| self.take_over(each, &snap, on))).unwrap_or_else(|e| {
            panic!(
                "a reset's successor was refused its predecessor's room: {e}\n{}",
                self.log.join("\n")
            )
        });
        self.start_instance(&snap, on);
        let successor = self.holders.last().expect("it was started");
        successor.holes_credit.set(left);
        Ok(())
    }

    /// `propel-engine reset --snapshot` of instance `i` into `snap`: what that needs beyond what the old server
    /// leaves is admitted while it runs ([`crate::instance::host::hold_room_after`]), and a refusal leaves it be.
    /// With `more` memory than the old one, it is killed again at once: all others here have the same.
    pub fn reset_into(&mut self, i: usize, snap: &str, more: u64) -> Result<()> {
        let was = self.holders[i].on.clone();
        let mut m = crate::snapshots::load(&self.store, snap)?;
        let first = self.first(&m, Some(&was));
        if !self.ensure_warm(&mut m, first.backing)? {
            return Ok(());
        }
        self.mem += more;
        let r = self.replace(i, snap, first);
        self.mem -= more;
        if more > 0 && r.is_ok() {
            self.kill(self.holders.len() - 1);
        }
        r
    }

    /// Instance `i` ends for one of `snap`, on `first` at best.
    fn replace(&mut self, i: usize, snap: &str, first: On) -> Result<()> {
        let was = self.holders[i].on.clone();
        let _plan =
            crate::fsx::lock_file_shared(&crate::snapshots::tier_lock_path(&self.store, snap)).unwrap();
        let maps = self.hot_file_of(snap);
        let old = (self.holders[i].res, self.holders[i].consumed);
        let first = self.on_first_or(first, &mut |on| {
            let each = self.on(on);
            let new = self.claim(each, maps.as_deref());
            let go_back = crate::checkpoint::leaves_the_pool(was.backing, on)
                && !crate::checkpoint::needs_room_beside(was.backing, on, &self.host);
            let (pages, ram) = old.0.lacks_for(old.1, &each, go_back);
            let what = RamUse::of(&each).unwrap_or(RamUse::Guest4k);
            crate::instance::with_eviction(
                || {
                    let holes =
                        crate::instance::share_of_holes(&self.claims(), &new, &|name| self.file(name));
                    crate::instance::room_on(&self.host, &|| self.live(), pages, ram + holes, what)
                },
                |e| self.evict(&[snap], e),
            )
        })?;
        self.counted();
        let each = self.on(first.backing);
        let held = self.hold_on(each, maps);
        self.kill(i);
        self.hand_over_ram(was.backing, first.backing);
        self.end_hold(held);
        let on = (self.on_first_or(first, &mut |on| self.take_over(each, snap, on))).unwrap_or_else(|e| {
            panic!(
                "a reset into {snap} was let in, and refused once the old server was gone: {e}\n{}",
                self.log.join("\n")
            )
        });
        self.start_instance(snap, on);
        Ok(())
    }

    /// An instance of `snapshot` admitted on `backing` in the room `held` for it, as the daemon does
    /// ([`crate::instance::host::admit_over`]).
    fn take_over(&self, held: Reservation, snapshot: &str, backing: MemoryBacking) -> Result<()> {
        match held.has_ram_for(&self.on(backing)) {
            true => Ok(()),
            false => self.let_in(snapshot, backing),
        }
    }

    /// A server on `was` is gone whose successor is on `on`.
    fn hand_over_ram(&self, was: MemoryBacking, on: MemoryBacking) {
        if crate::checkpoint::leaves_the_pool(was, on) {
            crate::hugepool::release(&self.host, self.live().0);
        }
    }

    /// Instance `i` faults in `n` more (up to its memory). Whether it is still there: with nothing left the
    /// kernel ends somebody ([`Model::kernel_ends_one`]), and then goes on.
    fn fault_holder(&mut self, mut i: usize, n: u64) -> bool {
        let mut n = n.min(self.holders[i].size() - self.holders[i].consumed);
        if matches!(self.holders[i].res, Reservation::Hugepages { .. }) {
            self.holders[i].consumed += n;
            self.host.guest_pages.set(self.host.guest_pages.get() + n);
            return true;
        }
        loop {
            let h = &mut self.holders[i];
            let now = n.min(self.host.available());
            h.consumed += now;
            self.host.anon.set(self.host.anon.get() + now);
            self.beyond
                .set(self.beyond.get() + now.saturating_sub(h.credit.get()));
            h.credit.set(h.credit.get().saturating_sub(now));
            if let Reservation::Server { loads, .. } = h.res
                && h.consumed >= loads / 4 * 3
            {
                // It answers by now, without all that was counted for it.
                h.res = h.res.started();
            }
            n -= now;
            if n == 0 {
                return true;
            }
            let gone = self.kernel_ends_one();
            if gone == i {
                return false;
            }
            i -= usize::from(gone < i);
        }
    }

    /// Whom the kernel ends with nothing left: who has the most, their [`crate::oom::Who`] counted in.
    fn victim(&self) -> Option<usize> {
        let score = |h: &Holder| {
            let who = match (&h.instance, h.res) {
                (Some(_), Reservation::Hugepages { .. }) => Who::PooledServer,
                (Some(_), _) => Who::Server,
                (None, _) => Who::Helper,
            };
            let has = match h.res {
                Reservation::Hugepages { .. } => 0,
                _ => h.consumed,
            };
            has.cast_signed() + who.adj() * (self.host.ram / 1000).cast_signed()
        };
        (0..self.holders.len())
            .filter(|&i| self.holders[i].is_instance() || self.holders[i].filled)
            .max_by_key(|&i| score(&self.holders[i]))
    }

    /// Nothing is left: the kernel ends a server, whose memory is free again. Which one it was.
    fn kernel_ends_one(&mut self) -> usize {
        assert!(
            self.room == RoomPolicy::Expected && self.beyond.get() > OOM_FLOOR,
            "out of memory with {} MiB taken beyond what servers were counted with\n{}",
            self.beyond.get() / MIB,
            self.log.join("\n")
        );
        let i = self.victim().expect("somebody has the memory");
        self.log.push(format!(
            "the kernel ends a server that has {} MiB",
            self.holders[i].consumed / MIB
        ));
        self.kill(i);
        self.ended += 1;
        i
    }

    /// Instance `i` writes to `n` bytes of its hot file's holes (as many as there are, and as there is
    /// memory for).
    fn fill_holes(&self, i: usize, n: u64) {
        let Some(file) = self.holders[i].maps.clone() else {
            return;
        };
        let holes = self.host.tmpfs_hot_file(&file).map_or(0, |(_, holes)| holes);
        let n = n.min(holes).min(self.host.available());
        *self.host.filled.borrow_mut().entry(file).or_default() += n;
        let credit = &self.holders[i].holes_credit;
        self.beyond
            .set(self.beyond.get() + n.saturating_sub(credit.get()));
        credit.set(credit.get().saturating_sub(n));
    }

    /// A live instance faults in part of its memory.
    pub fn fault(&mut self, rng: &mut Rng) {
        let live: Vec<usize> = (0..self.holders.len())
            .filter(|&i| self.holders[i].is_instance())
            .collect();
        if live.is_empty() {
            return;
        }
        let i = live[rng.below(live.len() as u64) as usize];
        if self.backing.mode == MemoryBacking::File4k && rng.chance(30) {
            self.fill_holes(i, rng.below(self.mem / 2));
        }
        let left = self.holders[i].size() - self.holders[i].consumed;
        if left > 0 {
            let n = 1 + rng.below(left);
            self.fault_holder(i, n);
        }
    }

    /// `propel-engine snap [--fork N]` ([`Model::checkpoint_racing`], no race).
    pub fn checkpoint(&mut self, i: usize, forks: u32) -> Result<()> {
        self.checkpoint_racing(i, forks, Race::default()).map(drop)
    }

    /// `propel-engine snap [--fork N]` of instance `i`, as the daemon runs it: a memory plan admitted
    /// with the forks' room ([`crate::checkpoint::admit`]); then (`race`) a restore of the parent
    /// meanwhile, a refusal before the pause; the dump (in RAM, or on disk), the VM's end, the hot
    /// tier filled (a handed-over one only now: nothing maps it), the commit, and the instance
    /// carries on from the new snapshot. Returns the plan.
    pub fn checkpoint_racing(&mut self, i: usize, forks: u32, race: Race) -> Result<MemPlan> {
        let (source, parent) = match &self.holders[i].instance {
            Some((id, snap, _)) => (id.clone(), snap.clone()),
            None => unreachable!("a checkpoint of a hold"),
        };
        let new_id = crate::store::snapshot_id();
        let was = self.holders[i].on.clone();
        let backing = self.backing.clone();
        let follows = |kind: &HotKind| backing.first(Some(kind), For::Held(&was));
        let got = backing.first_or(backing.mode, &mut |on| {
            let kind = Self::kind(on);
            let new_hot = self.store.hot_path(&kind, &new_id);
            let fork = self.claim(self.on(on), Some(&new_hot));
            let its = follows(&kind).backing;
            let beside = crate::checkpoint::needs_room_beside(was.backing, its, &self.host);
            let ctx = PlanCtx {
                parent: &parent,
                source: &source,
                kind: &kind,
                hot_path: &new_hot,
                mem: self.mem,
                fork: &fork,
                forks: forks + u32::from(beside),
                falls_back: backing.fallback.is_some_and(|other| other != on),
            };
            let mut a = crate::checkpoint::admit(&mut PlanModel { model: self }, &ctx)?;
            let room = beside.then(|| a.fork_rooms.pop()).flatten();
            Ok((a, room, kind, new_hot))
        })?;
        let forks_on = On {
            backing: got.on,
            reason: got.instead,
        };
        let (a, successor_room, kind, new_hot) = got.it;
        let successor_on = follows(&kind);
        let plan = a.plan;
        let rehomed = match a.hot {
            NewHot::Fresh(()) => None,
            NewHot::Parent(r) => Some(r),
        };
        if let Some(r) = &rehomed {
            // The VM's mapping follows the file.
            self.holders[i].maps = Some(r.path.clone());
        }
        // The staging file is allocated once admitted, before the drain, and holds its RAM itself.
        if let Some(room) = a.staging_room {
            self.host.staging.set(self.host.staging.get() + self.mem);
            self.end_hold(room);
        }
        self.check("checkpoint: admitted and staged");
        self.host.anon.set(self.host.anon.get() - race.frees);
        if race.prep {
            self.tidy(i);
        }
        if race.spawn_parent {
            // A restore of the parent meanwhile: it maps the parent's file, or re-warms it from
            // its disk tier when it was handed over (never the checkpoint's).
            match self.spawn(&parent) {
                Ok(()) => self.check("checkpoint: the parent restored meanwhile"),
                Err(e) => assert_eq!(e.code(), ErrorCode::CapacityExhausted, "{e}"),
            }
        }
        if race.refuse {
            if !plan.on_disk() {
                self.host.staging.set(self.host.staging.get() - self.mem);
            }
            for r in a.fork_rooms.into_iter().chain(successor_room) {
                self.end_hold(r);
            }
            self.refused_before_the_pause(i, &new_hot, &kind, rehomed);
            return Ok(plan);
        }
        // Pause, snapshot into the staging file, kill.
        let res = self.on(successor_on.backing);
        let maps = (successor_on.backing == MemoryBacking::File4k).then(|| new_hot.clone());
        let room = successor_room.unwrap_or_else(|| self.hold_on(res, maps));
        let old = self.end(i);
        // In the same step, before anyone is woken ([`crate::instance::host::Admission::give_pages_back`]).
        self.hand_over_ram(was.backing, successor_on.backing);
        if race.waits {
            match self.spawn(&parent) {
                Ok(()) => self.check("checkpoint: another start as the server ended"),
                Err(e) => assert_eq!(e.code(), ErrorCode::CapacityExhausted, "{e}"),
            }
        }
        // The parent that was restored meanwhile may have made the pool larger, for a hot tier of its own.
        let grown = self.host.grown.get();
        // The hot tier: a handed-over file is written only now that nothing maps it.
        if plan.takes_parent() {
            self.writes(&new_hot);
        }
        if !plan.on_disk() {
            self.host.staging.set(self.host.staging.get() - self.mem);
        }
        // The successor takes over the reservation, untouched again.
        drop(old);
        let new = self.commit_snapshot_as(new_id, true, kind);
        self.check("checkpoint: committed");
        if plan.takes_parent() {
            assert!(
                self.host.grown.get() <= grown,
                "a handed-over hot tier grew the pool\n{}",
                self.log.join("\n")
            );
        }
        self.end_hold(room);
        let on =
            (self.on_first_or(successor_on, &mut |on| self.take_over(res, &new, on))).unwrap_or_else(|e| {
                panic!(
                    "a checkpoint's successor was refused its predecessor's room: {e}\n{}",
                    self.log.join("\n")
                )
            });
        self.start_instance(&new, on);
        // The forks: each admits itself as its hold goes.
        let each = self.on(forks_on.backing);
        for r in a.fork_rooms {
            self.end_hold(r);
            if self.take_over(each, &new, forks_on.backing).is_ok() {
                self.start_instance(&new, forks_on.clone());
            }
        }
        Ok(plan)
    }

    /// Instance `i`'s checkpoint refused before the pause (its players stayed): the hot file made
    /// for it goes, a handed-over one back to its parent, and the instance runs on.
    fn refused_before_the_pause(
        &mut self,
        i: usize,
        new_hot: &Path,
        kind: &HotKind,
        rehomed: Option<crate::snapshots::Rehomed>,
    ) {
        let pages = crate::hugepool::pages_for_bytes(self.mem);
        let env = Env {
            mapped: rehomed.is_some().then_some((new_hot, pages)),
            ..self.env()
        };
        match &rehomed {
            Some(r) => match crate::snapshots::rehome_give_back(&self.store, r, &env, || false) {
                crate::snapshots::GaveBack::Returned => {
                    self.holders[i].maps = Some(PathBuf::from(&r.hot.path));
                }
                crate::snapshots::GaveBack::Removed => {
                    // The parent was re-warmed meanwhile: the instance maps a removed file.
                    self.holders[i].maps = None;
                    self.holders[i].unlinked = pages;
                }
            },
            None => {
                crate::snapshots::remove_hot_file(&self.store, new_hot, kind, &env);
            }
        }
        self.check("checkpoint: refused before the pause");
    }

    /// Instance `i` tidies up before it is saved, if there is room for that: it may touch all of its memory, and
    /// fill every hole of its hot file.
    fn tidy(&mut self, i: usize) {
        let (res, used, all) = {
            let h = &self.holders[i];
            (h.res, h.consumed, h.size())
        };
        let claims = self.claims();
        let holes = crate::instance::holes_of(&claims, &claims[i], &|name| self.file(name));
        let Ok(rest) = crate::instance::all_of_on(&self.host, &|| self.live(), &res, used, holes) else {
            return;
        };
        if rest > 0 {
            // It was let in on them, beside everybody else.
            self.counted();
            self.holders[i].credit.set(all - used);
            self.holders[i].holes_credit.set(holes.all);
            self.check("may tidy up");
        }
        self.fill_holes(i, holes.all);
        assert!(self.fault_holder(i, all - used), "it was ended as it tidied up");
        self.check("tidied up");
    }

    /// `propel-engine hibernate` of a 4 KiB instance: where its memory is staged admitted before the
    /// pause.
    pub fn hibernate(&mut self, i: usize) -> Result<()> {
        self.tidy(i);
        let a = self.admit_dump(DumpOf::Hibernate { disk: true })?;
        if a.staged == DumpStaging::Ram {
            let copy = self.hold(a.copy.expect("a copy in RAM is held"));
            self.host.staging.set(self.host.staging.get() + self.mem);
            self.held(copy).consumed = self.mem;
            self.check("hibernate: allocating the copy");
            self.end_hold(copy);
        }
        self.check("hibernate: staged");
        self.kill(i);
        self.check("hibernate: the VM is gone");
        if a.staged == DumpStaging::Ram {
            self.host.staging.set(self.host.staging.get() - self.mem);
        }
        Ok(())
    }

    /// `propel-engine snapshots rm`: refused (`in_use`) while a live instance restores from it.
    pub fn rm(&mut self, id: &str) -> Result<()> {
        crate::snapshots::rm(&self.store, id, None, &self.env()).map(drop)
    }

    /// The memory keeper ([`crate::daemon::keeper`]) whatever it has seen: some idle hot tiers go,
    /// and every page nothing holds or was promised.
    pub fn tend(&mut self, rng: &mut Rng) {
        let env = self.env();
        for t in crate::snapshots::hot_tiers(&self.store) {
            if !t.idle || rng.chance(50) {
                continue;
            }
            assert!(
                !self.holders.iter().any(|h| h.snapshot() == Some(t.id.as_str())),
                "{} is idle, which a live instance maps",
                t.id
            );
            assert!(crate::snapshots::evict_idle(&self.store, &t.id, "a test", &env).is_some());
        }
        crate::hugepool::release(&self.host, self.live().0);
    }

    /// The VM rebooted (or the daemon's host did): no instance, the pool back to its baseline,
    /// Propel's record of its growth gone with `/run`, every hot file gone.
    pub fn reboot(&mut self) {
        while !self.holders.is_empty() {
            self.end(0);
        }
        self.drain_queue();
        self.host.persistent.set(self.host.baseline);
        self.host.grown.set(0);
        self.host.staging.set(0);
        for kind in [HotKind::Hugetlbfs, HotKind::Tmpfs] {
            let dir = self.store.hot_dir(&kind);
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
        }
    }

    /// `propel-engine serve`'s pre-warm at start: the daemon's pick
    /// ([`crate::snapshots::prewarm_candidate`]), when its hot tier is gone, is re-warmed only if
    /// the hot tier and one instance fit as things are — it never evicts, and a refusal is no
    /// error. (The daemon also skips one that would leave the host short: a choice, not a
    /// capacity rule.) Returns whether it re-warmed one.
    pub fn prewarm(&mut self) -> bool {
        let Some(mut m) = crate::snapshots::prewarm_candidate(&self.store, self.snapshots())
            .filter(|m| !Self::hot_ready(m))
        else {
            return false;
        };
        let kind = self.hot_kind();
        let (hot_pages, hot_ram) = crate::snapshots::hot::hot_room(&kind, self.mem);
        let each = self.reservation();
        let (pages, ram) = crate::checkpoint::room(each, 1, hot_ram);
        let what = RamUse::of(&each).unwrap_or(RamUse::TmpfsHot);
        let hot_before = self.snapshots().iter().filter(|m| Self::hot_ready(m)).count();
        let fits = crate::instance::room_on(&self.host, &|| self.live(), hot_pages + pages, ram, what)
            .and_then(|()| crate::snapshots::hot::admit_hot(&self.host, &|| self.live(), &kind, self.mem));
        if fits.is_err() {
            return false;
        }
        if kind != HotKind::Hugetlbfs {
            self.counted();
        }
        self.rewarm(&mut m, kind);
        let hot_after = self.snapshots().iter().filter(|m| Self::hot_ready(m)).count();
        assert_eq!(hot_after, hot_before + 1, "a pre-warm evicted a hot tier");
        true
    }

    /// One random step; refusals are checked, anything else fails the run.
    pub fn step(&mut self, rng: &mut Rng) -> Outcome {
        self.host
            .frag
            .set(if rng.chance(20) { rng.below(2048) } else { u64::MAX });
        self.host.disk_full.set(rng.chance(20));
        let before = self.state();
        let snaps = self.snapshots();
        let instances: Vec<usize> = (0..self.holders.len())
            .filter(|&i| self.holders[i].is_instance())
            .collect();
        let pick_snap = |rng: &mut Rng| {
            (!snaps.is_empty()).then(|| snaps[rng.below(snaps.len() as u64) as usize].id.clone())
        };
        let pick_inst = |rng: &mut Rng| {
            (!instances.is_empty()).then(|| instances[rng.below(instances.len() as u64) as usize])
        };
        let (what, r): (String, Result<()>) = match rng.below(100) {
            0..5 => {
                let durable = rng.chance(85);
                let (early, faulted) = (rng.below(self.mem), rng.below(self.mem));
                (
                    format!(
                        "two builds at once ({} MiB in, {} MiB in)",
                        early / MIB,
                        faulted / MIB
                    ),
                    self.builds_at_once(durable, early, faulted).map(drop),
                )
            }
            5..15 => {
                let durable = rng.chance(85);
                ("build".into(), self.build(durable).map(drop))
            }
            15..32 => match pick_snap(rng) {
                Some(s) => (format!("spawn {s}"), self.spawn(&s)),
                None => return Outcome::Skipped,
            },
            32..36 => match pick_snap(rng) {
                Some(s) if rng.chance(75) => (format!("queue a spawn of {s}"), self.enqueue(&s)),
                _ => {
                    let (durable, bake) = (rng.chance(85), rng.chance(50));
                    self.enqueue_build(durable, bake);
                    (
                        format!("queue a build (durable: {durable}, bake: {bake})"),
                        Ok(()),
                    )
                }
            },
            36..40 if !self.queue.is_empty() => {
                if rng.chance(15) {
                    let i = rng.below(self.queue.len() as u64) as usize;
                    self.give_up(i);
                    (format!("queued request {i} gives up"), Ok(()))
                } else {
                    ("the head of the queue takes its turn".into(), self.admit_head())
                }
            }
            36..40 => return Outcome::Skipped,
            40..43 => {
                self.tend(rng);
                ("the memory keeper looks".into(), Ok(()))
            }
            43..52 => {
                self.fault(rng);
                ("fault".into(), Ok(()))
            }
            // (A server with a volume isn't reset, nor checkpointed.)
            52..60 => match pick_inst(rng).filter(|&i| self.holders[i].snapshot() != Some(WOKEN)) {
                Some(i) if rng.chance(30) => match pick_snap(rng) {
                    Some(s) => {
                        let more = if rng.chance(50) { self.mem / 4 } else { 0 };
                        (
                            format!("reset into {s} (+{} MiB)", more / MIB),
                            self.reset_into(i, &s, more),
                        )
                    }
                    None => return Outcome::Skipped,
                },
                Some(i) => {
                    let build = rng.chance(60).then(|| rng.chance(85));
                    (
                        format!("reset (build meanwhile: {build:?})"),
                        self.reset(i, build),
                    )
                }
                None => return Outcome::Skipped,
            },
            60..72 => match pick_inst(rng) {
                Some(i) => {
                    self.kill(i);
                    ("kill".into(), Ok(()))
                }
                None => return Outcome::Skipped,
            },
            72..80 => match pick_inst(rng).filter(|&i| self.holders[i].snapshot() != Some(WOKEN)) {
                Some(i) => {
                    let forks = u32::try_from(rng.below(3)).unwrap();
                    let race = Race {
                        frees: 0,
                        spawn_parent: rng.chance(20),
                        prep: rng.chance(30),
                        refuse: rng.chance(15),
                        waits: rng.chance(20),
                    };
                    let r = self.checkpoint_racing(i, forks, race);
                    (
                        format!("snap --fork {forks} ({race:?}): {:?}", r.as_ref().ok()),
                        r.map(drop),
                    )
                }
                None => return Outcome::Skipped,
            },
            80..86 => match pick_inst(rng) {
                Some(i) if self.backing.mode != MemoryBacking::Hugetlb2m => {
                    ("hibernate".into(), self.hibernate(i))
                }
                _ => return Outcome::Skipped,
            },
            86..90 => {
                // A wake of a hibernated (disk-only) instance: admitted, no hot tier.
                // Its memory comes from disk, whatever the backing.
                let on = On {
                    backing: MemoryBacking::Uffd4k,
                    reason: None,
                };
                let r = self.let_in(WOKEN, on.backing);
                if r.is_ok() {
                    self.start_instance(WOKEN, on);
                }
                ("wake".into(), r)
            }
            90..97 => match pick_snap(rng) {
                Some(s) => {
                    let r = self.rm(&s);
                    match r {
                        Err(e) if e.code() == ErrorCode::InUse => ("rm (in use)".into(), Ok(())),
                        r => (format!("rm {s}"), r),
                    }
                }
                None => return Outcome::Skipped,
            },
            _ => {
                self.reboot();
                let warmed = self.prewarm();
                (format!("reboot (pre-warmed: {warmed})"), Ok(()))
            }
        };
        let out = match r {
            Ok(()) => Outcome::Done,
            Err(e) => {
                self.check_refusal(&what, &e, &before);
                Outcome::Refused(e.to_string())
            }
        };
        self.log.push(format!("{what}: {out:?}"));
        self.check(&what);
        out
    }

    /// What a refusal must leave as it was. (A server that starts may have answered meanwhile.)
    fn state(&self) -> (Vec<(Option<String>, Reservation)>, u64) {
        let id = |h: &Holder| h.instance.as_ref().map(|(id, _, _)| id.clone());
        (
            self.holders.iter().map(|h| (id(h), h.res.started())).collect(),
            self.host.grown.get(),
        )
    }

    fn check_refusal(&self, what: &str, e: &PropelError, before: &(Vec<(Option<String>, Reservation)>, u64)) {
        let ctx = || format!("{what}: {e}\n{}", self.log.join("\n"));
        assert_eq!(e.code(), ErrorCode::CapacityExhausted, "{}", ctx());
        let (now, grown) = self.state();
        // A checkpoint refused after the pause is not a refusal: none is, here (the model admits
        // everything up front, as the daemon does).
        assert_eq!(
            now,
            before.0,
            "a refusal left instances or holds behind: {}",
            ctx()
        );
        assert!(grown <= before.1, "a refusal grew the pool: {}", ctx());
        let PropelError::CapacityExhausted { unit, resource, .. } = e else {
            unreachable!()
        };
        let expected: &[&str] = match unit.as_str() {
            "pages" => &[crate::hugepool::MEMORY],
            "MiB" => &[
                RamUse::Build.resource(),
                RamUse::Guest4k.resource(),
                RamUse::CheckpointStaging.resource(),
                RamUse::HibernateStaging.resource(),
                RamUse::TmpfsHot.resource(),
                crate::snapshots::hot::DUMP_SPACE,
            ],
            other => panic!("unit {other:?}: {}", ctx()),
        };
        assert!(
            expected.iter().any(|r| resource.starts_with(r)),
            "resource {resource:?} for {unit}: {}",
            ctx()
        );
        assert!(!resource.contains("gVisor"), "a foreign backend: {}", ctx());
    }

    /// What always holds.
    pub fn check(&self, after: &str) {
        let ctx = || format!("after {after}\n{:#?}\n{}", self.host, self.log.join("\n"));
        let h = &self.host;
        assert_eq!(
            h.persistent.get(),
            h.baseline + h.grown.get(),
            "every page Propel grew is recorded, and only those: {}",
            ctx()
        );
        // Nothing here takes a page as the pool shrinks, so a surplus one is miscounted.
        assert_eq!(h.pool(), h.persistent.get(), "surplus pages: {}", ctx());
        let (pages, bytes) = self.sure();
        assert!(
            h.free_pages() >= pages,
            "the pool can't deliver the {pages} pages live guests may still fault: {}",
            ctx()
        );
        assert!(
            h.available() + self.beyond.get() >= bytes + OOM_FLOOR,
            "MemAvailable {} MiB (servers took {} beyond what they were counted with) can't cover {} MiB \
             live guests can count on plus {} MiB: {}",
            h.available() / MIB,
            self.beyond.get() / MIB,
            bytes / MIB,
            OOM_FLOOR / MIB,
            ctx()
        );
        assert!(
            self.room == RoomPolicy::Expected || self.beyond.get() == 0,
            "a server counted whole took more: {}",
            ctx()
        );
        for h in &self.holders {
            if let (Some((_, snap, _)), Some(file)) = (&h.instance, &h.maps) {
                assert!(
                    std::fs::metadata(file).is_ok_and(|m| m.len() == self.mem),
                    "{snap}'s hot file {} went while an instance maps it: {}",
                    file.display(),
                    ctx()
                );
            }
        }
    }

    /// Everything stopped and removed: the pool back to its baseline, nothing recorded.
    pub fn teardown(&mut self) {
        self.drain_queue();
        while let Some(i) = self.holders.iter().position(Holder::is_instance) {
            self.kill(i);
        }
        for m in self.snapshots() {
            self.rm(&m.id).unwrap();
        }
        crate::hugepool::release(&self.host, 0);
        assert_eq!(
            (self.host.pool(), self.host.grown.get()),
            (self.host.baseline, 0),
            "no 2 MiB page leaked\n{}",
            self.log.join("\n")
        );
        assert_eq!((self.host.anon.get(), self.host.guest_pages.get()), (0, 0));
    }

    pub fn instances(&self) -> usize {
        self.holders.iter().filter(|h| h.is_instance()).count()
    }
}

/// The model as a checkpoint is admitted on it.
struct PlanModel<'a> {
    model: &'a mut Model,
}

/// The model as a [`DumpHost`]: what it admits, the step holds and stages itself.
struct Dumping<'a>(&'a Model);

impl DumpHost for Dumping<'_> {
    type Room = Reservation;
    type Staged = DumpStaging;

    fn room(&mut self, parts: &[u64], what: RamUse) -> Result<Vec<Reservation>> {
        self.0.ram_room(parts, what)
    }
    fn in_ram(&mut self, copy: Option<Reservation>) -> Result<(DumpStaging, Option<Reservation>)> {
        Ok((DumpStaging::Ram, copy))
    }
    fn disk_space(&mut self, _: u64) -> Result<()> {
        self.0.dump_space()
    }
    fn on_disk(&mut self) -> Result<DumpStaging> {
        Ok(DumpStaging::Disk)
    }
}

impl PlanHost for PlanModel<'_> {
    type Room = u64;
    type Fresh = ();
    type Dump = ();

    fn store(&self) -> &Store {
        &self.model.store
    }
    fn hold(&mut self, pages: u64, ram: u64, holds: &[Claim]) -> Result<Vec<u64>> {
        let m = &mut *self.model;
        crate::instance::room_on(&m.host, &|| m.live(), pages, ram, RamUse::CheckpointStaging)?;
        if ram > 0 {
            m.counted();
        }
        let dir = m.host.tmpfs_hot.clone();
        let file = |c: &Claim| c.hot.as_ref().map(|u| dir.join(u.file()));
        Ok(holds.iter().map(|c| m.hold_on(c.res, file(c))).collect())
    }
    fn let_go(&mut self, rooms: Vec<u64>) {
        for r in rooms {
            self.model.end_hold(r);
        }
    }
    fn evict(&mut self, except: &[&str], short: &PropelError) -> bool {
        self.model.evict(except, short)
    }
    fn fresh_hot(&mut self, c: &PlanCtx<'_>) -> Result<()> {
        if *c.kind == HotKind::Hugetlbfs {
            self.model.admit_hot(&[c.parent], c.kind)?;
            let f = std::fs::File::create(c.hot_path).unwrap();
            f.set_len(c.mem).unwrap();
        }
        Ok(())
    }
    fn dump_on_disk(&mut self, _: u64) -> Result<()> {
        self.model.dump_space()
    }
    /// The model writes disk tiers at once.
    fn finish_disk_tier(&mut self, id: &str) -> Result<()> {
        unreachable!("{id}'s disk tier is pending")
    }
}

#[cfg(test)]
mod tests;
