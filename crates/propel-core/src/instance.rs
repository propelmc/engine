//! Running instances (spec §3.2, §6.4): what a restored VM records about itself and the capacity
//! each instance reserves.
//!
//! The daemon (`propel-engine serve`) holds every instance on a thread of its own: it restores the
//! VM, serves its UFFD faults and slot forwarder, and releases everything when the instance is
//! killed or its VM exits. Firecracker is forked on that thread's own `fc-spawner` thread, so a
//! daemon killed even with SIGKILL leaves no VM behind (PDEATHSIG); the next one's reconcile
//! removes the rest.
//!
//! An instance directory `/run/propel/instances/ins_<ULID>/` holds:
//!
//! ```text
//! state.json     the instance record ([`Record`]), rewritten atomically on every change
//! holder.lock    flock held by the daemon for the instance's whole life: held = live
//! reserved.json  the capacity it holds (hugepages or RAM) and its Firecracker pid
//! api.sock v.sock uffd.sock fc.log serial.log
//! ```
//!
//! **Capacity (spec §3.3, T5).** A new instance is admitted only when what it is promised fits beside
//! what every live one was promised and hasn't taken yet ([`outstanding`]). What it takes is read
//! precisely, and counts as nothing when unreadable, which only ever over-reserves.
//!
//! *In 2 MiB pages: worst case, no overcommit.* Firecracker maps a hugetlbfs hot file
//! `MAP_PRIVATE | MAP_NORESERVE` (v1.18 `vstate/memory.rs`), so the kernel reserves nothing for a
//! restored guest and a copy-on-write fault with an empty pool kills the VM ([A] f4). Propel
//! therefore promises every instance `ceil(mem_mib / 2)` pages up front and keeps them usable; taken
//! are the anonymous (copy-on-write) hugepages of Firecracker's hugetlb mapping
//! (`/proc/<pid>/numa_maps`).
//!
//! *In ordinary memory* (`uffd-4k`, `file-4k`), checked against `MemAvailable`: what
//! [`crate::room`] says, by default some room to grow and not the whole `mem_mib`. What a `file-4k` hot
//! file itself may still take, as its servers use what is empty there, is promised besides
//! ([`promised_to_holes`]).

use crate::manifest::ImageRole;
use crate::{PropelError, Result};
use propel_proto::api::{ClockFrom, Instance, InstanceState, MemoryBacking};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const ID_PREFIX: &str = "ins_";
pub const RECORD: &str = "state.json";
pub const HOLDER_LOCK: &str = "holder.lock";
pub const RESERVED: &str = "reserved.json";
/// RAM kept free beyond every promise.
pub const RAM_HEADROOM_MIB: u64 = 512;
/// What a staged `vmstate` may take besides guest memory (it is a few MiB at most): admitted with
/// a snapshot VM's RAM (a build's, a hibernate's staging copy).
pub const VMSTATE_ROOM: u64 = 16 << 20;

/// What dumping a VM of `mem` bytes takes where it is staged: its memory and its vmstate.
pub const fn dump_bytes(mem: u64) -> u64 {
    mem + VMSTATE_ROOM
}

/// A new instance id: `ins_<ULID>`.
pub fn instance_id() -> String {
    crate::store::new_id(ID_PREFIX)
}

pub fn is_instance_id(s: &str) -> bool {
    crate::store::is_id(ID_PREFIX, s)
}

/// Whether `name` is one VM's, as its directory beside the instances ([`crate::store::instances_dir`])
/// and its cgroup are named: an instance's, a build's or a debug boot's. (In a run directory that the
/// user named may be others.)
pub fn is_vm_id(name: &str) -> bool {
    is_instance_id(name) || crate::build::is_build_vm_id(name) || crate::boot::is_debug_id(name)
}

/// `CLOCK_MONOTONIC` in ns: one clock for every process on this boot, never stepped, so
/// intervals measured from a request's receipt survive a wall-clock step.
#[cfg(windows)]
pub fn mono_ns() -> i64 {
    // The tick count: monotonic since boot, shared by every process (ms resolution).
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetTickCount64() -> u64;
    }
    // SAFETY: no arguments, no preconditions.
    let ms = unsafe { GetTickCount64() };
    i64::try_from(ms).unwrap_or(i64::MAX / 1_000_000) * 1_000_000
}

/// `CLOCK_MONOTONIC` in ns (see the Windows variant).
#[cfg(unix)]
pub fn mono_ns() -> i64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes one timespec.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut ts) };
    ts.tv_sec * 1_000_000_000 + ts.tv_nsec
}

/// The memory backend `PUT /snapshot/load` names for `backing`: Firecracker maps the hot file
/// (`File`: hugetlb-2m on hugetlbfs, file-4k on tmpfs), or connects to Propel's UFFD handler,
/// which serves from it (`Uffd`; the socket is relative to Firecracker's cwd, the instance dir).
pub fn mem_backend(backing: MemoryBacking, hot: &Path) -> serde_json::Value {
    match backing {
        MemoryBacking::Uffd4k => {
            serde_json::json!({"backend_type": "Uffd", "backend_path": crate::uffd::SOCKET})
        }
        // gVisor never loads a Firecracker snapshot; `File` names its hot file all the same.
        MemoryBacking::Hugetlb2m | MemoryBacking::File4k | MemoryBacking::Memfd => {
            serde_json::json!({"backend_type": "File", "backend_path": hot})
        }
    }
}

/// The `PUT /snapshot/load` body: load and resume in one call — there is no separate resume.
pub fn load_body(vmstate: &Path, backing: MemoryBacking, hot: &Path) -> serde_json::Value {
    serde_json::json!({
        "snapshot_path": vmstate,
        "mem_backend": mem_backend(backing, hot),
        "resume_vm": true,
    })
}

/// What the daemon restores for one instance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpawnSpec {
    pub id: String,
    pub name: Option<String>,
    /// Whose it is ([`propel_proto::api::CreateInstanceRequest::owner`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    pub snapshot: String,
    pub snapshot_name: Option<String>,
    /// The program that runs it (gVisor's is in `gvisor`).
    pub program: PathBuf,
    pub vmstate: PathBuf,
    /// The hot file: mapped by the VM's program, or served by the UFFD handler (uffd-4k).
    pub hot: PathBuf,
    /// The drives, in the guest's order: the root filesystem, then the server's image or the
    /// volume. Firecracker reads their paths in the vmstate; the macOS VM host is told them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drives: Vec<Drive>,
    pub memory_backing: MemoryBacking,
    /// Why that isn't the daemon's ([`propel_proto::api::Instance::memory_backing_reason`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backing_reason: Option<String>,
    pub mem_mib: u32,
    /// What its start takes of its memory right away.
    #[serde(default)]
    pub loads: crate::room::Loads,
    /// How much of its snapshot's memory isn't zero (0: not known), for what its start loads on another
    /// backing ([`SpawnSpec::take`]).
    #[serde(default)]
    pub nonzero_bytes: u64,
    /// Guest ports in host-port order: the game port first, then the recipe's extra ports.
    pub ports: Vec<u16>,
    pub egress: propel_proto::guest::LaunchEgress,
    /// A specific slot (`reset` keeps the address), else the first free one.
    pub slot: Option<u16>,
    pub clock_offset_ms: i64,
    #[serde(default)]
    pub clock_from: ClockFrom,
    pub inject_entropy: bool,
    /// Report once ready (`true`) or right after the clock step.
    pub wait_ready: bool,
    pub timeout_ms: u64,
    /// Its server answers no status pings ([`crate::manifest::GuestInfo::up_by_line`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub up_by_line: Option<String>,
    /// When the daemon received the request ([`mono_ns`]): `api_to_ready` counts from here.
    pub started_mono_ns: i64,
    /// The spawn rehydrated the hot tier first (ms).
    pub warm_ms: Option<f64>,
    /// How long it queued for the hot tier's room before that (ms).
    pub queued_ms: Option<f64>,
    /// The Paper log offset at the snapshot point.
    pub log_offset: Option<u64>,
    /// The `created_at` of the instance it carries on (a checkpoint's successor: the same server,
    /// its uptime with it). `None`: a server that starts now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    /// The store's run dir (`/run/propel`): the hot-tier lock and the pool record live there.
    pub run_dir: PathBuf,
    pub cgroup: bool,
    /// A durable restore: the snapshot dir whose `propel.chunks/v1` disk tier the UFFD handler
    /// serves (instead of the hot file).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunks: Option<PathBuf>,
    /// The UFFD handler serves the hot file in whole 2 MiB blocks, each a huge page of the guest's
    /// ([`DaemonConfig::huge_blocks`](crate::daemon::supervisor::DaemonConfig::huge_blocks)).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub huge_blocks: bool,
    /// A durable instance: the volume's disk, linked as `vol.ext4` in the instance dir before
    /// Firecracker starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_disk: Option<PathBuf>,
    /// The instance keeps its slot after this VM (wake-on-join: its gateway once asleep).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep_slot: bool,
    /// The client's metadata the guest's metadata service serves (`{}` when `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
    /// The version that metadata is pushed at after the clock step (1 for a new instance, one
    /// more than its predecessor's for a reset's or a checkpoint's successor).
    #[serde(default = "first_version")]
    pub metadata_version: u64,
    /// A page source opened before the fork (a lazy restore from an object store), served by
    /// the UFFD handler instead of the hot file or the disk tier. Never serialised.
    #[serde(skip)]
    pub pages: Option<Pages>,
    /// A gVisor restore (`runsc` instead of Firecracker; `vmstate` is its `checkpoint.img`,
    /// `hot` its `pages.img`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gvisor: Option<GvisorRestore>,
}

impl SpawnSpec {
    /// Has `take` get what it needs on the backing it is on, or where the 2 MiB pool can't grow for that, on what
    /// `backing` falls back to ([`BackingDecision::first_or_for`](crate::backing::BackingDecision::first_or_for);
    /// `hot`: its snapshot's hot tier, if there is one, asked for after a refusal). There it asks for what a server
    /// on that needs, stays on it, and says why. A refusal leaves it on the first.
    pub fn take<T>(
        &mut self,
        backing: &crate::backing::BackingDecision,
        hot: &dyn Fn() -> Option<crate::manifest::HotKind>,
        take: &mut dyn FnMut(&mut SpawnSpec) -> Result<T>,
    ) -> Result<T> {
        let first = (self.memory_backing, self.loads);
        let got = backing.first_or_for(first.0, hot, 1, &mut |on, _| {
            if on != self.memory_backing {
                self.memory_backing = on;
                self.loads = crate::room::Loads::of_restore(on, self.nonzero_bytes);
            }
            take(self)
        });
        match got {
            Ok(got) => {
                if got.instead.is_some() {
                    self.backing_reason = got.instead;
                }
                Ok(got.it)
            }
            Err(e) => {
                (self.memory_backing, self.loads) = first;
                Err(e)
            }
        }
    }

    /// What it holds against the host's capacity, servers counted as `room` says.
    pub fn reservation(&self, room: propel_proto::api::RoomPolicy) -> Reservation {
        crate::room::of_server(room, self.memory_backing, self.mem_mib, self.loads)
    }

    /// [`SpawnSpec::reservation`], and the hot file its server maps in RAM and fills with it.
    pub fn claim(&self, room: propel_proto::api::RoomPolicy) -> Claim {
        let res = self.reservation(room);
        match self.maps_hot() {
            true => Claim::restoring(res, self.memory_backing, &self.hot),
            false => res.into(),
        }
    }

    /// Whether its restore maps its snapshot's hot file (`hot`): not one paged from the object
    /// store (`pages`) or a volume's chunks (`chunks`), nor a cold boot (no `hot`).
    pub fn maps_hot(&self) -> bool {
        self.pages.is_none() && self.chunks.is_none() && !self.hot.as_os_str().is_empty()
    }

    /// What restores it.
    pub fn backend(&self) -> propel_proto::api::BackendId {
        match self.gvisor {
            Some(_) => propel_proto::api::BackendId::Gvisor,
            None => crate::vm::MICROVMS,
        }
    }
}

/// A drive of a restored VM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Drive {
    pub path: PathBuf,
    pub read_only: bool,
}

/// The drives of a snapshot's guest ([`SpawnSpec::drives`]): its images, or with a `volume` that
/// (linked in the instance directory) in the server image's place.
pub fn drives(a: &crate::manifest::Artifacts, volume: bool) -> Vec<Drive> {
    let of = |role: &ImageRole| a.images.iter().find(|i| i.role == *role);
    let image = |i: &crate::manifest::ImageRef| Drive {
        path: PathBuf::from(&i.path),
        read_only: true,
    };
    let second = if volume {
        Some(Drive {
            path: PathBuf::from(propel_proto::guest::VOLUME_DRIVE),
            read_only: false,
        })
    } else {
        of(&ImageRole::Server).map(image)
    };
    of(&ImageRole::Rootfs)
        .map(image)
        .into_iter()
        .chain(second)
        .collect()
}

/// What a gVisor restore needs besides the snapshot's checkpoint and hot pages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GvisorRestore {
    pub runsc: PathBuf,
    /// The sandbox root the snapshot was taken on (it must be the same one).
    pub root: PathBuf,
    /// The snapshot's `pages_meta.img`.
    pub pages_meta: PathBuf,
    /// The restore's image dir (removed with the sandbox): on the hot tier's filesystem, so
    /// `pages.img` is a hard link to the hot file.
    pub image_dir: PathBuf,
    pub vcpus: u32,
    /// The guest's `/run` and `/tmp` (`launch.json`; the mounts must match the checkpoint's).
    pub run_mib: u32,
    pub tmp_mib: u32,
}

/// A [`SpawnSpec`]'s page source, what its server asks for first, and what keeps it pinned (a remote
/// lease) while the instance lives.
#[derive(Clone)]
pub struct Pages {
    pub source: std::sync::Arc<dyn crate::pagesource::PageSource>,
    pub first: crate::first::First,
    pub pin: Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
}

impl std::fmt::Debug for Pages {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pages")
            .field("source", &self.source)
            .field("pinned", &self.pin.is_some())
            .finish()
    }
}

impl PartialEq for Pages {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.source, &other.source)
    }
}

fn first_version() -> u64 {
    1
}

/// The instance record (`state.json`): the API object plus what a reset needs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    #[serde(flatten)]
    pub instance: Instance,
    pub holder_pid: u32,
    pub clock_offset_ms: i64,
    #[serde(default)]
    pub clock_from: ClockFrom,
    pub inject_entropy: bool,
    /// Volume-backed: the server's last status JSON (as SLP answered it), what its wake-on-join
    /// gateway serves while it sleeps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway_status: Option<serde_json::Value>,
    /// The client's metadata, as the guest's metadata service serves it (`{}` when `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
    /// The version the guest last got (0: never pushed).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub metadata_version: u64,
    /// Not admitted yet: waiting in the capacity gate (`daemon::gate`), its VM not restored. Its
    /// snapshot's hot tier stays evictable ([`hot_users_in`]; it pins the tier once admitted),
    /// though the snapshot is still in use for `rm` and `prune` ([`dependents_in`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub queued: bool,
    /// Volume-backed: its VM boots the volume's own disk, rather than restore a hibernate's snapshot.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cold_boot: bool,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl Record {
    /// It doesn't queue any more: `spec` has all it needs, on the backing that it is on now.
    pub fn admitted(&mut self, spec: &SpawnSpec) {
        self.queued = false;
        self.instance.memory_backing = spec.memory_backing;
        self.instance
            .memory_backing_reason
            .clone_from(&spec.backing_reason);
    }

    /// Who the instance is, as its guest's metadata service tells its plugins.
    pub fn mds_instance(&self) -> propel_proto::mds::MdsInstance {
        let i = &self.instance;
        propel_proto::mds::MdsInstance {
            id: i.id.clone(),
            name: i.name.clone(),
            snapshot: i.snapshot.clone(),
            snapshot_name: i.snapshot_name.clone(),
            slot: i.slot,
            created_at: i.created_at.clone(),
        }
    }

    /// The metadata to push (`{}` when the client gave none).
    pub fn metadata_or_empty(&self) -> serde_json::Value {
        self.metadata.clone().unwrap_or_else(|| serde_json::json!({}))
    }

    /// A `crashed` or `failed` instance is kept for `ls --all` until `kill`; an `asleep` or
    /// `stopped` one (volume-backed, no VM) until `kill` too.
    pub fn is_kept(&self) -> bool {
        matches!(
            self.instance.state,
            InstanceState::Failed | InstanceState::Crashed | InstanceState::Asleep | InstanceState::Stopped
        )
    }

    /// Whether its VM reads its snapshot's files: every restore does; a volume's cold boot names
    /// the volume's template but boots the volume's own disk, so removing the template never
    /// touches it.
    pub fn reads_snapshot(&self) -> bool {
        !self.cold_boot
    }
}

/// `$PROPEL_HOME/instances.d`: the records of volume-backed instances, which outlive the
/// daemon (an ephemeral instance's record lives and dies with its `/run` directory).
pub fn persisted_dir(store: &crate::store::Store) -> PathBuf {
    store.home.join("instances.d")
}

/// Writes volume-backed instance `r`'s record (atomically) to `instances.d/<id>.json`.
pub fn persist(store: &crate::store::Store, r: &Record) -> Result<()> {
    if !is_instance_id(&r.instance.id) {
        return Err(PropelError::Internal(format!(
            "{:?} is not an instance id",
            r.instance.id
        )));
    }
    let p = persisted_dir(store).join(format!("{}.json", r.instance.id));
    crate::fsx::write_json(&p, r, 0o644)
}

/// Every readable record in `instances.d`, oldest first.
pub fn persisted(store: &crate::store::Store) -> Vec<Record> {
    let Ok(rd) = std::fs::read_dir(persisted_dir(store)) else {
        return Vec::new();
    };
    let mut v: Vec<Record> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let id = name.strip_suffix(".json").filter(|id| is_instance_id(id))?;
            let r: Record = serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok()?;
            (r.instance.id == id).then_some(r)
        })
        .collect();
    v.sort_by(|a, b| a.instance.id.cmp(&b.instance.id));
    v
}

/// Removes instance `id`'s persisted record (absent is fine).
pub fn forget(store: &crate::store::Store, id: &str) -> Result<()> {
    if !is_instance_id(id) {
        return Ok(());
    }
    crate::fsx::remove_any(&persisted_dir(store).join(format!("{id}.json")))
}

/// One instance directory, as found.
#[derive(Debug, Clone, PartialEq)]
pub struct Listed {
    pub id: String,
    pub dir: PathBuf,
    /// `None` before the holder wrote its first record (or when it is unreadable).
    pub record: Option<Record>,
    /// The holder still runs (its lock is held).
    pub live: bool,
}

impl Listed {
    /// Whether it holds its name against a new instance: running, or volume-backed and asleep
    /// or stopped (its wake comes back under it). An exited (`failed`, `crashed`) one doesn't.
    pub fn holds_name(&self) -> bool {
        self.live
            || self
                .record
                .as_ref()
                .is_some_and(|r| r.instance.volume.is_some() && r.instance.state.is_sleeping())
    }

    /// The state to report: a record whose holder died without saying so is `crashed`.
    pub fn state(&self) -> InstanceState {
        match (&self.record, self.live) {
            (Some(r), true) => r.instance.state,
            (Some(r), false) if r.is_kept() => r.instance.state,
            (None, true) => InstanceState::Starting,
            _ => InstanceState::Crashed,
        }
    }

    pub fn name(&self) -> Option<&str> {
        self.record.as_ref()?.instance.name.as_deref()
    }

    pub fn snapshot(&self) -> Option<&str> {
        self.record.as_ref().map(|r| r.instance.snapshot.as_str())
    }

    /// Whether it restores from snapshot `s`: its id, or the name it was spawned by.
    pub fn restores_from(&self, s: &str) -> bool {
        self.record
            .as_ref()
            .is_some_and(|r| r.instance.snapshot == s || r.instance.snapshot_name.as_deref() == Some(s))
    }

    /// The API view with the reported state.
    pub fn view(&self) -> Option<Instance> {
        let mut i = self.record.as_ref()?.instance.clone();
        i.state = self.state();
        Some(i)
    }
}

/// Where an instance's record goes on every change: `state.json` (for reconcile and debugging)
/// and the daemon's in-memory copy, which is authoritative.
#[derive(Debug, Clone)]
pub struct Recorder {
    dir: PathBuf,
    shared: std::sync::Arc<std::sync::Mutex<Record>>,
}

impl Recorder {
    pub fn new(dir: &Path, record: Record) -> Recorder {
        let r = Recorder {
            dir: dir.to_path_buf(),
            shared: std::sync::Arc::new(std::sync::Mutex::new(record.clone())),
        };
        r.put(&record);
        r
    }

    /// Writes `r`, keeping the metadata the recorder holds: only [`Recorder::set_mds`] changes
    /// it, so a thread's older copy of the record never rolls back an update. Returns what it
    /// wrote (`r` with that metadata): the copy to keep or persist.
    pub fn put(&self, r: &Record) -> Record {
        let mut g = self.shared.lock().unwrap_or_else(|p| p.into_inner());
        let mut r = r.clone();
        r.metadata = g.metadata.take();
        r.metadata_version = g.metadata_version;
        let _ = crate::fsx::write_json_volatile(&self.dir.join(RECORD), &r, 0o644);
        g.clone_from(&r);
        r
    }

    /// The metadata its guest now serves, at `version`.
    pub fn set_mds(&self, metadata: Option<serde_json::Value>, version: u64) {
        let mut g = self.shared.lock().unwrap_or_else(|p| p.into_inner());
        g.metadata = metadata;
        g.metadata_version = version;
        let _ = crate::fsx::write_json_volatile(&self.dir.join(RECORD), &*g, 0o644);
    }

    pub fn get(&self) -> Record {
        self.shared.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

/// The first record of an instance restoring `spec`: `starting`, nothing held yet.
pub fn initial_record(spec: &SpawnSpec) -> Record {
    Record {
        instance: Instance {
            id: spec.id.clone(),
            name: spec.name.clone(),
            owner: spec.owner.clone(),
            snapshot: spec.snapshot.clone(),
            snapshot_name: spec.snapshot_name.clone(),
            state: InstanceState::Starting,
            slot: spec.slot.map(u32::from),
            backend: spec.backend(),
            memory_backing: spec.memory_backing,
            memory_backing_reason: spec.backing_reason.clone(),
            older_snapshot_reason: None,
            ports: Vec::new(),
            clock: None,
            timings_ms: propel_proto::api::Timings {
                warm: spec.warm_ms,
                queued: spec.queued_ms,
                ..Default::default()
            },
            pid: None,
            created_at: spec
                .created_at
                .clone()
                .unwrap_or_else(|| jiff::Timestamp::now().to_string()),
            error: None,
            log_offset: spec.log_offset,
            uffd: None,
            transferred: None,
            cut_off: None,
            volume: None,
            volume_name: None,
            cold_boot_reason: None,
            wake: None,
        },
        holder_pid: std::process::id(),
        clock_offset_ms: spec.clock_offset_ms,
        clock_from: spec.clock_from,
        inject_entropy: spec.inject_entropy,
        gateway_status: None,
        metadata: spec.metadata.clone(),
        metadata_version: 0,
        queued: false,
        cold_boot: false,
    }
}

/// `metadata` as an instance's metadata, or `invalid_argument` (over
/// [`propel_proto::mds::MAX_METADATA_BYTES`] as JSON).
pub fn check_metadata(metadata: &serde_json::Value) -> Result<()> {
    match propel_proto::mds::metadata_problem(metadata) {
        Some(p) => Err(PropelError::InvalidArgument(p)),
        None => Ok(()),
    }
}

/// A spawn's `name`, `metadata`, `owner` and clock, or `invalid_argument`.
pub fn check_spawn(req: &propel_proto::api::CreateInstanceRequest) -> Result<()> {
    if let Some(n) = &req.name {
        crate::build::check_name(n)?;
    }
    if let Some(m) = &req.metadata {
        check_metadata(m)?;
    }
    if let Some(o) = &req.owner {
        crate::recipe::validate_name(o).map_err(|e| PropelError::InvalidArgument(format!("owner {e}")))?;
    }
    if req.clock_from == ClockFrom::Snapshot {
        let with = match (req.clock_offset_ms, &req.volume) {
            (0, None) => return Ok(()),
            (0, Some(_)) => {
                "a volume (its world goes on at the host's time, and may start without a snapshot)"
            }
            _ => "clock_offset_ms (an offset from the host's time)",
        };
        return Err(PropelError::InvalidArgument(format!(
            "clock_from \"snapshot\" doesn't go with {with}"
        )));
    }
    Ok(())
}

/// The `name` of instance `i` of a spawn of `count`: the name itself for one, `<name>-<i+1>`
/// for several.
pub fn instance_name(name: Option<&str>, i: u32, count: u32) -> Option<String> {
    name.map(|n| {
        if count == 1 {
            n.to_owned()
        } else {
            format!("{n}-{}", i + 1)
        }
    })
}

/// The base of auto-generated instance names for an unnamed snapshot.
pub const AUTO_NAME_BASE: &str = "srv";

/// `count` auto-generated instance names, `<base>-<n>` (`base` the snapshot's name, else
/// [`AUTO_NAME_BASE`]): the lowest `n ≥ 1` no name in `taken` holds, so numbers freed by a kill
/// are reused. `base` is cut so every name stays a valid instance name (63 characters).
pub fn auto_names<'a>(
    base: Option<&str>,
    taken: impl IntoIterator<Item = &'a str>,
    count: u32,
) -> Vec<String> {
    let base = base.filter(|b| !b.is_empty()).unwrap_or(AUTO_NAME_BASE);
    let taken: std::collections::HashSet<&str> = taken.into_iter().collect();
    let name = |n: u64| {
        let suffix = format!("-{n}");
        let keep = 63usize.saturating_sub(suffix.len());
        let b: String = base.chars().take(keep).collect();
        format!("{b}{suffix}")
    };
    (1u64..)
        .map(name)
        .filter(|n| !taken.contains(n.as_str()))
        .take(count as usize)
        .collect()
}

/// Instance `id`'s directory under the run dir `run`.
pub fn dir_of(run: &Path, id: &str) -> PathBuf {
    crate::store::instances_dir(run).join(id)
}

/// Reads `dir/state.json`.
pub fn read_record(dir: &Path) -> Option<Record> {
    serde_json::from_slice(&std::fs::read(dir.join(RECORD)).ok()?).ok()
}

/// Every instance directory under `root`, oldest first (ids are ULIDs); `live` from `is_live`.
pub fn list(root: &Path, is_live: &dyn Fn(&Path) -> bool) -> Vec<Listed> {
    let Ok(rd) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut v: Vec<Listed> = rd
        .flatten()
        .filter_map(|e| {
            let id = e.file_name().into_string().ok().filter(|n| is_instance_id(n))?;
            let dir = e.path();
            Some(Listed {
                record: read_record(&dir),
                live: is_live(&dir),
                id,
                dir,
            })
        })
        .collect();
    v.sort_by(|a, b| a.id.cmp(&b.id));
    v
}

/// Whether an instance's holder still runs: it holds `holder.lock` (exclusively) for its whole
/// life. A shared, non-blocking probe never disturbs it.
pub fn lock_held(dir: &Path) -> bool {
    let Ok(f) = std::fs::File::open(dir.join(HOLDER_LOCK)) else {
        return false;
    };
    crate::fsx::try_lock(f, crate::fsx::LockKind::Shared).is_ok_and(|taken| taken.is_none())
}

/// Every instance under `root` with its real liveness.
pub fn list_here(root: &Path) -> Vec<Listed> {
    list(root, &lock_held)
}

/// The instances under `root` that restore from snapshot `id` and still hold it: live ones (a
/// UFFD handler or a mapping reads its memory; `reset` restores it again), never a volume's cold
/// boot ([`Record::reads_snapshot`]).
pub fn dependents(root: &Path, snapshot_id: &str) -> Vec<String> {
    dependents_in(&list_here(root), snapshot_id)
        .map(|l| l.id.clone())
        .collect()
}

/// [`dependents`] among instances already listed.
pub fn dependents_in<'a>(all: &'a [Listed], snapshot_id: &'a str) -> impl Iterator<Item = &'a Listed> {
    all.iter().filter(move |l| {
        l.live
            && l.record
                .as_ref()
                .is_some_and(|r| r.instance.snapshot == snapshot_id && r.reads_snapshot())
    })
}

/// The [`dependents_in`] that keep snapshot `snapshot_id`'s hot tier in use, so it is never
/// evicted under them: every one but those still [`Record::queued`] for capacity.
pub fn hot_users_in<'a>(all: &'a [Listed], snapshot_id: &'a str) -> impl Iterator<Item = &'a Listed> {
    dependents_in(all, snapshot_id).filter(|l| l.record.as_ref().is_some_and(|r| !r.queued))
}

/// The instances `snapshots rm --force` kills: the running ones (ready, or already being
/// killed) restored from `snapshot_id`. A spawn still `starting` — queued for capacity, or
/// restoring — is not one: it holds the store until it reports, so the rm stays `in_use`
/// rather than kill an instance whose client is about to be told it is ready.
pub fn force_victims(all: &[Listed], snapshot_id: &str) -> Vec<String> {
    dependents_in(all, snapshot_id)
        .filter(|l| {
            l.record
                .as_ref()
                .is_some_and(|r| r.instance.state != InstanceState::Starting)
        })
        .map(|l| l.id.clone())
        .collect()
}

/// Resolves an instance argument (spec §5.1): a full id, a unique id prefix (`ins_` plus at
/// least 4), or a name (live instances first).
pub fn find<'a>(all: &'a [Listed], arg: &str) -> Result<&'a Listed> {
    if let Some(l) = all.iter().find(|l| l.id == arg) {
        return Ok(l);
    }
    if let Some(hits) = crate::store::by_id_prefix(all, |l| &l.id, ID_PREFIX, arg) {
        match hits.as_slice() {
            [l] => return Ok(l),
            [] => {}
            many => {
                return Err(PropelError::InvalidArgument(format!(
                    "{arg:?} matches {} instances ({}); give more of the id",
                    many.len(),
                    many.iter().map(|l| l.id.as_str()).collect::<Vec<_>>().join(", ")
                )));
            }
        }
    }
    let mut named: Vec<&Listed> = all.iter().filter(|l| l.name() == Some(arg)).collect();
    named.sort_by_key(|l| (!l.live, std::cmp::Reverse(l.id.clone())));
    named.first().copied().ok_or_else(|| PropelError::NotFound {
        kind: "instance".into(),
        id: arg.to_owned(),
    })
}

/// What an instance holds against the host's capacity (`reserved.json`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "resource")]
pub enum Reservation {
    /// 2 MiB pages, for a guest's copy-on-write of a hugetlbfs hot file.
    Hugepages { pages: u64, fc_pid: Option<u32> },
    /// Bytes of RAM, known to be needed: a build's VM, a dump, a hot file being written, and with
    /// `--room full` a 4 KiB guest's anonymous (UFFD) or copy-on-write (file-4k) memory.
    Ram { bytes: u64, fc_pid: Option<u32> },
    /// A 4 KiB guest of `bytes`, promised what it is expected to need ([`crate::room::promised`]):
    /// the `loads` bytes its start takes, and room to grow.
    Server {
        bytes: u64,
        loads: u64,
        fc_pid: Option<u32>,
    },
    /// Bytes of RAM for a gVisor sandbox: its whole memory, which `runsc restore` copies into
    /// the sandbox's own memory file; consumed is its cgroup's `memory.current` (`pid` is
    /// `runsc`'s, in the instance cgroup with the sandbox).
    Sandbox { bytes: u64, pid: Option<u32> },
}

/// What is held for a live instance, or for one to come (`reserved.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    #[serde(flatten)]
    pub res: Reservation,
    /// The hot file that takes RAM besides, as its holes are filled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hot: Option<HotUse>,
}

/// Who fills the holes of a hot file in RAM (its name in that directory), and which.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HotUse {
    /// A server that maps it: those where it uses its memory ([`crate::room::of_holes`]).
    Maps(String),
    /// It is being written: any of them, until that is over.
    Fills(String),
}

impl HotUse {
    pub(crate) fn file(&self) -> &str {
        match self {
            HotUse::Maps(name) | HotUse::Fills(name) => name,
        }
    }
}

impl From<Reservation> for Claim {
    fn from(res: Reservation) -> Claim {
        Claim { res, hot: None }
    }
}

impl Claim {
    /// What a server on `backing` holds that restores from the hot file at `path`: with `file-4k` it maps it.
    pub fn restoring(res: Reservation, backing: MemoryBacking, path: &Path) -> Claim {
        let name = path.file_name().filter(|_| backing == MemoryBacking::File4k);
        Claim {
            res,
            hot: name.map(|n| HotUse::Maps(n.to_string_lossy().into_owned())),
        }
    }

    /// Hot file `name`, being written: what it lacks, and nothing else.
    pub fn filling(name: &str) -> Claim {
        Claim {
            res: Reservation::Ram {
                bytes: 0,
                fc_pid: None,
            },
            hot: Some(HotUse::Fills(name.to_owned())),
        }
    }
}

/// What the holes of the hot files that `held` uses are promised. `file` gives a file's length and its holes
/// (`None`: it isn't in RAM, or not there yet).
pub fn promised_to_holes(held: &[Claim], file: &dyn Fn(&str) -> Option<(u64, u64)>) -> u64 {
    let uses = || held.iter().filter_map(|h| Some((&h.res, h.hot.as_ref()?)));
    let files: std::collections::BTreeSet<&str> = uses().map(|(_, u)| u.file()).collect();
    let promised = |name: &str| {
        let (len, holes) = file(name)?;
        if uses().any(|(_, u)| matches!(u, HotUse::Fills(n) if n == name)) {
            return Some(holes);
        }
        let on_it = uses().filter(|(_, u)| u.file() == name).map(|(res, _)| res);
        Some(crate::room::of_holes(len, holes, on_it))
    };
    files.into_iter().filter_map(promised).sum()
}

/// The holes that a hot file still has, and how much of them is promised to those on it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Holes {
    pub all: u64,
    pub promised: u64,
}

/// The [`Holes`] of the hot file that `server` maps, one of those in `held`: of that file alone, whatever
/// others they map.
pub fn holes_of(held: &[Claim], server: &Claim, file: &dyn Fn(&str) -> Option<(u64, u64)>) -> Holes {
    let Some(hot) = &server.hot else {
        return Holes::default();
    };
    let its = |name: &str| file(name).filter(|_| name == hot.file());
    Holes {
        all: its(hot.file()).map_or(0, |(_, holes)| holes),
        promised: promised_to_holes(held, &its),
    }
}

/// What `new` is promised of the holes of the hot file it maps, beside those in `held`.
pub fn share_of_holes(held: &[Claim], new: &Claim, file: &dyn Fn(&str) -> Option<(u64, u64)>) -> u64 {
    if new.hot.is_none() {
        return 0;
    }
    let before = promised_to_holes(held, file);
    let with: Vec<Claim> = held.iter().chain([new]).cloned().collect();
    promised_to_holes(&with, file).saturating_sub(before)
}

impl Reservation {
    /// What it is promised with `used` taken (2 MiB pages of it, or bytes): `(2 MiB pages, RAM bytes)`.
    pub fn left(&self, used: u64) -> (u64, u64) {
        match *self {
            Reservation::Hugepages { pages, .. } => (pages.saturating_sub(used), 0),
            Reservation::Ram { bytes, .. } | Reservation::Sandbox { bytes, .. } => {
                (0, bytes.saturating_sub(used))
            }
            Reservation::Server { bytes, loads, .. } => (0, crate::room::promised(bytes, loads, used)),
        }
    }

    /// What has to be there for it to start.
    pub fn need(&self) -> (u64, u64) {
        self.left(0)
    }

    /// Whether `successor`, which takes over from this one, asks for no more RAM than this. That is let in
    /// unchecked: a server that starts over must never be refused. While its predecessor was starting, that
    /// one had, or was still promised, all it needs. Later it isn't any more, by what the predecessor had
    /// never loaded: a few hundred MiB, promised for about the second that a start takes, out of what every
    /// admission keeps free. (2 MiB pages have to be there, whoever had them.)
    pub fn has_ram_for(&self, successor: &Reservation) -> bool {
        let (pages, ram) = successor.need();
        pages == 0 && ram <= self.need().1
    }

    /// What `successor`, whose snapshot is another, needs beyond what this server leaves as it ends, which has
    /// taken `used` of its own by now: `(2 MiB pages, RAM bytes)`. Of 2 MiB pages it leaves RAM only if
    /// `pages_go_back` to the kernel.
    pub fn lacks_for(&self, used: u64, successor: &Reservation, pages_go_back: bool) -> (u64, u64) {
        let (pages, ram) = successor.need();
        let (its_pages, its_ram) = match *self {
            Reservation::Hugepages { pages, .. } if pages_go_back => {
                (0, pages * (crate::backing::HUGEPAGE_MIB << 20))
            }
            Reservation::Hugepages { pages, .. } => (pages, 0),
            _ => (0, used + self.left(used).1),
        };
        (pages.saturating_sub(its_pages), ram.saturating_sub(its_ram))
    }

    /// Refusal `e`, saying what a server asks for, which isn't simply its memory: `holes` bytes of its
    /// hot file are for it too ([`share_of_holes`]).
    pub fn explains(&self, e: PropelError, holes: u64) -> PropelError {
        let mib = |b: u64| b.div_ceil(1 << 20);
        let e = match self.why() {
            Some(why) => e.noting(why),
            None => e,
        };
        match mib(holes) {
            0 => e,
            n => e.noting(format_args!(
                "{n} MiB of it for what is still empty in its snapshot's memory"
            )),
        }
    }

    fn why(&self) -> Option<String> {
        let Reservation::Server { bytes, loads, .. } = *self else {
            return None;
        };
        let mib = |b: u64| b.div_ceil(1 << 20);
        let grow = crate::room::to_grow(bytes);
        if loads == bytes {
            // A cold boot does, and a restore may of which nobody knows what isn't zero.
            return Some(format!("its start may take all of its {} MiB", mib(bytes)));
        }
        if loads + grow >= bytes {
            return None;
        }
        let loads = match loads {
            0 => String::new(),
            n => format!("the {} MiB its start loads and ", mib(n)),
        };
        Some(format!(
            "a server of {} MiB counts with {loads}{} MiB to grow",
            mib(bytes),
            mib(grow)
        ))
    }

    /// What a build's VM holds: `bytes` of RAM, as process `pid` on `backend` fills them.
    pub fn of_build_vm(backend: propel_proto::api::BackendId, bytes: u64, pid: u32) -> Reservation {
        match backend {
            propel_proto::api::BackendId::Gvisor => Reservation::Sandbox {
                bytes,
                pid: Some(pid),
            },
            propel_proto::api::BackendId::Firecracker | propel_proto::api::BackendId::Hvf => {
                Reservation::Ram {
                    bytes,
                    fc_pid: Some(pid),
                }
            }
        }
    }

    /// Its start is over: it has what it loads. What it hasn't asked for until then is, like all it may still
    /// take, in its room to grow.
    pub fn started(self) -> Reservation {
        match self {
            Reservation::Server { bytes, fc_pid, .. } => Reservation::Server {
                bytes,
                loads: 0,
                fc_pid,
            },
            other => other,
        }
    }

    pub fn with_pid(self, pid: u32) -> Reservation {
        match self {
            Reservation::Hugepages { pages, .. } => Reservation::Hugepages {
                pages,
                fc_pid: Some(pid),
            },
            Reservation::Ram { bytes, .. } => Reservation::Ram {
                bytes,
                fc_pid: Some(pid),
            },
            Reservation::Server { bytes, loads, .. } => Reservation::Server {
                bytes,
                loads,
                fc_pid: Some(pid),
            },
            Reservation::Sandbox { bytes, .. } => Reservation::Sandbox {
                bytes,
                pid: Some(pid),
            },
        }
    }
}

/// The cgroup v2 path in a `/proc/<pid>/cgroup` (its `0::` line), relative to the mount.
pub fn cgroup_of(proc_cgroup: &str) -> Option<&str> {
    proc_cgroup
        .lines()
        .find_map(|l| l.strip_prefix("0::"))
        .map(|p| p.trim_start_matches('/'))
        .filter(|p| !p.is_empty())
}

/// Copy-on-write 2 MiB pages of a process's hugetlb mappings: the `anon=` counts of the `huge`
/// lines of its `/proc/<pid>/numa_maps` (in pages: hugetlb entries count one per huge page).
/// A private hugetlbfs mapping's page is anonymous exactly when the guest wrote it.
pub fn hugetlb_anon_pages(numa_maps: &str) -> u64 {
    numa_maps
        .lines()
        .filter(|l| l.split_whitespace().any(|w| w == "huge") && l.contains("kernelpagesize_kB=2048"))
        .filter_map(|l| {
            l.split_whitespace()
                .find_map(|w| w.strip_prefix("anon="))
                .and_then(|n| n.parse::<u64>().ok())
        })
        .sum()
}

/// A sandbox's own cgroup in its `/proc/<pid>/cgroup` ([`is_vm_id`]). `None` when it ran without
/// one, e.g. in the daemon's service cgroup, whose usage is every sandbox's.
pub fn sandbox_cgroup(proc_cgroup: &str) -> Option<&str> {
    cgroup_of(proc_cgroup).filter(|p| p.rsplit('/').next().is_some_and(is_vm_id))
}

/// What a sandbox's cgroup holds of its own memory, from its `memory.stat`: `anon` plus
/// `shmem` (gVisor's memory file is a memfd). Page cache is left out: `MemAvailable` already
/// counts it as available.
pub fn sandbox_bytes(memory_stat: &str) -> u64 {
    memory_stat
        .lines()
        .filter_map(|l| l.split_once(' '))
        .filter(|(k, _)| matches!(*k, "anon" | "shmem"))
        .filter_map(|(_, v)| v.trim().parse::<u64>().ok())
        .sum()
}

/// The memory a process has of its own, in bytes, from its `/proc/<pid>/status`: a counter there, which
/// costs nothing to read. (`smaps_rollup` walks all of the process's page tables for the same: 3 to 9 ms a
/// server on 4 KiB copies, and every start reads each server's.)
pub fn anon_bytes(status: &str) -> u64 {
    crate::probe::meminfo_value(status, "RssAnon").map_or(0, |kb| kb << 10)
}

/// What live instances are promised and haven't taken, per resource: `(hugepages, ram bytes)`.
/// `consumed` reads what a reservation's process has taken so far (0 when unknown).
pub fn outstanding<'a>(
    live: impl IntoIterator<Item = &'a Reservation>,
    consumed: &dyn Fn(&Reservation) -> u64,
) -> (u64, u64) {
    live.into_iter().fold((0, 0), |(p, b), r| {
        let (pages, bytes) = r.left(consumed(r));
        (p + pages, b + bytes)
    })
}

/// What a RAM admission is for: each refusal names its own resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RamUse {
    /// A 4 KiB guest's anonymous (UFFD) or copy-on-write (file-4k) memory.
    Guest4k,
    /// A gVisor sandbox's whole memory.
    Sandbox,
    /// A checkpoint's (`snap`) staging copy of the memory, and its 4 KiB forks.
    CheckpointStaging,
    /// A hibernate's staging copy of the memory.
    HibernateStaging,
    /// A build: its bake VM, its snapshot VM and that VM's staging copy.
    Build,
    /// A tmpfs hot tier.
    TmpfsHot,
}

impl RamUse {
    pub fn resource(self) -> &'static str {
        match self {
            RamUse::Guest4k => "4 KiB guest RAM",
            RamUse::Sandbox => "gVisor sandbox RAM",
            RamUse::CheckpointStaging => "checkpoint staging RAM",
            RamUse::HibernateStaging => "hibernate staging RAM",
            RamUse::Build => "build RAM",
            RamUse::TmpfsHot => "tmpfs hot tier RAM",
        }
    }

    /// The RAM use of an instance's reservation (`None`: hugepages).
    pub fn of(r: &Reservation) -> Option<RamUse> {
        match r {
            Reservation::Hugepages { .. } => None,
            Reservation::Ram { .. } | Reservation::Server { .. } => Some(RamUse::Guest4k),
            Reservation::Sandbox { .. } => Some(RamUse::Sandbox),
        }
    }
}

/// What RAM an admission must leave besides its own need, for a refusal's message: `outstanding`
/// bytes promised to other VMs and staging copies and not yet used (left out when none), and
/// the headroom (`2048 MiB promised to other VMs and copies, not yet used, + 512 MiB kept free
/// for the host`).
pub fn ram_kept(outstanding: u64) -> String {
    let promised = match outstanding.div_ceil(1 << 20) {
        0 => String::new(),
        mib => format!("{mib} MiB promised to other VMs and copies, not yet used, + "),
    };
    format!("{promised}{RAM_HEADROOM_MIB} MiB kept free for the host")
}

/// Whether RAM admits `bytes` more for `what`: `MemAvailable` must cover it, every live guest's
/// unconsumed promise and the headroom. A refusal counts MiB and says what it is made of
/// (`build RAM (4112 MiB for it + 512 MiB kept free for the host)`, [`ram_kept`]); what it needs is
/// their sum, each part rounded up.
pub fn ram_admits(mem_available: u64, outstanding: u64, bytes: u64, what: RamUse) -> Result<()> {
    if mem_available >= bytes + outstanding + (RAM_HEADROOM_MIB << 20) {
        return Ok(());
    }
    let mib = |b: u64| b.div_ceil(1 << 20);
    Err(PropelError::CapacityExhausted {
        unit: "MiB".into(),
        resource: format!(
            "{} ({} MiB for it + {})",
            what.resource(),
            mib(bytes),
            ram_kept(outstanding),
        ),
        need: mib(bytes) + mib(outstanding) + RAM_HEADROOM_MIB,
        available: mem_available >> 20,
        retry_after_s: propel_proto::error::DEFAULT_RETRY_AFTER_S,
    })
}

/// A RAM admission against `sys`'s host: `bytes` for `what` must fit beside `ram_outstanding` and
/// the headroom ([`ram_admits`]). Only when they don't, the pool hands back the grown hugepages
/// nothing holds beyond `keep_pages` (live instances' unconsumed promises) — pages a killed
/// instance left in the pool still count as used in `MemAvailable` — and it is asked again. With
/// room to spare they stay: the next hot tier or instance takes them, and a pool shrunk here to be
/// grown again moments later costs the kernel over a second for 2 GiB.
pub fn admit_ram(
    sys: &dyn crate::hugepool::PoolSys,
    keep_pages: u64,
    ram_outstanding: u64,
    bytes: u64,
    what: RamUse,
) -> Result<()> {
    let fits = || {
        let avail = sys
            .mem_available()
            .ok_or_else(|| PropelError::Internal("/proc/meminfo has no MemAvailable".into()))?;
        ram_admits(avail, ram_outstanding, bytes, what)
    };
    match fits() {
        Err(PropelError::CapacityExhausted { .. }) => {
            crate::hugepool::release(sys, keep_pages);
            fits()
        }
        other => other,
    }
}

/// Admits reservation `res` on `sys` beside what live instances still hold (`live()`: their
/// unconsumed `(pages, bytes)`, read afresh at each check, since they keep faulting): a 2 MiB
/// pool grown for its worst case (never past what 4 KiB guests were promised in RAM), or RAM
/// checked against `MemAvailable` ([`admit_ram`]), `holes` bytes of its hot file with it
/// ([`share_of_holes`]) — else `capacity_exhausted`. The daemon's
/// [`host::admit`] runs it under the hot-tier lock; the host model (`hostmodel`, a test) runs it
/// against a simulated host.
pub fn admit_on(
    sys: &dyn crate::hugepool::PoolSys,
    live: &dyn Fn() -> (u64, u64),
    res: Reservation,
    holes: u64,
) -> Result<()> {
    match res {
        Reservation::Hugepages { pages: need, .. } => {
            // Live instances' share, as last read by the pool (for the refusal's message).
            let held = std::cell::Cell::new(0);
            crate::hugepool::ensure_usable(
                sys,
                &|| {
                    held.set(live().0);
                    need + held.get()
                },
                &|| live().1,
                crate::backing::POOL_SLACK_PAGES,
            )
            .map_err(|e| {
                // The need counts both, so a refusal says what it is made of.
                let mib = |pages: u64| pages * crate::backing::HUGEPAGE_MIB;
                match held.get() {
                    0 => e.noting(format_args!("{} MiB for this server", mib(need))),
                    held => e.noting(format_args!(
                        "{} MiB for this server + {} MiB promised to running ones, not yet used",
                        mib(need),
                        mib(held)
                    )),
                }
            })
        }
        Reservation::Ram { .. } | Reservation::Server { .. } | Reservation::Sandbox { .. } => {
            let (pages, bytes) = live();
            let what = RamUse::of(&res).unwrap_or(RamUse::Guest4k);
            let need = res.need().1 + holes;
            admit_ram(sys, pages, bytes, need, what).map_err(|e| res.explains(e, holes))
        }
    }
}

/// Checks on `sys` that `ram` more bytes for `what` ([`admit_ram`]) and then `pages` more 2 MiB
/// pages (the pool grown for them, leaving that RAM) fit on top of what live instances still hold
/// (`live()`, as in [`admit_on`]): a checkpoint's staging copy, hot tier and forks, a hibernate's
/// staging copy, a build's VMs.
pub fn room_on(
    sys: &dyn crate::hugepool::PoolSys,
    live: &dyn Fn() -> (u64, u64),
    pages: u64,
    ram: u64,
    what: RamUse,
) -> Result<()> {
    if ram > 0 {
        let (keep, bytes) = live();
        // What `pages` is about to take stays: handed back, it would only be grown again.
        admit_ram(sys, keep + pages, bytes, ram, what)?;
    }
    if pages > 0 {
        crate::hugepool::ensure_usable(
            sys,
            &|| pages + live().0,
            &|| live().1 + ram,
            crate::backing::POOL_SLACK_PAGES,
        )?;
    }
    Ok(())
}

/// Checks on `sys` that the live server that holds `res`, with `used` bytes taken, may touch all of its memory
/// and fill the `holes` of its hot file: that what it isn't promised of that fits too, beside what every live
/// one is (`live()`, as in [`admit_on`], this one's with it). Returns how much that is, to be held meanwhile.
///
/// One that has all of it already (a world after its first boot) takes nothing. One that is counted whole was
/// promised all of it as it started, so nobody else loses by it. But it has to be there still: other programs
/// may have it by now, and the kernel would end the server that is about to be saved.
pub fn all_of_on(
    sys: &dyn crate::hugepool::PoolSys,
    live: &dyn Fn() -> (u64, u64),
    res: &Reservation,
    used: u64,
    holes: Holes,
) -> Result<u64> {
    let (Reservation::Server { bytes, .. } | Reservation::Ram { bytes, .. }) = *res else {
        // It has had all of it since its start.
        return Ok(0);
    };
    let lacks = bytes.saturating_sub(used);
    let takes = lacks + holes.all;
    if takes == 0 {
        return Ok(0);
    }
    let rest = lacks.saturating_sub(res.left(used).1) + holes.all.saturating_sub(holes.promised);
    let whole = matches!(res, Reservation::Ram { .. }) && rest == 0;
    let there = || sys.mem_available().unwrap_or(0);
    if whole && there() >= takes + crate::room::SHORT_BELOW {
        return Ok(0);
    }
    let (pages, promised) = live();
    admit_ram(sys, pages, promised, rest, RamUse::Guest4k)?;
    Ok(rest)
}

/// Runs `attempt`; while it is refused for capacity and `evict` frees something for that
/// refusal (an idle hot tier whose disk tier is ready, never the one being restored; nothing
/// when even all of them couldn't cover it), tries again. Propel's own cache never refuses
/// work: only a host short even without it does.
pub fn with_eviction<T>(
    mut attempt: impl FnMut() -> Result<T>,
    mut evict: impl FnMut(&PropelError) -> bool,
) -> Result<T> {
    loop {
        match attempt() {
            Err(e) if e.code() == propel_proto::ErrorCode::CapacityExhausted && evict(&e) => {}
            other => return other,
        }
    }
}

/// What this machine has available of memory now, in bytes (`None` on macOS).
pub fn available() -> Option<u64> {
    mem_available(&std::fs::read_to_string("/proc/meminfo").ok()?)
}

/// `MemAvailable` from `/proc/meminfo`, in bytes.
pub fn mem_available(meminfo: &str) -> Option<u64> {
    crate::probe::meminfo_value(meminfo, "MemAvailable").map(|kb| kb << 10)
}

#[cfg(unix)]
pub mod host;

/// Instance directories as the daemon leaves them, for tests across modules.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use propel_proto::api::Timings;

    /// A record of snapshot `snp_01JQ7Z0000000000000000000A` (`lobby`), slot 3, 1 day ahead.
    pub(crate) fn record(id: &str, name: Option<&str>, state: InstanceState) -> Record {
        Record {
            instance: Instance {
                id: id.into(),
                name: name.map(str::to_owned),
                owner: None,
                snapshot: "snp_01JQ7Z0000000000000000000A".into(),
                snapshot_name: Some("lobby".into()),
                state,
                slot: Some(3),
                backend: Default::default(),
                memory_backing: MemoryBacking::Hugetlb2m,
                memory_backing_reason: None,
                older_snapshot_reason: None,
                ports: vec![],
                clock: None,
                timings_ms: Timings::default(),
                pid: Some(42),
                created_at: "2026-12-09T00:00:00Z".into(),
                error: None,
                log_offset: Some(7),
                uffd: None,
                transferred: None,
                cut_off: None,
                volume: None,
                volume_name: None,
                cold_boot_reason: None,
                wake: None,
            },
            holder_pid: 41,
            clock_offset_ms: 86_400_000,
            clock_from: Default::default(),
            inject_entropy: true,
            gateway_status: None,
            metadata: None,
            metadata_version: 0,
            queued: false,
            cold_boot: false,
        }
    }

    /// A live instance of snapshot `snapshot` in `state` (`queued` or admitted) under `root`:
    /// its id and holder lock.
    pub(crate) fn instance_of(
        root: &Path,
        snapshot: &str,
        state: InstanceState,
        queued: bool,
    ) -> (String, crate::fsx::FileLock) {
        let id = instance_id();
        let mut r = record(&id, None, state);
        r.instance.snapshot = snapshot.to_owned();
        r.queued = queued;
        let lock = put(root, &id, Some(&r), true).unwrap();
        (id, lock)
    }

    /// Rewrites instance `root/id`'s record through `f`.
    pub(crate) fn set_record(root: &Path, id: &str, f: impl FnOnce(&mut Record)) {
        let dir = root.join(id);
        let mut r = read_record(&dir).unwrap();
        f(&mut r);
        crate::fsx::write_json(&dir.join(RECORD), &r, 0o644).unwrap();
    }

    /// Instance dir `root/id` with record `r`; `live` holds its holder lock (returned).
    pub(crate) fn put(root: &Path, id: &str, r: Option<&Record>, live: bool) -> Option<crate::fsx::FileLock> {
        let d = root.join(id);
        std::fs::create_dir_all(&d).unwrap();
        if let Some(r) = r {
            crate::fsx::write_json(&d.join(RECORD), r, 0o644).unwrap();
        }
        live.then(|| crate::fsx::try_lock_file(&d.join(HOLDER_LOCK)).unwrap().unwrap())
    }
}

#[cfg(test)]
mod tests;
