//! Mid-game checkpoints (`propel-engine snap`, `POST /v1/instances/{id}/checkpoint`): what is
//! decided before a running instance is touched, and the manifest of the snapshot it becomes.
//!
//! A checkpoint applies to an instance without a volume. The daemon admits one memory plan and
//! any forks first (a shortfall is `capacity_exhausted` before any player is touched), then
//! runs a zero-kick reset's hand-off with a snapshot in the middle: the slot's gate drains,
//! connected players are sent `minecraft:transfer` and their reconnects held, the server is
//! given time to see them leave, the VM is paused, snapshotted and killed (never resumed), the
//! memory goes into the hot tier, the manifest is committed, and a successor is restored from
//! the new snapshot in the same slot. Its `reset` target is the new snapshot.
//!
//! **Memory plans** ([`PLANS`], [`admit`]). The new hot tier is a fresh file
//! ([`CheckpointHot::Fresh`]: its pages admitted beside the parent's, which the running VM still
//! maps) or the parent's own file handed over ([`CheckpointHot::Parent`],
//! [`crate::snapshots::rehome_take`]: no new pages at all, only when the parent's disk tier is
//! ready and the checkpointed instance is its only user; the parent re-warms from its disk tier
//! later, like an evicted tier, and the file is rewritten in place only where the memory
//! differs, [`crate::snapshots::hot::refill`]). The dump is staged in RAM
//! ([`DumpStaging::Ram`]: tmpfs, fast) or on the store's disk ([`DumpStaging::Disk`]:
//! preallocated there, page cache the kernel reclaims, no RAM admitted). The first plan
//! admitted wins: the parent's hot tier is kept first, then speed counts — Fresh+Ram (the fast
//! path), Fresh+Disk, Parent+Ram, Parent+Disk. Every plan evicts the other idle hot tiers before
//! it is refused, never the parent's. So a 2 GiB guest on a 6 GiB VM, which has room for neither
//! a second hot tier nor a RAM copy, is checkpointed with no new RAM or hugepages. On a 4 KiB
//! host there is Fresh+Ram alone: its tmpfs dump becomes the hot tier, so no other plan takes less.
//!
//! The new snapshot shares everything but its memory and device state with its parent: the
//! same server image and fingerprint (its writes live in the guest's RAM overlay), the parent's
//! `max_age`, and `lineage: {kind: "checkpoint", parent_snapshot, instance, metadata_version}`
//! among the manifest's open fields.

use crate::instance::{Claim, Reservation};
use crate::manifest::{FileDigest, HotKind, HotTier, Lifecycle, Manifest, SnapshotState};
use crate::snapshots::{HotStays, Rehomed};
use crate::store::Store;
use crate::{PropelError, Result};
use jiff::{SignedDuration, Timestamp};
use propel_proto::api::{
    CheckpointHot, CheckpointMemory, CheckpointRequest, DumpStaging, MAX_SPAWN_COUNT, MemoryBacking,
    RoomPolicy,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;

/// What an automatic checkpoint name puts between the parent's name and its number.
pub const AUTO_INFIX: &str = "-snap-";
/// The manifest's open field that records where a snapshot came from.
pub const LINEAGE: &str = "lineage";
/// The longest name [`crate::recipe::validate_snapshot_name`] takes.
const NAME_MAX: usize = 63;

/// What is wrong with a checkpoint request before anything is looked up: its name, the fork
/// count.
pub fn check_request(req: &CheckpointRequest) -> Result<()> {
    if let Some(n) = &req.name {
        crate::build::check_name(n)?;
    }
    if req.spawn > MAX_SPAWN_COUNT {
        return Err(PropelError::InvalidArgument(format!(
            "spawn must be in 0..={MAX_SPAWN_COUNT}"
        )));
    }
    Ok(())
}

/// The refusal of a volume-backed instance: its world lives on its volume, and a checkpoint
/// restores RAM onto a disk it doesn't own.
pub fn volume_refused(instance: &str, volume: &str) -> PropelError {
    PropelError::DurableIneligible {
        id: instance.to_owned(),
        reason: format!(
            "it writes volume {volume}, and a checkpoint is a snapshot without one; use `propel \
             hibernate` and `propel-engine wake` to keep a volume's world"
        ),
    }
}

/// The name of a checkpoint of a snapshot named `parent`: `<parent>-snap-<n>` (`snap-<n>` for an
/// unnamed one), `n ≥ 1` the lowest no snapshot in `taken` has. A parent that is itself an auto
/// checkpoint counts on from its base (`lobby-snap-1` → `lobby-snap-2`, never
/// `lobby-snap-1-snap-1`). `parent` is cut so the name stays a valid snapshot name; it never
/// collides with the recipe's own snapshot.
pub fn auto_name<'a>(parent: Option<&str>, taken: impl IntoIterator<Item = &'a str>) -> String {
    let taken: std::collections::HashSet<&str> = taken.into_iter().collect();
    let base = parent.unwrap_or_default();
    let base = match base.rsplit_once(AUTO_INFIX) {
        Some((b, n)) if !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()) => b,
        _ => base,
    };
    (1u64..)
        .map(|n| {
            let suffix = format!("{AUTO_INFIX}{n}");
            let keep = NAME_MAX.saturating_sub(suffix.len());
            let b: String = base.chars().take(keep).collect();
            let b = b.trim_end_matches(['-', '_', '.']);
            if b.is_empty() {
                suffix[1..].to_owned()
            } else {
                format!("{b}{suffix}")
            }
        })
        .find(|n| !taken.contains(n.as_str()))
        .expect("an unbounded range always has a free name")
}

/// A checkpoint's memory plan: where its hot tier comes from, where its dump is staged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemPlan {
    pub hot: CheckpointHot,
    pub staging: DumpStaging,
}

/// Every plan, in the order a checkpoint tries them: the parent's hot tier (a cache) is kept
/// first, then speed counts — a fresh hot tier before the parent's, RAM staging before disk.
pub const PLANS: [MemPlan; 4] = [
    MemPlan {
        hot: CheckpointHot::Fresh,
        staging: DumpStaging::Ram,
    },
    MemPlan {
        hot: CheckpointHot::Fresh,
        staging: DumpStaging::Disk,
    },
    MemPlan {
        hot: CheckpointHot::Parent,
        staging: DumpStaging::Ram,
    },
    MemPlan {
        hot: CheckpointHot::Parent,
        staging: DumpStaging::Disk,
    },
];

/// The plans a hot tier of `kind` has: all of [`PLANS`] on hugetlbfs. A tmpfs one is the RAM
/// dump renamed, so staging it on disk would save nothing (the VM it is made of goes on), and it is
/// never handed over.
pub fn plans(kind: &HotKind) -> &'static [MemPlan] {
    if *kind == HotKind::Hugetlbfs {
        &PLANS
    } else {
        &PLANS[..1]
    }
}

impl MemPlan {
    /// The fast path (Fresh+Ram): what a host with room always takes.
    pub fn is_fast(self) -> bool {
        self == PLANS[0]
    }

    /// Whether the parent's hot file is handed over.
    pub fn takes_parent(self) -> bool {
        self.hot == CheckpointHot::Parent
    }

    /// Whether the dump is staged on the store's disk.
    pub fn on_disk(self) -> bool {
        self.staging == DumpStaging::Disk
    }

    /// The plan as a checkpoint's answer reports it, with `changed_bytes` written into the hot
    /// tier.
    pub fn to_api(self, changed_bytes: u64) -> CheckpointMemory {
        CheckpointMemory {
            hot: self.hot,
            staging: self.staging,
            changed_bytes,
        }
    }
}

impl std::fmt::Display for MemPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self.hot {
            CheckpointHot::Fresh => "a new hot tier",
            CheckpointHot::Parent => "the parent's hot tier handed over",
        })?;
        f.write_str(match self.staging {
            DumpStaging::Ram => ", the memory staged in RAM",
            DumpStaging::Disk => ", the memory staged on disk",
        })
    }
}

/// What a memory plan admits besides the forks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PlanRoom {
    /// 2 MiB pages: a fresh hugetlbfs hot tier.
    pub pages: u64,
    /// RAM bytes: the dump staged there ([`crate::instance::dump_bytes`]).
    pub ram: u64,
    /// Bytes of the store's disk: the memory staged there (its vmstate comes out of
    /// [`crate::snapshots::hot::DUMP_HEADROOM`]).
    pub disk: u64,
}

/// What plan `p` (one of [`plans`]) admits for a checkpoint of `mem` bytes of memory whose hot tier
/// is `kind`. A tmpfs hot tier is the dump itself, so it counts once; a handed-over tier takes
/// nothing.
pub fn plan_room(p: MemPlan, kind: &HotKind, mem: u64) -> PlanRoom {
    let pages = match p.hot {
        CheckpointHot::Fresh => crate::snapshots::hot::hot_room(kind, mem).0,
        CheckpointHot::Parent => 0,
    };
    match p.staging {
        DumpStaging::Ram => PlanRoom {
            pages,
            ram: crate::instance::dump_bytes(mem),
            disk: 0,
        },
        DumpStaging::Disk => PlanRoom {
            pages,
            ram: 0,
            disk: mem,
        },
    }
}

/// What a checkpoint's memory plans are admitted for.
#[derive(Debug, Clone, Copy)]
pub struct PlanCtx<'a> {
    /// The parent snapshot and the instance checkpointed.
    pub parent: &'a str,
    pub source: &'a str,
    /// The new snapshot's hot tier: its kind and file.
    pub kind: &'a HotKind,
    pub hot_path: &'a Path,
    /// The guest memory's size.
    pub mem: u64,
    /// What each fork holds, and how many.
    pub fork: &'a Claim,
    pub forks: u32,
    /// Refused for want of 2 MiB pages though the memory is there, it is tried in small ones, so that is waited
    /// for by nobody ([`crate::backing::BackingDecision::first_or`]).
    pub falls_back: bool,
}

/// What a server of `mem_mib` on `backing` holds that is restored from hot file `hot_path`, which isn't made yet:
/// how much of its memory isn't zero is known once that is dumped.
pub fn claim(room: RoomPolicy, backing: MemoryBacking, mem_mib: u32, hot_path: &Path) -> Claim {
    let loads = crate::room::Loads::of_restore(backing, 0);
    Claim::restoring(
        crate::room::of_server(room, backing, mem_mib, loads),
        backing,
        hot_path,
    )
}

/// Whether the 2 MiB pages of a server on `was` become the RAM of its successor on `on`: that one needs none, so the
/// old server's go back to the kernel once it is gone, and before it starts.
pub fn leaves_the_pool(was: MemoryBacking, on: MemoryBacking) -> bool {
    was == MemoryBacking::Hugetlb2m && on != MemoryBacking::Hugetlb2m
}

/// Whether such a successor needs room of its own all the same, beside the old server that still has its pages: where
/// `pool` has others than Propel's, which stay in it. However many are Propel's: those that are free go back for
/// whatever is admitted first, this checkpoint too, and then the old server leaves none.
pub fn needs_room_beside(was: MemoryBacking, on: MemoryBacking, pool: &dyn crate::hugepool::PoolSys) -> bool {
    leaves_the_pool(was, on) && crate::hugepool::has_others(pool)
}

/// The host [`admit`] runs on: the daemon's, or the host model's.
pub trait PlanHost {
    /// Room held until it is dropped or [let go](PlanHost::let_go).
    type Room;
    /// A fresh hot tier, made at the admission.
    type Fresh;
    /// A dump's file allocated on the store's disk; dropped, it goes.
    type Dump;

    fn store(&self) -> &Store;
    /// One attempt to admit `pages` 2 MiB pages and `ram` bytes, each of `holds` (part of them)
    /// held from then on, under the same lock: only checked, they'd be free for a build, a
    /// hibernate or a warm to take meanwhile.
    fn hold(&mut self, pages: u64, ram: u64, holds: &[Claim]) -> Result<Vec<Self::Room>>;
    /// The rooms of a plan that was refused later.
    fn let_go(&mut self, rooms: Vec<Self::Room>) {
        drop(rooms);
    }
    /// Evicts one idle hot tier but `except`'s for refusal `short`; whether one went.
    fn evict(&mut self, except: &[&str], short: &PropelError) -> bool;
    /// Makes the fresh hot tier (its 2 MiB pages taken), or checks that it can be made later.
    fn fresh_hot(&mut self, c: &PlanCtx<'_>) -> Result<Self::Fresh>;
    /// Allocates `bytes` for the dump on the store's disk.
    fn dump_on_disk(&mut self, bytes: u64) -> Result<Self::Dump>;
    /// Finishes snapshot `id`'s disk tier, still being written, holding nobody up meanwhile.
    fn finish_disk_tier(&mut self, id: &str) -> Result<()>;
}

/// A plan admitted: everything it needs is held or allocated.
#[derive(Debug)]
pub struct Admitted<R, F, D> {
    pub plan: MemPlan,
    /// The RAM the dump is staged in, until its file holds it.
    pub staging_room: Option<R>,
    /// Each fork's, until it admits itself.
    pub fork_rooms: Vec<R>,
    pub hot: NewHot<F>,
    /// The dump's file, of a plan staged on disk.
    pub dump: Option<D>,
}

/// An admitted plan's hot tier.
#[derive(Debug)]
pub enum NewHot<F> {
    Fresh(F),
    /// The parent's file, taken over ([`crate::snapshots::rehome_take`]).
    Parent(Rehomed),
}

/// [`Admitted`] by `H`.
pub type AdmittedBy<H> = Admitted<<H as PlanHost>::Room, <H as PlanHost>::Fresh, <H as PlanHost>::Dump>;

/// Why a plan wasn't admitted.
#[derive(Debug)]
enum NotAdmitted {
    /// Short of room (`capacity_exhausted`): pages, RAM or disk.
    Room(PropelError),
    /// The parent's hot tier can't be handed over.
    Parent(HotStays),
    /// No refusal: it ends the checkpoint.
    Failed(PropelError),
}

impl From<PropelError> for NotAdmitted {
    fn from(e: PropelError) -> Self {
        if e.code() == propel_proto::ErrorCode::CapacityExhausted {
            NotAdmitted::Room(e)
        } else {
            NotAdmitted::Failed(e)
        }
    }
}

/// Every plan refused: the capacity refusal that counts, and why the parent's hot tier couldn't be
/// handed over (when that was tried).
#[derive(Debug)]
struct Refused {
    /// The last one, but for one [`in_pieces`](crate::hugepool::in_pieces): the last plan may have been short of
    /// something else than 2 MiB pages, which another had the memory for. In small ones that may fit.
    room: PropelError,
    parent: Option<HotStays>,
}

impl Refused {
    fn in_pieces(&self) -> bool {
        crate::hugepool::in_pieces(&self.room).is_some()
    }

    /// The refusal a client sees: the capacity refusal, its resource saying why the
    /// parent's hot tier wasn't handed over instead.
    fn into_error(self) -> PropelError {
        match self.parent {
            Some(why) => self
                .room
                .noting(format_args!("the parent's hot tier can't be handed over: {why}")),
            None => self.room,
        }
    }
}

/// Admits the first of [`plans`] that fits, the forks beside it; a refusal leaves everything as
/// it was (but evicted idle tiers). With the parent's disk tier, still being written, all that keeps
/// its hot tier from being handed over, that is finished and every plan tried once more (not where
/// [small pages](PlanCtx::falls_back) do).
pub fn admit<H: PlanHost>(host: &mut H, c: &PlanCtx<'_>) -> Result<AdmittedBy<H>> {
    let admitted = match try_plans(host, c)? {
        Err(r) if r.parent == Some(HotStays::DiskPending) && !(c.falls_back && r.in_pieces()) => {
            host.finish_disk_tier(c.parent)?;
            try_plans(host, c)?
        }
        r => r,
    };
    admitted.map_err(Refused::into_error)
}

fn try_plans<H: PlanHost>(
    host: &mut H,
    c: &PlanCtx<'_>,
) -> Result<std::result::Result<AdmittedBy<H>, Refused>> {
    let in_pieces = |e: &PropelError| crate::hugepool::in_pieces(e).is_some();
    let mut room = None;
    let mut parent = None;
    for &plan in plans(c.kind) {
        // Once it can't be handed over, no other plan can take it either.
        if plan.takes_parent() && parent.is_some() {
            continue;
        }
        match try_plan(host, plan, c) {
            Ok(a) => return Ok(Ok(a)),
            Err(NotAdmitted::Room(e)) => {
                if in_pieces(&e) || !room.as_ref().is_some_and(in_pieces) {
                    room = Some(e);
                }
            }
            Err(NotAdmitted::Parent(why)) => parent = Some(why),
            Err(NotAdmitted::Failed(e)) => return Err(e),
        }
    }
    let room = room.unwrap_or_else(|| PropelError::internal("no memory plan was short of room"));
    Ok(Err(Refused { room, parent }))
}

/// One plan: what costs nothing is refused first (the hand-over, the disk), then its room, idle hot
/// tiers but the parent's evicted for it, and last the hot tier itself.
fn try_plan<H: PlanHost>(
    host: &mut H,
    plan: MemPlan,
    c: &PlanCtx<'_>,
) -> std::result::Result<AdmittedBy<H>, NotAdmitted> {
    if plan.takes_parent() {
        // Again under its tier lock as it is taken.
        let m = crate::snapshots::load(host.store(), c.parent)?;
        let all = crate::instance::list_here(&host.store().instances());
        crate::snapshots::hot_can_leave(host.store(), &m, Some(c.kind), &all, Some(c.source))
            .map_err(NotAdmitted::Parent)?;
    }
    let need = plan_room(plan, c.kind, c.mem);
    let dump = match plan.staging {
        DumpStaging::Disk => Some(host.dump_on_disk(need.disk)?),
        DumpStaging::Ram => None,
    };
    let (fork_pages, fork_ram) = room(c.fork.res, c.forks, 0);
    let staging = (need.ram > 0).then_some(Reservation::Ram {
        bytes: need.ram,
        fc_pid: None,
    });
    // (The copy covers what the forks may fill of its zeros, once it is their hot file.)
    let holds: Vec<Claim> = staging
        .into_iter()
        .map(Claim::from)
        .chain(std::iter::repeat_n(c.fork.clone(), c.forks as usize))
        .collect();
    // Propel's cache never refuses: idle hot tiers go first. Never the parent's: its VM maps it,
    // and an eviction would be a hand-over without the hand-over's rules.
    let mut rooms = {
        let h = std::cell::RefCell::new(&mut *host);
        crate::instance::with_eviction(
            || {
                h.borrow_mut()
                    .hold(need.pages + fork_pages, need.ram + fork_ram, &holds)
            },
            |e| h.borrow_mut().evict(&[c.parent], e),
        )?
    };
    let hot = match plan.hot {
        CheckpointHot::Fresh => host.fresh_hot(c).map(NewHot::Fresh).map_err(NotAdmitted::from),
        CheckpointHot::Parent => {
            match crate::snapshots::rehome_take(host.store(), c.parent, c.source, c.hot_path) {
                Ok(Ok(r)) => Ok(NewHot::Parent(r)),
                Ok(Err(why)) => Err(NotAdmitted::Parent(why)),
                Err(e) => Err(NotAdmitted::Failed(e)),
            }
        }
    };
    let hot = match hot {
        Ok(hot) => hot,
        Err(e) => {
            host.let_go(rooms);
            return Err(e);
        }
    };
    let staging_room = staging.is_some().then(|| rooms.remove(0));
    Ok(Admitted {
        plan,
        staging_room,
        fork_rooms: rooms,
        hot,
        dump,
    })
}

/// What a restore (a spawn's, a checkpoint's forks) admits: `(2 MiB pages, RAM bytes)` for
/// `forks` instances of reservation `fork` each, plus `extra_ram` (a tmpfs hot tier to re-warm).
/// A checkpoint's successor needs nothing: it takes over its predecessor's.
pub fn room(fork: Reservation, forks: u32, extra_ram: u64) -> (u64, u64) {
    let (n, (pages, bytes)) = (u64::from(forks), fork.need());
    (pages * n, extra_ram + bytes * n)
}

/// Whether a server's status JSON (as SLP answers it) says nobody is online: the server saw
/// every drained player leave. A status without the count says so too (nothing to wait for).
pub fn nobody_online(status: &Value) -> bool {
    online(status).is_none_or(|n| n == 0)
}

/// How many players a status lists online: `None` when it has no count (or not a number).
pub fn online(status: &Value) -> Option<u64> {
    status.pointer("/players/online").and_then(Value::as_u64)
}

/// The metadata version a snapshot's guest RAM serves: what its checkpoint's instance had pushed
/// (`lineage.metadata_version`), `0` for a build's snapshot (nothing pushed yet). Every restore
/// from it pushes a higher one, so a long poll captured in the snapshot wakes.
pub fn metadata_version(m: &Manifest) -> u64 {
    m.extra
        .get(LINEAGE)
        .and_then(|l| l.get("metadata_version"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

/// Whether `m` is a checkpoint (it has a `lineage`): never a build's cached result.
pub fn is_checkpoint(m: &Manifest) -> bool {
    m.extra.contains_key(LINEAGE)
}

/// What a checkpoint captured, for its manifest.
#[derive(Debug, Clone)]
pub struct Captured<'a> {
    /// The new snapshot's id and name.
    pub id: String,
    pub name: String,
    /// The instance it was taken of.
    pub instance: &'a str,
    pub vmstate: FileDigest,
    /// The memory's size and how much of it is not zero.
    pub mem_bytes: u64,
    pub nonzero_bytes: u64,
    pub hot_kind: HotKind,
    pub hot_path: &'a Path,
    /// The memory plan it was admitted with, and the bytes it wrote into the hot tier.
    pub plan: MemPlan,
    pub changed_bytes: u64,
    /// The Paper log's end at the snapshot point (where a restored instance's log starts).
    pub log_offset: Option<u64>,
    /// The guest's `CLOCK_MONOTONIC` just before the pause.
    pub guest_uptime_ms: Option<u64>,
    pub slot: u16,
    /// The metadata version its guest served at the pause.
    pub metadata_version: u64,
    pub timings: BTreeMap<String, f64>,
    pub now: Timestamp,
}

/// A checkpoint's memory plan in its manifest's `stats` (open fields): `checkpoint_hot`,
/// `staging` (as every snapshot's) and `checkpoint_changed_bytes`.
fn stats_of(m: CheckpointMemory) -> [(String, Value); 3] {
    [
        ("checkpoint_hot".to_owned(), json!(m.hot)),
        (crate::staging::STAT.to_owned(), json!(m.staging)),
        ("checkpoint_changed_bytes".to_owned(), json!(m.changed_bytes)),
    ]
}

/// The (sealed) manifest of a checkpoint of `parent`: its identity, guest and images, the new
/// memory and vmstate, `lineage`, and a fresh `created_at` with the parent's `max_age`. Its disk
/// tier is marked pending, for the daemon to write in the background, unless the parent is
/// memory-only.
pub fn manifest(parent: &Manifest, c: Captured<'_>) -> Result<Manifest> {
    let mut m = parent.clone();
    m.id = c.id;
    m.name = Some(c.name);
    m.state = SnapshotState::Ready;
    m.created_at = c.now;
    m.expires_at = c
        .now
        .checked_add(SignedDuration::from_secs(
            i64::try_from(m.max_age_s).unwrap_or(i64::MAX),
        ))
        .unwrap_or(Timestamp::MAX);
    m.lifecycle = Lifecycle::Ephemeral;
    m.artifacts.vmstate = c.vmstate;
    m.artifacts.mem.bytes = c.mem_bytes;
    m.artifacts.mem.nonzero_bytes = c.nonzero_bytes;
    // One that is only in the object store has no disk tier here either, but is no memory-only one.
    let tiers = &m.artifacts.mem.tiers;
    let memory_only = tiers.disk.is_none() && tiers.remote.is_none();
    m.artifacts.mem.tiers.hot = Some(HotTier {
        kind: c.hot_kind,
        path: c.hot_path.to_string_lossy().into_owned(),
        extra: serde_json::Map::new(),
    });
    m.artifacts.mem.tiers.disk = None;
    // The parent's uploaded memory is not this one's.
    m.artifacts.mem.tiers.remote = None;
    m.stats = c
        .timings
        .iter()
        .map(|(k, v)| (format!("checkpoint_{k}_ms"), json!(v)))
        .chain([
            ("slot".to_owned(), json!(c.slot)),
            ("snapshot_guest_uptime_ms".to_owned(), json!(c.guest_uptime_ms)),
        ])
        .chain(stats_of(c.plan.to_api(c.changed_bytes)))
        .collect();
    if let Some(o) = c.log_offset {
        m.stats
            .insert(crate::build::SNAPSHOT_LOG_OFFSET.to_owned(), json!(o));
    }
    m.extra.insert(
        LINEAGE.to_owned(),
        json!({"kind": "checkpoint", "parent_snapshot": parent.id, "instance": c.instance,
               "metadata_version": c.metadata_version}),
    );
    // Of a base it is somebody's snapshot like any other, not one of Propel's own.
    crate::layers::BaseOf::unmark(&mut m);
    if !memory_only {
        crate::snapshots::mark_disk_pending(&mut m);
    }
    m.seal()?;
    Ok(m)
}

#[cfg(test)]
mod tests;
