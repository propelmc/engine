//! HTTP/JSON API v1 DTOs (spec §5.2).
//!
//! Types that embed core-owned schemas (the recipe, the snapshot manifest) are generic over that
//! payload so this crate never depends on `propel-core`; they default to raw JSON for clients
//! that don't need the typed form.

use crate::error::ErrorObject;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_true(b: &bool) -> bool {
    *b
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

fn yes() -> bool {
    true
}

/// Response header naming the API major version every daemon response is served under.
pub const API_HEADER: &str = "Propel-Api";
/// `POST /v1/blobs`: the sha256 (bare hex) the body must hash to.
pub const SHA256_HEADER: &str = "Propel-Sha256";
/// NDJSON content type: `Accept` on a request that may stream, `Content-Type` on a stream.
pub const NDJSON: &str = "application/x-ndjson";

// ---- version / health ----------------------------------------------------------------------

/// `propel-engine version --json` (also the build identity a client compares against `/v1/health`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionInfo {
    pub version: String,
    pub build_id: String,
    /// sha256 (bare hex) of the embedded guard agent jar; equals `guest/agent/SHA256`.
    pub agent_sha256: String,
    /// sha256 of the embedded guest init, `null` for a dev build that embeds the zero-byte stub.
    pub guest_init_sha256: Option<String>,
    pub api: u32,
    /// sha256 of the embedded `x86_64-unknown-linux-musl` `propel-engine` a Windows client installs
    /// into its WSL2 distro; absent when none is embedded (every Linux and macOS build, a dev build
    /// on Windows).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linux_x86_64_sha256: Option<String>,
    /// On a Mac, the directory of the e2fsprogs their disks are made
    /// with: Propel's own (`…/runtime/e2fsprogs/<version>`), or installed ones. Absent elsewhere, and
    /// where there are none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub e2fsprogs: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthStatus {
    Ok,
    Degraded,
}

/// What instances get (`Instance.memory_backing`, `Health.memory_backing.mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MemoryBacking {
    /// Firecracker `File` backend on a hugetlbfs mem file.
    #[serde(rename = "hugetlb-2m")]
    Hugetlb2m,
    /// Firecracker `Uffd` backend: anonymous 4 KiB memory, faults served by the daemon.
    #[serde(rename = "uffd-4k")]
    Uffd4k,
    /// Firecracker `File` backend on a tmpfs mem file (`MAP_PRIVATE`), or on macOS a file on the disk:
    /// instances share it and copy what they change, 4 KiB at a time. On Linux `auto` takes it on bare
    /// metal.
    #[serde(rename = "file-4k")]
    File4k,
    /// gVisor: `runsc restore` copies the checkpoint's pages into the sandbox's own memory file,
    /// so nothing is shared between instances.
    #[serde(rename = "memfd")]
    Memfd,
}

impl MemoryBacking {
    pub fn as_str(self) -> &'static str {
        match self {
            MemoryBacking::Hugetlb2m => "hugetlb-2m",
            MemoryBacking::Uffd4k => "uffd-4k",
            MemoryBacking::File4k => "file-4k",
            MemoryBacking::Memfd => "memfd",
        }
    }
}

/// What runs an instance (`Health.backend`, `Instance.backend`), decided once when the daemon
/// starts: a Firecracker microVM on a host with KVM, else a gVisor (`runsc`) sandbox; on macOS a
/// microVM of Propel's own VM host.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendId {
    #[default]
    Firecracker,
    Gvisor,
    /// Apple's Hypervisor.framework.
    Hvf,
}

impl BackendId {
    pub fn as_str(self) -> &'static str {
        match self {
            BackendId::Firecracker => "firecracker",
            BackendId::Gvisor => "gvisor",
            BackendId::Hvf => "hvf",
        }
    }

    /// Its name in prose: `Firecracker`, `gVisor`, `Hypervisor.framework`.
    pub fn title(self) -> &'static str {
        match self {
            BackendId::Firecracker => "Firecracker",
            BackendId::Gvisor => "gVisor",
            BackendId::Hvf => "Hypervisor.framework",
        }
    }
}

impl std::fmt::Display for BackendId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::fmt::Display for MemoryBacking {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Where the host's KVM comes from (spec §6.1 "result" column).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EnvClass {
    /// No hypervisor below us.
    BareMetal,
    /// Nested under Hyper-V (Azure; most GitHub-hosted runners).
    HypervNested,
    /// Nested under KVM (AWS Nitro, GCP, a local QEMU).
    KvmNested,
    /// Nested under another x86 hypervisor (VMware, Xen, …).
    OtherNested,
    /// arm64 nested under Apple's Virtualization.framework (an M3 or later).
    AppleVzNested,
    /// arm64 nested under anything else.
    ArmNested,
}

impl EnvClass {
    pub fn as_str(self) -> &'static str {
        match self {
            EnvClass::BareMetal => "bare-metal",
            EnvClass::HypervNested => "hyperv-nested",
            EnvClass::KvmNested => "kvm-nested",
            EnvClass::OtherNested => "other-nested",
            EnvClass::AppleVzNested => "apple-vz-nested",
            EnvClass::ArmNested => "arm-nested",
        }
    }
}

impl std::fmt::Display for EnvClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HugepagePolicy {
    Dynamic,
    Static,
}

/// How much of its `memory` a server in ordinary memory (4 KiB pages) counts with against the host's
/// RAM (`propel-engine serve --room`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoomPolicy {
    /// What it uses, and some room to grow.
    #[default]
    Expected,
    /// All of it, whether it uses it or not.
    Full,
}

impl RoomPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            RoomPolicy::Expected => "expected",
            RoomPolicy::Full => "full",
        }
    }
}

impl std::fmt::Display for RoomPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The host's RAM as the daemon counts with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryInfo {
    /// How servers in ordinary memory are counted. (Those in 2 MiB pages, `hugetlb-2m`, count whole
    /// either way; so do gVisor's, whose daemon says `full`.)
    pub room: RoomPolicy,
    /// `MemAvailable` now. Absent on macOS, where nothing is refused for RAM.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_mib: Option<u64>,
    /// What servers, builds and copies were promised of it and haven't taken yet.
    pub promised_mib: u64,
    /// So little is available that the kernel may soon end a server. `true` until it is over.
    pub short: bool,
    /// Why the kernel doesn't count each server's memory by itself here (in a container, mostly). A server
    /// that it ends for want of memory is then told as any other crash, and the dump of one isn't slowed
    /// down when little is left. Absent where it does, and where there is nothing of the kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uncounted: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostSummary {
    pub arch: String,
    pub env: EnvClass,
    pub kernel: String,
    pub cpu: String,
    pub kvm: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryBackingInfo {
    pub mode: MemoryBacking,
    pub reason: String,
    /// What a snapshot or server gets at the moment rather than `mode` if it needs more 2 MiB pages than the pool
    /// has: that couldn't grow for the last one that needed it to, and still can't.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instead: Option<MemoryBacking>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HugepageInfo {
    pub policy: HugepagePolicy,
    pub total: u64,
    pub free: u64,
    pub reserved: u64,
    pub baseline: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotInfo {
    pub total: u32,
    pub used: u32,
    /// Slots kept by asleep (or stopped) instances for their wake-on-join gateway
    /// (`propel-engine serve --max-asleep`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asleep: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetsInfo {
    pub provider: String,
    pub assets_hash: String,
    /// The Firecracker version; empty (and left out) on the gVisor backend.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub firecracker: String,
    /// The runsc release on the gVisor backend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gvisor: Option<String>,
}

/// `GET /v1/health`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Health {
    pub status: HealthStatus,
    pub version: String,
    pub build_id: String,
    pub api: u32,
    /// What runs instances here (absent from a daemon before v0.2: Firecracker).
    #[serde(default)]
    pub backend: BackendId,
    pub host: HostSummary,
    pub memory_backing: MemoryBackingInfo,
    /// Absent from a daemon that predates `--room` (every server counts with all of its memory).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<MemoryInfo>,
    pub hugepages: HugepageInfo,
    pub slots: SlotInfo,
    pub instances: u32,
    pub prepares_in_flight: u32,
    pub assets: AssetsInfo,
    /// The daemon's pid (what `systemctl kill` and the ITs signal).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// The concurrency cap (`--max-instances`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_instances: Option<u32>,
    /// The most asleep instances that keep their slot and wake-on-join gateway
    /// (`--max-asleep`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_asleep: Option<u32>,
    /// Spawns and builds queued for capacity (`wait_capacity_ms`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity_waiters: Option<u32>,
    /// Disk tiers still being written in the background.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_tiers_pending: Option<u32>,
    /// Disk tiers that couldn't be written (`failed`, with the `error`, in their snapshots).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_tiers_failed: Option<u32>,
    /// What the startup reconcile cleaned up after the previous daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconcile: Option<ReconcileReport>,
    /// The object store remote tiers page from (`propel-engine serve --remote-url`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<RemoteInfo>,
    /// The capabilities this daemon offers (its build and its backend), sorted: the names in
    /// [`features`]. Absent from a daemon that predates them (read as none).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub features: Vec<String>,
    /// The daemon's own answer to whether it has work a stop, an upgrade or an uninstall would
    /// end (`Backend::busy`: what keeps an idle-exit daemon up, network groups, wakes and a
    /// push or pull running in its request included).
    /// Absent from a daemon that predates it: [`Health::is_busy`] falls back to the counts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub busy: Option<bool>,
}

/// `Health.features`: what a client checks before it plans around a capability. Each name is
/// `<area>.<capability>` (lowercase ASCII, `.` and `_`); within API v1 a name is never renamed or
/// repurposed, and a backend without the capability leaves it out. A name is added only when a
/// client would change what it does on its presence (a new route, a backend-conditional route,
/// a required guest behaviour, a request field an older daemon would ignore), never for an
/// additive response field.
pub mod features {
    use super::BackendId;

    /// `HEAD`/`GET`/`POST /v1/blobs`.
    pub const BLOBS: &str = "blobs";
    /// Every restore renews the guest kernel's and the JVM's random state.
    pub const GUEST_RENEW_ENTROPY: &str = "guest.renew_entropy";
    /// `POST /v1/instances/{id}/checkpoint` (`snap`).
    pub const INSTANCES_CHECKPOINT: &str = "instances.checkpoint";
    /// A checkpoint short of memory stages its dump on disk, or takes over its parent's hot tier
    /// (while nothing else restores from it and its disk tier is ready), before it is refused; on
    /// hosts with 2 MiB pages. `CheckpointResponse::memory` says what it took.
    pub const INSTANCES_CHECKPOINT_LEAN: &str = "instances.checkpoint_lean";
    /// `clock_offset_ms` on `POST /v1/instances`.
    pub const INSTANCES_CLOCK_OFFSET: &str = "instances.clock_offset";
    /// `clock_from` on `POST /v1/instances`: a guest that goes on from the snapshot's own time.
    pub const INSTANCES_CLOCK_FROM: &str = "instances.clock_from";
    /// `PUT /v1/instances/{id}/metadata` and the guest metadata service.
    pub const INSTANCES_METADATA: &str = "instances.metadata";
    /// `owner` on `POST /v1/instances` and on an instance: whose it is.
    pub const INSTANCES_OWNER: &str = "instances.owner";
    /// `POST /v1/instances/{id}/plugins`: plugins for a server that runs already.
    pub const INSTANCES_PLUGINS: &str = "instances.plugins";
    /// `snapshot` on `POST /v1/instances/{id}/reset`: another snapshot at the same address.
    pub const INSTANCES_RESET_SNAPSHOT: &str = "instances.reset_snapshot";
    /// `/v1/networks`: one-way network groups.
    pub const NETWORKS: &str = "networks";
    /// `POST /v1/plugins/resolve`.
    pub const PLUGINS_RESOLVE: &str = "plugins.resolve";
    /// Remote snapshot tiers: push, pull and restores paged from an object store.
    pub const SNAPSHOTS_REMOTE: &str = "snapshots.remote";
    /// `grace_s` on `POST /v1/snapshots/prune`: unreferenced files are kept for a grace after
    /// they were last written or asked for, so a prune can run beside other work.
    pub const SNAPSHOTS_PRUNE_GRACE: &str = "snapshots.prune_grace";
    /// `POST /v1/snapshots/{id}/cool`: its hot tier leaves RAM once nothing uses it.
    pub const SNAPSHOTS_COOL: &str = "snapshots.cool";
    /// `fail_on_log` on `POST /v1/snapshots`: a build stops at a log line that says it can't work.
    pub const SNAPSHOTS_FAIL_ON_LOG: &str = "snapshots.fail_on_log";
    /// `snapshot.layers` in a recipe and `layering` on a snapshot: a build where only a few plugins
    /// changed loads them into a server that runs already.
    pub const SNAPSHOTS_LAYERS: &str = "snapshots.layers";
    /// `wait_capacity_ms` on `POST /v1/snapshots`: a build waits for room in the capacity gate.
    pub const SNAPSHOTS_WAIT_CAPACITY: &str = "snapshots.wait_capacity";
    /// Volumes made and used (`POST /v1/volumes`, a spawn's volume), hibernate, wake and
    /// wake-on-join. Listing and deleting volumes works on every backend.
    pub const VOLUMES: &str = "volumes";

    /// What every backend offers.
    pub const ALL_BACKENDS: [&str; 11] = [
        BLOBS,
        GUEST_RENEW_ENTROPY,
        INSTANCES_METADATA,
        INSTANCES_OWNER,
        INSTANCES_RESET_SNAPSHOT,
        NETWORKS,
        PLUGINS_RESOLVE,
        SNAPSHOTS_COOL,
        SNAPSHOTS_FAIL_ON_LOG,
        SNAPSHOTS_PRUNE_GRACE,
        SNAPSHOTS_WAIT_CAPACITY,
    ];
    /// What only a microVM offers: the daemon refuses each on gVisor (`env_unsupported`).
    pub const MICROVMS_ONLY: [&str; 6] = [
        INSTANCES_CHECKPOINT,
        INSTANCES_CLOCK_FROM,
        INSTANCES_CLOCK_OFFSET,
        INSTANCES_PLUGINS,
        SNAPSHOTS_LAYERS,
        VOLUMES,
    ];
    /// What only Firecracker offers.
    pub const FIRECRACKER_ONLY: [&str; 2] = [INSTANCES_CHECKPOINT_LEAN, SNAPSHOTS_REMOTE];

    /// The features of a daemon running `backend`, sorted.
    pub fn for_backend(backend: BackendId) -> Vec<String> {
        let some: &[&[&str]] = match backend {
            BackendId::Firecracker => &[&MICROVMS_ONLY, &FIRECRACKER_ONLY],
            BackendId::Gvisor => &[],
            BackendId::Hvf => &[&MICROVMS_ONLY],
        };
        let mut v: Vec<String> = ALL_BACKENDS
            .iter()
            .chain(some.iter().copied().flatten())
            .map(|&f| f.to_owned())
            .collect();
        v.sort_unstable();
        v
    }
}

impl Health {
    /// Pushes still uploading or waiting to retry (none without a store).
    pub fn pushes_pending(&self) -> u32 {
        self.remote.as_ref().map_or(0, |r| r.pushes_pending)
    }

    /// The background jobs an upgrade or a stop would cut short: disk tiers still being written
    /// and pushes still pending.
    pub fn background_jobs(&self) -> u32 {
        self.disk_tiers_pending
            .unwrap_or(0)
            .saturating_add(self.pushes_pending())
    }

    /// Whether the daemon has work a stop would end: its own [`Health::busy`], else (a daemon
    /// that predates it) a live instance, a build or a background job.
    pub fn is_busy(&self) -> bool {
        self.busy.unwrap_or_else(|| {
            self.instances > 0 || self.prepares_in_flight > 0 || self.background_jobs() > 0
        })
    }
}

/// What a daemon's startup reconcile found of a previous daemon (spec §3.2): v0.1 instances never
/// survive a restart, so everything they held is swept.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ReconcileReport {
    /// Firecracker (and other) processes still alive in an instance cgroup or instance dir:
    /// 0 when PDEATHSIG did its job.
    pub orphans_killed: u32,
    pub instances_removed: u32,
    /// `shm/staging/*` and `snapshots/.staging/*`.
    pub staging_removed: u32,
    /// `images/.tmp-*` bake scratch and crashed writers' temp files.
    pub scratch_removed: u32,
    pub slots_torn_down: u32,
    /// Hot files without a ready snapshot.
    pub hot_files_removed: u32,
    /// Disk tiers left pending, compressing again.
    pub disk_tiers_resumed: u32,
    /// Volume leases whose instance did not survive the restart.
    pub leases_released: u32,
    /// Volume-backed instances whose VM died with the old daemon (or mid-hibernate): `stopped`,
    /// so their next wake cold-boots from the volume.
    pub instances_stopped: u32,
}

// ---- snapshots -----------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Store {
    #[default]
    Disk,
    Memory,
}

/// How a build made a snapshot ([`features::SNAPSHOTS_LAYERS`]): `layering` in the snapshot and its
/// manifest, where its recipe has plugins.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Layering {
    /// Whether it is a base that got the plugins which changed while its server ran. Else every plugin
    /// started with the server.
    pub used: bool,
    /// The base's id. It may be gone since: the snapshot doesn't need it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// The plugins that were loaded into it, in the order they were enabled in.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub late: Vec<String>,
    /// What may be otherwise than after a start with them, a line each: the errors they logged among it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub problems: Vec<String>,
    /// Of the late plugins those at work as the snapshot was made that nobody waited for, as their work had no end
    /// the last time. A build with `force` waits for them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unwaited: Vec<String>,
    /// Why it wasn't, in a word. Expect one that isn't known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The same in a sentence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// `detail` tells to give the server more memory.
    #[serde(skip_serializing_if = "is_false")]
    pub lacked_memory: bool,
    /// The plugins that the next builds load late, once the daemon has made the base without them that this
    /// build asked it for. Empty where it asked for none, or there was no room for one.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub next_late: Vec<String>,
}

impl Layering {
    /// The reason of a build whose recipe forbids it (`snapshot.layers = false`).
    pub const DISABLED: &str = "disabled";

    pub fn is_disabled(&self) -> bool {
        self.reason.as_deref() == Some(Self::DISABLED)
    }
}

/// What there is to say of a snapshot's warmup join: `warmup_join` in the snapshot and its manifest.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WarmupJoin {
    /// The recipe itself says `warmup_join = true`: a build of it fails without the join.
    #[serde(skip_serializing_if = "is_false")]
    pub required: bool,
    /// The snapshot was made without it, though it was to have it: why, what that costs, and how to say that
    /// it is meant, for whoever uses `propel-engine` itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
    /// How that came, in a word: `failed` in this build, or `failed_before`, so that this one didn't try it.
    /// Expect one that isn't known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// What went wrong and no more, for a tool that has words of its own for the rest.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// `POST /v1/snapshots`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateSnapshotRequest<R = Value> {
    pub recipe: R,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default)]
    pub store: Store,
    #[serde(default)]
    pub force: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_age_s: Option<u64>,
    /// Fail if resolution would change `lock` (`--locked`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub locked: bool,
    /// The client's `propel.lock`, if any: it pins remote inputs like `Cargo.lock`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock: Option<Value>,
    /// The recipe's file on the client, for messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// What the recipe's local inputs (`path` plugins, `files`, `world`) hashed to on the client,
    /// uploaded as blobs first. Without it, a recipe with local inputs is `recipe_invalid`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inputs: Option<UploadedInputs>,
    /// How long the build may wait for room ([`features::SNAPSHOTS_WAIT_CAPACITY`]), from its
    /// arrival, for both its VMs: `0` refuses at once (`capacity_exhausted`), as a daemon without
    /// the feature always does. Left out when `0`, so an older daemon still takes the request.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub wait_capacity_ms: u64,
    /// Regexes ([`features::SNAPSHOTS_FAIL_ON_LOG`]): the build fails (`boot_failed`) as soon as
    /// its snapshot VM logs an ANSI-stripped line one of them matches before it is ready. Never
    /// part of what the snapshot is: an identical one already built is reused whatever it logged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fail_on_log: Vec<String>,
}

/// A recipe's local inputs as uploaded blobs (spec §5.3: the client uploads `path`/`files`/`world`
/// inputs; the daemon resolves everything else).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UploadedInputs {
    /// `plugins[i]` (a `path` plugin) → its jars, in the client's expansion order.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub plugins: BTreeMap<u32, Vec<UploadedFile>>,
    /// `files[i]` → the sha256 of its `src`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub files: BTreeMap<u32, String>,
    /// The sha256 of the world directory's deterministic tar.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub world: Option<String>,
    /// `mods[i]` (a `path` mod) → its jars, as for `plugins`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub mods: BTreeMap<u32, Vec<UploadedFile>>,
    /// The sha256 of a custom server's local `jar`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_jar: Option<String>,
    /// The sha256 of Velocity's `forwarding_secret_file`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forwarding_secret: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UploadedFile {
    /// The jar's file name (it is installed as `plugins/<name>`).
    pub name: String,
    pub sha256: String,
}

/// Why a snapshot can't be restored on this host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IneligibleKind {
    NotReady,
    Expired,
    /// A host property differs from the fingerprint (→ `snapshot_stale`).
    Mismatch,
    /// A value this build can't restore, e.g. a v0.2 `disk_mode` (→ `unsupported_snapshot`).
    Unsupported,
    ImageMissing,
    ImageSizeMismatch,
    /// Memory-only (no ready disk tier) and its hot file is gone: it can never be restored.
    MemoryLost,
    /// This host's fingerprint can't be known (no Linux host with installed runtime assets).
    HostUnknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IneligibleReason {
    /// Dotted manifest path, e.g. `fingerprint.host_kernel.release` or `artifacts.images[1].path`.
    pub field: String,
    pub kind: IneligibleKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<Value>,
}

/// A snapshot as served by the API: the full manifest plus host-relative eligibility.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot<M = Map<String, Value>> {
    #[serde(flatten)]
    pub manifest: M,
    pub eligible: bool,
    #[serde(default)]
    pub ineligible_reasons: Vec<IneligibleReason>,
    /// Set on `POST /v1/snapshots` when an identical eligible snapshot was returned.
    #[serde(default, skip_serializing_if = "is_false")]
    pub cached: bool,
    /// Whether its hot tier is on the host: `present`, `missing` (recorded, its file gone: a
    /// reboot) or `none` (evicted, or handed over to a checkpoint). Without one, a spawn re-warms
    /// it from the disk tier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hot_state: Option<String>,
    /// Bytes it occupies (its directory plus its hot file).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    /// When an instance restored from it (a spawn, reset, checkpoint or wake) last came up, RFC
    /// 3339 UTC; absent when none has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_restored_at: Option<String>,
    /// `POST /v1/snapshots`: the lock of this resolution, for the client's `propel.lock`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock: Option<Value>,
    /// The lock differs from the one the request sent (or it sent none): write it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub lock_changed: bool,
}

impl<M> Snapshot<M> {
    /// A view of `manifest` with its eligibility; every optional field empty.
    pub fn new(manifest: M, eligible: bool, ineligible_reasons: Vec<IneligibleReason>) -> Self {
        Snapshot {
            manifest,
            eligible,
            ineligible_reasons,
            cached: false,
            hot_state: None,
            bytes: None,
            last_restored_at: None,
            lock: None,
            lock_changed: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildPhase {
    Resolve,
    Bake,
    Boot,
    Warmup,
    Settle,
    Prep,
    Snapshot,
    Hot,
    Commit,
}

impl BuildPhase {
    pub const ALL: [BuildPhase; 9] = [
        BuildPhase::Resolve,
        BuildPhase::Bake,
        BuildPhase::Boot,
        BuildPhase::Warmup,
        BuildPhase::Settle,
        BuildPhase::Prep,
        BuildPhase::Snapshot,
        BuildPhase::Hot,
        BuildPhase::Commit,
    ];

    /// The wire name (`"resolve"`, …).
    pub fn as_str(self) -> &'static str {
        match self {
            BuildPhase::Resolve => "resolve",
            BuildPhase::Bake => "bake",
            BuildPhase::Boot => "boot",
            BuildPhase::Warmup => "warmup",
            BuildPhase::Settle => "settle",
            BuildPhase::Prep => "prep",
            BuildPhase::Snapshot => "snapshot",
            BuildPhase::Hot => "hot",
            BuildPhase::Commit => "commit",
        }
    }
}

/// NDJSON events of a streaming `POST /v1/snapshots`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum BuildEvent<S = Snapshot> {
    Progress {
        phase: BuildPhase,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pct: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        msg: Option<String>,
    },
    Result {
        snapshot: S,
    },
    Error {
        error: ErrorObject,
    },
}

/// `POST /v1/snapshots/prune`. Expired and stale snapshots are removed unless `keep_expired` /
/// `keep_stale` keep them, or an older client's explicit `expired: false` / `stale: false` does.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PruneRequest {
    /// How older clients asked for expired snapshots' removal, always sent: `false` keeps them
    /// as it did then; absent, they are removed by default. `true` with `keep_expired` is `400`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expired: Option<bool>,
    /// As `expired`, for stale snapshots and `keep_stale`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale: Option<bool>,
    /// Keep snapshots past their `expires_at`.
    #[serde(skip_serializing_if = "is_false")]
    pub keep_expired: bool,
    /// Keep stale snapshots: ineligible on this host for a reason other than expiry.
    #[serde(skip_serializing_if = "is_false")]
    pub keep_stale: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep_last: Option<u32>,
    pub dry_run: bool,
    pub verify: bool,
    /// Prune the daemon's object store instead of the local store (remote GC): a remote snapshot
    /// goes only with no unexpired lease and while no known volume commits it.
    #[serde(skip_serializing_if = "is_false")]
    pub remote: bool,
    /// Unreferenced recipes, images, blobs and caches changed less than this many seconds ago
    /// are kept ([`features::SNAPSHOTS_PRUNE_GRACE`]); absent: [`DEFAULT_PRUNE_GRACE_S`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grace_s: Option<u64>,
}

/// The grace of a prune that names none: unreferenced files younger than this are kept, so an
/// upload a build is about to use survives a prune beside it.
pub const DEFAULT_PRUNE_GRACE_S: u64 = 600;

impl PruneRequest {
    /// The request a client sends: every default removal asked for explicitly too
    /// (`expired`/`stale`), so a daemon that predates the defaults removes the same, and the
    /// `keep_*` opt-outs only when set (a daemon that predates them refuses them rather than
    /// ignore them).
    pub fn new(keep_expired: bool, keep_stale: bool) -> PruneRequest {
        PruneRequest {
            expired: Some(!keep_expired),
            stale: Some(!keep_stale),
            keep_expired,
            keep_stale,
            ..PruneRequest::default()
        }
    }

    /// Whether expired snapshots go.
    pub fn removes_expired(&self) -> bool {
        !self.keep_expired && self.expired != Some(false)
    }

    /// How recently changed an unreferenced file is kept.
    pub fn grace(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.grace_s.unwrap_or(DEFAULT_PRUNE_GRACE_S))
    }

    /// Whether snapshots ineligible on this host for a reason but their expiry go.
    pub fn removes_stale(&self) -> bool {
        !self.keep_stale && self.stale != Some(false)
    }

    /// Why the request contradicts itself, if it does: a removal both asked for and kept.
    pub fn contradiction(&self) -> Option<&'static str> {
        if self.expired == Some(true) && self.keep_expired {
            Some("`expired` and `keep_expired` contradict each other")
        } else if self.stale == Some(true) && self.keep_stale {
            Some("`stale` and `keep_stale` contradict each other")
        } else {
            None
        }
    }
}

/// `POST /v1/snapshots/{id}/push`: the snapshot's disk tier, vmstate, index, boot log and the list of
/// what its server asked for first uploaded to the daemon's object store, its manifest last.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PushRequest {
    /// Once the remote tier is committed, drop the local memory tiers (hot file and
    /// `mem.chunks`): the snapshot then restores lazily from the store. `in_use` while a live
    /// instance restores from it.
    #[serde(skip_serializing_if = "is_false")]
    pub drop_local: bool,
}

/// `POST /v1/snapshots/pull`: a snapshot's manifest, vmstate, index, boot log and the list of what its
/// server asked for first fetched from the object store (or a public URL), committed locally with its
/// remote tier only.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PullRequest {
    /// A snapshot id, `<fingerprint_hash>/<id>` under the daemon's store, or an `http(s)://`
    /// URL of a snapshot's directory (read without credentials).
    pub remote: String,
    /// Also download `mem.chunks` whole into a local disk tier (download-then-restore).
    #[serde(skip_serializing_if = "is_false")]
    pub chunks: bool,
    /// Required to pull an `http(s)://` URL: the operator vouches for the publisher. A public
    /// snapshot's VM state is restored as root and names the host files Firecracker opens, so
    /// one pulled without it is refused (`invalid_argument`), and one pulled before this flag
    /// existed is ineligible until pulled again with it.
    #[serde(skip_serializing_if = "is_false")]
    pub trust_publisher: bool,
}

/// `POST /v1/snapshots/prune` with `remote: true`: what the remote GC removed and what it kept.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RemotePruneResponse {
    pub dry_run: bool,
    pub removed: Vec<RemotePruned>,
    pub kept: Vec<RemotePruned>,
    pub freed_bytes: u64,
}

/// One remote snapshot the GC judged: its id, `<fingerprint_hash>/<id>` key and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemotePruned {
    pub id: String,
    pub key: String,
    /// `expired`, `superseded`, `incomplete` (removed); `leased`, `committed`, `live`,
    /// `uploading`, `current`, `unknown` (kept).
    pub reason: String,
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// The daemon's object store (`Health.remote`): where it pushes, pulls and leases.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteInfo {
    /// The store's identity as manifests record it (endpoint and bucket; never credentials).
    pub store: String,
    /// The key prefix under the bucket.
    pub prefix: String,
    /// Whether requests are signed (SigV4) or anonymous.
    pub signed: bool,
    /// This host's lease name (`leases/<snapshot>/<host_id>`).
    pub host_id: String,
    /// Background uploads in flight or waiting to retry.
    #[serde(default)]
    pub pushes_pending: u32,
    /// Remote leases this host renews.
    #[serde(default)]
    pub leases: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneResponse {
    pub removed: Vec<String>,
    pub freed_bytes: u64,
}

/// `POST /v1/snapshots/{id}/cool` → 200.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoolResponse {
    /// The snapshot, found by its id, a prefix or its name.
    pub id: String,
    pub hot: CooledHot,
}

/// What becomes of a hot tier that a client no longer needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CooledHot {
    /// Not in RAM (any more).
    Gone,
    /// It goes once what holds it ends (its disk tier being written), unless an instance is
    /// restored from it or it is warmed first.
    Leaving,
    /// It stays, as if nobody had asked: something uses it, it is all the snapshot has, or the
    /// pool it is in is static.
    Stays,
}

/// `POST /v1/blobs` → 201.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobCreated {
    pub sha256: String,
    pub bytes: u64,
}

// ---- plugins -------------------------------------------------------------------------------

/// `POST /v1/plugins/resolve`: remote plugins turned into blobs in the store, as a build of a
/// recipe that names them would.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvePluginsRequest {
    /// The server they are for, which decides what fits: its software (`paper`), or a recipe's
    /// `server.type` (`paper@26.3`).
    pub server_type: String,
    pub plugins: Vec<ResolvePluginSpec>,
    /// The text of a `propel.lock`: what it pins is taken as pinned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock: Option<String>,
    /// Use only `lock` and what the store has, never the network (default: no).
    #[serde(default, skip_serializing_if = "is_false")]
    pub offline: bool,
}

/// One plugin to resolve.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    untagged,
    expecting = "a plugin is \"modrinth:<project>@<version>\" or {\"url\", \"sha256\"}"
)]
pub enum ResolvePluginSpec {
    /// `modrinth:<project>@<exact version>`, a recipe's shorthand.
    Shorthand(String),
    Url(ResolvePluginUrl),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvePluginUrl {
    /// `http(s)`, its path ending in the jar's file name.
    pub url: String,
    /// What the jar must hash to: `sha256:<hex>` or the bare hex.
    pub sha256: String,
}

/// `POST /v1/plugins/resolve` → 200.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvePluginsResponse {
    /// One per requested plugin, in the request's order.
    pub plugins: Vec<ResolvedPlugin>,
}

/// A plugin's jar, in the store: `GET /v1/blobs/{sha256}` serves it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedPlugin {
    /// The plain file name a build installs it as.
    pub filename: String,
    /// `sha256:<hex>`.
    pub sha256: String,
    pub bytes: u64,
}

// ---- instances -----------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitMode {
    #[default]
    Ready,
    None,
}

/// Default and bounds of `count` (instances per spawn request).
pub const DEFAULT_SPAWN_COUNT: u32 = 1;
pub const MAX_SPAWN_COUNT: u32 = 64;
/// Default `timeout_ms` of spawn and reset.
pub const DEFAULT_READY_TIMEOUT_MS: u64 = 30_000;

fn one() -> u32 {
    DEFAULT_SPAWN_COUNT
}
fn thirty_s() -> u64 {
    DEFAULT_READY_TIMEOUT_MS
}

/// Where a restored guest's wall clock goes on from (its monotonic clock always goes on from the
/// snapshot's).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClockFrom {
    /// Now, as the host has it, plus `clock_offset_ms`.
    #[default]
    Host,
    /// The moment the snapshot was taken: to the guest, no time has passed.
    Snapshot,
}

impl ClockFrom {
    fn is_host(&self) -> bool {
        *self == ClockFrom::Host
    }
}

/// `POST /v1/instances`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateInstanceRequest {
    /// The snapshot to restore (or, with a new `volume`, to create it from); empty only when
    /// re-attaching an existing volume.
    #[serde(default)]
    pub snapshot: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default = "one")]
    pub count: u32,
    #[serde(default)]
    pub clock_offset_ms: i64,
    /// `snapshot`: the guest's wall clock isn't stepped ([`features::INSTANCES_CLOCK_FROM`]);
    /// not with `clock_offset_ms` or a `volume`.
    #[serde(default, skip_serializing_if = "ClockFrom::is_host")]
    pub clock_from: ClockFrom,
    #[serde(default)]
    pub wait: WaitMode,
    #[serde(default = "thirty_s")]
    pub timeout_ms: u64,
    #[serde(default)]
    pub wait_capacity_ms: u64,
    /// Rebuild a stale snapshot from its recorded recipe and spawn from the result.
    #[serde(default, skip_serializing_if = "is_false")]
    pub rebuild_stale: bool,
    /// Kill running instances with the requested names once the new ones can be restored.
    #[serde(default, skip_serializing_if = "is_false")]
    pub replace: bool,
    /// Inject host entropy with the clock step and renew the JVM's random generators (off only for
    /// tests of what clones share).
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub inject_entropy: bool,
    /// Without a `name`: name each instance `<snapshot name>-<n>` (`srv-<n>` for an unnamed
    /// snapshot), `n` the lowest numbers no live instance of that base holds. Off by default, so
    /// API clients that name nothing get unnamed instances as before; the CLI turns it on.
    #[serde(default, skip_serializing_if = "is_false")]
    pub auto_name: bool,
    /// A persistent volume (`vol_…` id or name) mounted read-write as the server dir. An
    /// existing one is re-attached (restored from its hibernate snapshot, or cold-booted); a new
    /// valid name creates it from `snapshot`'s server image. Needs `count` 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<String>,
    /// With `volume`: the wake-on-join gateway's policy (default: on, 25 s hold, no allowlist).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake: Option<WakePolicy>,
    /// What the guest's metadata service serves each instance as `/v1/metadata` (any JSON of at
    /// most [`crate::mds::MAX_METADATA_BYTES`]; `{}` when absent), pushed before it is ready.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    /// Who the instances belong to ([`features::INSTANCES_OWNER`]): a client's own tag (a name's
    /// characters), so it finds its instances whatever snapshot they are on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

impl CreateInstanceRequest {
    /// A request for one instance of `snapshot` with every default.
    pub fn new(snapshot: impl Into<String>) -> Self {
        CreateInstanceRequest {
            snapshot: snapshot.into(),
            name: None,
            count: DEFAULT_SPAWN_COUNT,
            clock_offset_ms: 0,
            clock_from: ClockFrom::Host,
            wait: WaitMode::Ready,
            timeout_ms: DEFAULT_READY_TIMEOUT_MS,
            wait_capacity_ms: 0,
            rebuild_stale: false,
            replace: false,
            inject_entropy: true,
            auto_name: false,
            volume: None,
            wake: None,
            metadata: None,
            owner: None,
        }
    }
}

/// `POST /v1/instances/{id}/reset`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResetRequest {
    /// Start this one instead of the instance's own ([`features::INSTANCES_RESET_SNAPSHOT`]): an id, a unique
    /// prefix of one, or a name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
    #[serde(default = "thirty_s")]
    pub timeout_ms: u64,
    /// How long to wait for room, while the old instance runs on: `0` not at all, `None` for `timeout_ms`. Came
    /// with `snapshot`, under the same feature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_capacity_ms: Option<u64>,
}

impl Default for ResetRequest {
    fn default() -> Self {
        ResetRequest {
            snapshot: None,
            timeout_ms: DEFAULT_READY_TIMEOUT_MS,
            wait_capacity_ms: None,
        }
    }
}

/// `POST /v1/instances/{id}/checkpoint` (`propel-engine snap`): a mid-game snapshot of a running
/// instance without a volume. Its players are transferred and held, the VM is paused,
/// snapshotted and killed, and a successor restored from the new snapshot in the same slot (so
/// a later `reset` rolls back to the checkpoint); `spawn` more instances are restored from it too.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointRequest {
    /// The new snapshot's name (default: `<snapshot name>-snap-<n>`, the lowest free `n`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Forks: more instances restored from the new snapshot (at most [`MAX_SPAWN_COUNT`]).
    #[serde(default)]
    pub spawn: u32,
    /// Bounds each wait of its own: for capacity, for the players to leave, for the successor and
    /// for each fork to be ready. Not writing the memory out.
    #[serde(default = "thirty_s")]
    pub timeout_ms: u64,
    /// Run the guest's `prep` (a full GC, dropped caches) first, before any player is drained:
    /// it may shrink the disk tier (freed pages are zeroed), and adds 1–2 s to the request,
    /// never to the blink. Off by default.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prep: bool,
    /// Whether an instance carries on from the new snapshot in the old one's place (default:
    /// yes). `false` ends the instance with its snapshot: its players are disconnected, its slot
    /// is free.
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub restore_successor: bool,
}

impl Default for CheckpointRequest {
    fn default() -> Self {
        CheckpointRequest {
            name: None,
            spawn: 0,
            timeout_ms: DEFAULT_READY_TIMEOUT_MS,
            prep: false,
            restore_successor: true,
        }
    }
}

/// Where a checkpoint's time went (ms).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct CheckpointTimings {
    /// The capacity admission: the memory plan (a hot tier, the staging) and the forks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admit: Option<f64>,
    /// The staging file the dump goes to, allocated before anyone is drained.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<f64>,
    /// Draining → `/transfer` sent → every player gone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drain: Option<f64>,
    /// The guest's `prep` (GC + drop caches) when the request asked for it (`prep: true`), before
    /// the drain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prep: Option<f64>,
    /// Pause → snapshot written → VM killed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<f64>,
    /// The memory into the hot tier: copied into a new file, or the parent's file rewritten in
    /// place where it differs (`CheckpointResponse::memory`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hot: Option<f64>,
    /// The vmstate stored, the manifest committed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<f64>,
    /// The successor's restore → ready.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore: Option<f64>,
    /// What a held player waits: the drain's start → the successor ready.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blink: Option<f64>,
    /// The request → its answer (forks included).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<f64>,
}

/// The answer to a checkpoint: the new snapshot, the successor in the old instance's slot, and
/// the forks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckpointResponse<S = Snapshot> {
    pub snapshot: S,
    /// The successor; absent only when none was wanted (`restore_successor: false`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<Instance>,
    #[serde(default)]
    pub forks: Vec<Instance>,
    /// Why the forks failed (none were kept); the snapshot and the successor stand.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_error: Option<ErrorObject>,
    /// Players sent `minecraft:transfer`, who left for it, and held for the successor.
    pub transferred: u32,
    #[serde(default)]
    pub timings_ms: CheckpointTimings,
    /// How the memory was captured (absent from daemons before `instances.checkpoint_lean`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<CheckpointMemory>,
}

/// How a checkpoint captured the memory: the first of the daemon's plans that fit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointMemory {
    pub hot: CheckpointHot,
    pub staging: DumpStaging,
    /// Bytes written into the hot tier: the pages that differ from the parent's (`parent`), or
    /// every non-zero page (`fresh`).
    pub changed_bytes: u64,
}

/// Where a checkpoint's hot tier came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointHot {
    /// A new hot file beside the parent's (which stays hot).
    Fresh,
    /// The parent's hot file, handed over: the parent re-warms from its disk tier on its next
    /// restore.
    Parent,
}

/// Where a VM's memory was dumped before its snapshot was made (a snapshot's `stats.staging`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DumpStaging {
    Ram,
    /// The store's disk: no RAM for a second copy, but as slow as the disk.
    Disk,
}

/// `PUT /v1/instances/{id}/metadata`'s answer: the version the guest now serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetadataVersion {
    pub version: u64,
}

/// Default `timeout_ms` of a request for plugins: some do much as they are enabled, LuckPerms downloads
/// its libraries.
pub const DEFAULT_LOAD_PLUGINS_TIMEOUT_MS: u64 = 60_000;
/// The longest such `timeout_ms`.
pub const MAX_LOAD_PLUGINS_TIMEOUT_MS: u64 = 600_000;

fn sixty_s() -> u64 {
    DEFAULT_LOAD_PLUGINS_TIMEOUT_MS
}

/// `POST /v1/instances/{id}/plugins`: plugins for a server that runs already, their content uploaded
/// before (`POST /v1/blobs`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoadPluginsRequest {
    pub plugins: Vec<PluginJar>,
    /// What the plugins find in `plugins/` as they load, their configuration above all.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<PluginData>,
    /// How long the server may take with them, once it has the files: at least 1, at most
    /// [`MAX_LOAD_PLUGINS_TIMEOUT_MS`].
    #[serde(default = "sixty_s")]
    pub timeout_ms: u64,
}

/// A plugin to load.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginJar {
    /// `sha256:<hex>` or the bare hex.
    pub sha256: String,
    /// The plain file name it gets in `plugins/`, ending in `.jar`.
    pub file_name: String,
}

/// A file for a plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginData {
    /// `sha256:<hex>` or the bare hex.
    pub sha256: String,
    /// As in a recipe, but always in `plugins/`: `plugins/Foo/config.yml`.
    pub dest: String,
}

/// `POST /v1/instances/{id}/plugins` → 200: they run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadPluginsResponse {
    /// In the order they were enabled in.
    pub loaded: Vec<crate::plugins::LoadedPlugin>,
    /// What may be otherwise than after a start with them ([`crate::plugins::Loaded::problems`]).
    pub problems: Vec<String>,
    /// How long the server took, without the files' way into the guest.
    pub duration_ms: u64,
}

/// One line of `GET /v1/instances/{id}/logs` (NDJSON): the Paper log line at byte `offset`
/// (ANSI kept), and `next`, where the line after it starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogEvent {
    pub offset: u64,
    pub next: u64,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstanceState {
    Starting,
    Ready,
    Killing,
    Gone,
    Failed,
    Crashed,
    /// Volume-backed: flushing and snapshotting (`POST …/hibernate`).
    Hibernating,
    /// Volume-backed: no VM; a committed snapshot matches the volume's generation.
    Asleep,
    /// Volume-backed: restoring (or cold-booting) on `POST …/wake`.
    Waking,
    /// Volume-backed: no VM and no eligible snapshot; the next wake cold-boots the volume.
    Stopped,
}

impl InstanceState {
    pub fn as_str(self) -> &'static str {
        match self {
            InstanceState::Starting => "starting",
            InstanceState::Ready => "ready",
            InstanceState::Killing => "killing",
            InstanceState::Gone => "gone",
            InstanceState::Failed => "failed",
            InstanceState::Crashed => "crashed",
            InstanceState::Hibernating => "hibernating",
            InstanceState::Asleep => "asleep",
            InstanceState::Waking => "waking",
            InstanceState::Stopped => "stopped",
        }
    }

    /// Whether the instance has no VM and waits for a `wake` (`asleep`, `stopped`).
    pub fn is_sleeping(self) -> bool {
        matches!(self, InstanceState::Asleep | InstanceState::Stopped)
    }
}

impl std::fmt::Display for InstanceState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

crate::open_enum!(pub PortProto { Tcp => "tcp", Udp => "udp" });
crate::open_enum!(pub PortRole { Game => "game" });

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstancePort {
    pub guest: u16,
    pub proto: PortProto,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<PortRole>,
    /// `127.0.0.1:<port>` via the daemon's forwarder (TCP only in v0.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// `10.201.<n>.2:<port>`; Linux only, omitted on macOS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClockInfo {
    /// The guest's wall clock minus the host's.
    pub offset_ms: i64,
    /// `snapshot` when the guest went on from the snapshot's own time.
    #[serde(default, skip_serializing_if = "ClockFrom::is_host")]
    pub from: ClockFrom,
    pub target_ns: i64,
    pub guest_wall_delta_ms: i64,
    pub steps: u32,
    pub rng_injected: u32,
    /// How far the guest's wall clock was off after the first step (what decided the second).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_delta_ms: Option<f64>,
    /// The guest's first post-restore `getrandom` sample (`ur0`), before any injection: equal
    /// across clones when nothing reseeded the guest's CRNG.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ur0: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Timings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vmm_spawn: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<f64>,
    /// The JVM's random generators renewed, after the clock step and while `slp` runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renew: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slp: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_to_ready: Option<f64>,
    /// `PUT /snapshot/load` sent → a good SLP, with `renew` and the metadata push done: the
    /// warm-restore acceptance metric.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load_to_slp: Option<f64>,
    /// Slot, forwarder, hugepage admission and cgroup before the fork, the wait for them included.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admit: Option<f64>,
    /// Waiting for room or for a turn, before the admission that succeeded began: no work of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued: Option<f64>,
    /// A zero-kick `reset`'s response: the old instance's slot draining → `/transfer` sent →
    /// its players gone (their clients disconnected or cut at the drain timeout).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drain: Option<f64>,
    /// `hibernate`: the guest's `flush` (plugin save + `sync`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flush: Option<f64>,
    /// `hibernate`: the guest's `prep` (GC + drop caches) while the instance is still `ready`, and the
    /// caches dropped once more after the flush.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prep: Option<f64>,
    /// `hibernate`: pause → snapshot written → VM killed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<f64>,
    /// `hibernate`: guest memory → `propel.chunks/v1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compress: Option<f64>,
    /// `hibernate`: manifest, then `volume.json`, then the instance record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<f64>,
    /// `hibernate`: the request → `asleep`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hibernate: Option<f64>,
}

/// The native UFFD handler's counters for one instance (spec §6.3).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct UffdStats {
    /// Page-fault events served.
    pub demand_faults: u64,
    /// `UFFDIO_COPY` bytes.
    pub bytes_copied: u64,
    /// 64 KiB blocks served by `UFFDIO_ZEROPAGE`: all-zero in the snapshot, and in no chunk that was
    /// to become a huge page (one is copied whole).
    pub zero_blocks: u64,
    /// 2 MiB chunks served as one huge page.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub huge_chunks: u64,
    /// Those that were to be and stayed on 4 KiB pages: no huge page was free.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub small_chunks: u64,
    /// Faults whose block was already (partly) present.
    pub eexist: u64,
    /// Faults deferred because the kernel answered `EAGAIN`.
    pub eagain: u64,
    /// `UFFD_EVENT_REMOVE` events (none without a balloon device).
    pub removes: u64,
    /// Event read → served, in microseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault_us_p50: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault_us_p99: Option<f64>,
    /// Served from the local disk tier (`propel.chunks/v1` read in place): its paging counters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk: Option<ChunkStats>,
    /// Served from a remote tier (`RemoteChunks`, Range GETs on the object store): the same
    /// counters, so a local and a remote wake compare on one host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<ChunkStats>,
}

/// What a chunked memory source (`uffd.disk`, `uffd.remote`) did for one instance.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ChunkStats {
    /// Compressed bytes read before the first player joined (the forwarder's `JOINED_AFTER`
    /// signal); `None` until one has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_before_login: Option<u64>,
    /// Compressed bytes read so far.
    pub bytes_total: u64,
    /// Chunk reads (Range GETs for a remote tier), retries included.
    pub requests: u64,
    /// Reads repeated after a failed one.
    pub retries: u64,
    /// Reads that failed: a transport error, a timeout or a frame that failed its sha256.
    pub chunk_failures: u64,
    /// Chunk loads (fetch, verify, decompress) that took over 100 ms, also those no fault waited for.
    pub stalls_over_100ms: u64,
    /// How long a chunk load took, in milliseconds, whether a fault waited for it or not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault_wait_ms_p50: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault_wait_ms_p99: Option<f64>,
    #[serde(default)]
    pub prefetch: PrefetchStats,
}

/// Chunks loaded before the server asked for them: those it asked for on its last wake, or on a first
/// one those after each it asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PrefetchStats {
    pub chunks: u64,
    /// Prefetched chunks a fault later read.
    pub useful: u64,
    /// Prefetched chunks evicted unread.
    pub wasted: u64,
}

/// Players who were on a server when it was reset (or checkpointed), and weren't transferred to the one after it:
/// their connections were closed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CutOff {
    pub players: u32,
    /// For whoever reset it.
    pub why: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Instance {
    pub id: String,
    pub name: Option<String>,
    pub snapshot: String,
    /// The snapshot's name, when it has one (so a listing needs no second request).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_name: Option<String>,
    /// In a spawn's response: why that isn't the newest snapshot of the name it asked for, if that one lost its
    /// memory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub older_snapshot_reason: Option<String>,
    /// The spawn's `owner`. A reset's and a checkpoint's successor keep it, a checkpoint's forks
    /// don't have it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    pub state: InstanceState,
    pub slot: Option<u32>,
    /// What runs it (absent from a daemon before v0.2: Firecracker).
    #[serde(default)]
    pub backend: BackendId,
    pub memory_backing: MemoryBacking,
    /// Why that isn't the daemon's (`Health.memory_backing.mode`): the 2 MiB pool couldn't grow for it, for
    /// its snapshot, or for the server whose place it took. Absent when it is, and for one that is on `uffd-4k`
    /// by design: a volume-backed instance, whose wakes have a way of their own, and one whose memory is paged
    /// in from an object store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_backing_reason: Option<String>,
    pub ports: Vec<InstancePort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock: Option<ClockInfo>,
    #[serde(default)]
    pub timings_ms: Timings,
    pub pid: Option<u32>,
    pub created_at: String,
    /// Present on `failed` / `crashed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorObject>,
    /// The Paper log offset at the snapshot point: every line from here was logged after the
    /// restore (`logs --from`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_offset: Option<u64>,
    /// Present with the `uffd-4k` backing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uffd: Option<UffdStats>,
    /// A zero-kick `reset`'s response: the players the old instance's console sent
    /// `minecraft:transfer` back to this address, and who left for it; their reconnects were held while it
    /// was killed and spliced into this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transferred: Option<u32>,
    /// A `reset`'s response, and the successor in a checkpoint's: the players it cut off instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cut_off: Option<CutOff>,
    /// The persistent volume (`vol_…`) mounted as the server dir; absent for a sandbox.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<String>,
    /// The volume's name, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_name: Option<String>,
    /// Volume-backed: why its VM booted the world on the volume rather than restore the server's saved
    /// memory. Absent when that was restored, on the volume's first start, and without a VM.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cold_boot_reason: Option<String>,
    /// Volume-backed: the wake-on-join gateway (its policy, its counters, and the address it
    /// answers on while the instance has no VM).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake: Option<InstanceWake>,
}

/// `POST /v1/instances/{id}/exec`: a console line (`line`, optional `expect`) or, with
/// `shell: true`, a debug guest command (`argv`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub shell: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argv: Option<Vec<String>>,
}

/// The validated form of an [`ExecRequest`], with spec defaults applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecKind {
    Console {
        line: String,
        expect: Option<String>,
        idle_ms: u64,
        timeout_ms: u64,
    },
    Shell {
        argv: Vec<String>,
        timeout_ms: u64,
    },
}

pub const DEFAULT_EXEC_IDLE_MS: u64 = 250;
/// How long a console line without `expect` waits for its first log line, when `idle_ms` is
/// shorter: a server just restored can take longer than that to answer.
pub const EXEC_FIRST_LINE_MS: u64 = 2_000;
pub const DEFAULT_EXEC_TIMEOUT_MS: u64 = 10_000;

impl ExecRequest {
    pub fn kind(&self) -> Result<ExecKind, String> {
        let timeout_ms = self.timeout_ms.unwrap_or(DEFAULT_EXEC_TIMEOUT_MS);
        match (self.shell, &self.line, &self.argv) {
            (false, Some(line), None) => {
                // The console splits lines on `\r` as well as `\n`; any control character could
                // smuggle a second command.
                if line.chars().any(char::is_control) {
                    return Err("line must be a single console line without control characters".into());
                }
                Ok(ExecKind::Console {
                    line: line.clone(),
                    expect: self.expect.clone(),
                    idle_ms: self.idle_ms.unwrap_or(DEFAULT_EXEC_IDLE_MS),
                    timeout_ms,
                })
            }
            (true, None, Some(argv)) if !argv.is_empty() => {
                if self.expect.is_some() || self.idle_ms.is_some() {
                    return Err("expect/idle_ms apply to console lines, not shell commands".into());
                }
                Ok(ExecKind::Shell {
                    argv: argv.clone(),
                    timeout_ms,
                })
            }
            (true, None, _) => Err("shell exec needs a non-empty argv".into()),
            _ => Err("send either {\"line\":…} or {\"shell\":true,\"argv\":[…]}".into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecResponse {
    pub matched: bool,
    pub lines: Vec<String>,
    pub offset_from: u64,
    pub offset_to: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellExecResponse {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

/// `DELETE /v1/instances/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteInstanceResponse {
    pub id: String,
    pub state: InstanceState,
}

/// What `hibernate` does with connected players.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HibernatePlayers {
    /// Refuse (`in_use`) while anyone is connected.
    #[default]
    Refuse,
    /// `kick @a`, then wait for their sessions to end.
    Kick,
}

/// Default `timeout_ms` of `hibernate`.
pub const DEFAULT_HIBERNATE_TIMEOUT_MS: u64 = 120_000;

fn two_min() -> u64 {
    DEFAULT_HIBERNATE_TIMEOUT_MS
}

/// `POST /v1/instances/{id}/hibernate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HibernateRequest {
    #[serde(default)]
    pub players: HibernatePlayers,
    #[serde(default = "two_min")]
    pub timeout_ms: u64,
    /// Push the committed snapshot to the daemon's object store in the background (the local
    /// disk tier stays authoritative; a failed upload is retried, never undoing the hibernate).
    #[serde(default, skip_serializing_if = "is_false")]
    pub push: bool,
}

impl Default for HibernateRequest {
    fn default() -> Self {
        HibernateRequest {
            players: HibernatePlayers::Refuse,
            timeout_ms: DEFAULT_HIBERNATE_TIMEOUT_MS,
            push: false,
        }
    }
}

/// A `hibernate` step, in order (NDJSON `progress` events).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HibernatePhase {
    Prep,
    /// Only when players are kicked.
    Drain,
    Flush,
    Pause,
    Snapshot,
    Compress,
    Commit,
    /// The background upload to the object store was queued (`push`).
    Push,
}

impl HibernatePhase {
    pub const ALL: [HibernatePhase; 8] = [
        HibernatePhase::Prep,
        HibernatePhase::Drain,
        HibernatePhase::Flush,
        HibernatePhase::Pause,
        HibernatePhase::Snapshot,
        HibernatePhase::Compress,
        HibernatePhase::Commit,
        HibernatePhase::Push,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            HibernatePhase::Prep => "prep",
            HibernatePhase::Drain => "drain",
            HibernatePhase::Flush => "flush",
            HibernatePhase::Pause => "pause",
            HibernatePhase::Snapshot => "snapshot",
            HibernatePhase::Compress => "compress",
            HibernatePhase::Commit => "commit",
            HibernatePhase::Push => "push",
        }
    }
}

/// One NDJSON line of `POST …/hibernate` with `Accept: application/x-ndjson`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum HibernateEvent {
    Progress {
        phase: HibernatePhase,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        msg: Option<String>,
    },
    Result {
        instance: Box<Instance>,
    },
    Error {
        error: ErrorObject,
    },
}

/// `POST /v1/instances/{id}/wake`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WakeRequest {
    #[serde(default = "thirty_s")]
    pub timeout_ms: u64,
    /// The guest clock's offset from the host's once awake (as `spawn`'s): a sleeping world
    /// wakes at `now + offset`. Unset keeps the instance's offset (its clock never steps back).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock_offset_ms: Option<i64>,
}

impl Default for WakeRequest {
    fn default() -> Self {
        WakeRequest {
            timeout_ms: DEFAULT_READY_TIMEOUT_MS,
            clock_offset_ms: None,
        }
    }
}

/// Default `hold_ms`: under the vanilla client's ~30 s login timeout, above a worst-case restore.
pub const DEFAULT_WAKE_HOLD_MS: u64 = 25_000;
/// `hold_ms` bounds: the vanilla client's read timeout is 30 s, so a longer hold would show it
/// "Timed out" instead of `cold_boot_message`.
pub const MIN_WAKE_HOLD_MS: u64 = 1_000;
pub const MAX_WAKE_HOLD_MS: u64 = 29_000;
/// The most names a `known_players` allowlist holds.
pub const MAX_KNOWN_PLAYERS: usize = 10_000;
/// The longest `starting_motd` or `cold_boot_message` (characters).
pub const MAX_WAKE_TEXT: usize = 256;
/// The MOTD prefix status pings get while a wake runs.
pub const DEFAULT_STARTING_MOTD: &str = "Starting… ";
/// What a held login is told when its hold ran out before the server was up (a cold boot).
pub const DEFAULT_COLD_BOOT_MESSAGE: &str = "Server is starting up — please reconnect in a moment.";
/// What a login whose name isn't on `known_players` is told (it wakes nothing).
pub const NOT_KNOWN_MESSAGE: &str = "You are not whitelisted on this server.";

fn hold_ms() -> u64 {
    DEFAULT_WAKE_HOLD_MS
}

/// A volume-backed instance's wake-on-join gateway (`spawn`'s `wake`, `PUT …/wake`). While the
/// instance is asleep (or stopped) its slot stays bound: status pings are answered from the
/// server's own last status (0 players) without waking it, and the first login (whose name is on
/// `known_players`, when set) wakes it once; every login meanwhile is held for up to `hold_ms`,
/// then replayed into the woken server untouched (`online-mode` encryption stays end to end).
/// A login still held at `hold_ms` (a cold boot) gets `cold_boot_message` instead of a timeout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WakePolicy {
    #[serde(default = "yes")]
    pub on_join: bool,
    #[serde(default = "hold_ms")]
    pub hold_ms: u64,
    /// Only these names wake it (case-insensitive); unset, any login does. Login Start's name is
    /// unauthenticated: this stops scanners and bots, not impersonation (`online-mode` and the
    /// server's whitelist still decide who plays).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_players: Option<Vec<String>>,
    /// The MOTD prefix while waking (default [`DEFAULT_STARTING_MOTD`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub starting_motd: Option<String>,
    /// What a login held past `hold_ms` is told (default [`DEFAULT_COLD_BOOT_MESSAGE`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cold_boot_message: Option<String>,
}

impl Default for WakePolicy {
    fn default() -> Self {
        WakePolicy {
            on_join: true,
            hold_ms: DEFAULT_WAKE_HOLD_MS,
            known_players: None,
            starting_motd: None,
            cold_boot_message: None,
        }
    }
}

impl WakePolicy {
    /// What is wrong with it, if anything: `hold_ms` out of bounds, a name that isn't a player
    /// name, too many names, an overlong text.
    pub fn problem(&self) -> Option<String> {
        if !(MIN_WAKE_HOLD_MS..=MAX_WAKE_HOLD_MS).contains(&self.hold_ms) {
            return Some(format!(
                "wake.hold_ms {} must be in {MIN_WAKE_HOLD_MS}..={MAX_WAKE_HOLD_MS}",
                self.hold_ms
            ));
        }
        if let Some(names) = &self.known_players {
            if names.len() > MAX_KNOWN_PLAYERS {
                return Some(format!(
                    "wake.known_players has {} names (at most {MAX_KNOWN_PLAYERS})",
                    names.len()
                ));
            }
            if let Some(bad) = names.iter().find(|n| !crate::control::is_player_name(n)) {
                return Some(format!(
                    "wake.known_players: {bad:?} is not a player name (1–16 of A–Z a–z 0–9 _)"
                ));
            }
        }
        for (what, text) in [
            ("starting_motd", &self.starting_motd),
            ("cold_boot_message", &self.cold_boot_message),
        ] {
            if let Some(t) = text
                && (t.chars().count() > MAX_WAKE_TEXT || t.chars().any(char::is_control))
            {
                return Some(format!(
                    "wake.{what} must be at most {MAX_WAKE_TEXT} characters, without control characters"
                ));
            }
        }
        None
    }

    /// Whether a login as `name` may wake the instance.
    pub fn admits(&self, name: &str) -> bool {
        self.known_players
            .as_ref()
            .is_none_or(|k| k.iter().any(|n| n.eq_ignore_ascii_case(name)))
    }

    pub fn starting_motd(&self) -> &str {
        self.starting_motd.as_deref().unwrap_or(DEFAULT_STARTING_MOTD)
    }

    pub fn cold_boot_message(&self) -> &str {
        self.cold_boot_message
            .as_deref()
            .unwrap_or(DEFAULT_COLD_BOOT_MESSAGE)
    }
}

/// A stored or returned [`WakePolicy`] (an instance record, `GET /v1/instances`): a field a later
/// version adds is ignored, so a downgraded daemon keeps its asleep instances and an older client
/// still lists them.
fn lenient_policy<'de, D: serde::Deserializer<'de>>(d: D) -> Result<WakePolicy, D::Error> {
    #[derive(Deserialize)]
    struct Lenient {
        #[serde(default = "yes")]
        on_join: bool,
        #[serde(default = "hold_ms")]
        hold_ms: u64,
        #[serde(default)]
        known_players: Option<Vec<String>>,
        #[serde(default)]
        starting_motd: Option<String>,
        #[serde(default)]
        cold_boot_message: Option<String>,
    }
    let l = Lenient::deserialize(d)?;
    // Every field named: a new one fails to compile here until it is read leniently too.
    Ok(WakePolicy {
        on_join: l.on_join,
        hold_ms: l.hold_ms,
        known_players: l.known_players,
        starting_motd: l.starting_motd,
        cold_boot_message: l.cold_boot_message,
    })
}

/// The wake-on-join gateway's counters since the daemon started.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct WakeStats {
    /// Wakes a login started.
    pub count: u64,
    /// The last of them: the login → the server live (ms).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_ms: Option<f64>,
    /// Logins that joined a wake already running instead of starting one.
    pub coalesced: u64,
    /// The most logins held at once.
    pub held_max: u32,
}

/// A volume-backed instance's wake-on-join side (`Instance.wake`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct InstanceWake {
    /// Read leniently ([`lenient_policy`]): only request bodies are strict.
    #[serde(deserialize_with = "lenient_policy")]
    pub policy: WakePolicy,
    #[serde(default)]
    pub stats: WakeStats,
    /// The address the gateway answers on while the instance has no VM (`127.0.0.1:<port>`);
    /// absent while it runs, with `on_join` off, or past `--max-asleep`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway: Option<String>,
}

// ---- volumes -------------------------------------------------------------------------------

/// Default `size_mib` of a new volume.
pub const DEFAULT_VOLUME_MIB: u64 = 8192;

/// The single writer holding a volume: the instance whose VM has it mounted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeLease {
    pub instance: String,
    pub since: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClonedFrom {
    pub snapshot: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeServer {
    #[serde(rename = "type")]
    pub kind: String,
    pub version: String,
}

/// A persistent world disk (`GET /v1/volumes/{id}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Volume {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Advanced (and committed) before every VM that writes the volume is forked: a hibernate
    /// snapshot restores only onto the generation it recorded.
    pub generation: u64,
    pub lease: Option<VolumeLease>,
    /// The hibernate snapshot of the last clean sleep (a hint: the generation decides).
    pub committed_snapshot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloned_from: Option<ClonedFrom>,
    /// The disk's apparent size.
    pub bytes: u64,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<VolumeServer>,
    /// The instance the volume is attached to (live, asleep or stopped), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
}

/// `POST /v1/volumes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateVolumeRequest {
    pub from_snapshot: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_mib: Option<u64>,
}

/// `DELETE /v1/volumes/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteVolumeResponse {
    pub id: String,
    /// Instances `force` killed or forgot first.
    #[serde(default)]
    pub instances_removed: Vec<String>,
}

// ---- network groups (docs/api-v1.md#network-groups) ----------------------------------------

/// A member's part in a network group: a proxy opens connections, a backend takes them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkRole {
    Proxy,
    Backend,
}

/// One member of `POST /v1/networks`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkMemberSpec {
    /// An instance id, id prefix or name: a running instance.
    pub instance: String,
    pub role: NetworkRole,
    /// A backend's service name (`lobby`): its stable address in the proxies' netns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
}

/// `POST /v1/networks`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateNetworkRequest {
    pub name: String,
    pub members: Vec<NetworkMemberSpec>,
}

/// A member as the daemon holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkMember {
    /// The instance id (a reset's or checkpoint's successor takes it over).
    pub instance: String,
    pub role: NetworkRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    /// A backend's service address, `172.16.1.<k>:25565`, as its proxies reach it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// The slot the member's VM runs in now; `None` while it has none (killed, asleep, starting):
    /// its links are down meanwhile.
    pub slot: Option<u32>,
}

/// `GET /v1/networks/{id}`: a one-way network group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Network {
    pub id: String,
    pub name: String,
    pub members: Vec<NetworkMember>,
    pub created_at: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;
    use serde_json::json;

    fn rt<T: Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug>(wire: Value) -> T {
        let v: T = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(&v).unwrap(), wire);
        v
    }

    #[test]
    fn instance_matches_spec_example() {
        let i: Instance = rt(json!({
            "id": "ins_01JF7R", "name": null, "snapshot": "snp_01JF7Q", "state": "ready", "slot": 2,
            "backend": "firecracker", "memory_backing": "hugetlb-2m",
            "ports": [
                {"guest": 25565, "proto": "tcp", "role": "game", "host": "127.0.0.1:25640", "direct": "10.201.2.2:25565"},
                {"guest": 8123, "proto": "tcp", "host": "127.0.0.1:25641", "direct": "10.201.2.2:8123"}
            ],
            "clock": {"offset_ms": 0, "target_ns": 1765288931000000000_i64, "guest_wall_delta_ms": -3, "steps": 1, "rng_injected": 32},
            "timings_ms": {"vmm_spawn": 6.8, "load": 8.1, "step": 11.4, "slp": 57.9, "api_to_ready": 79.6},
            "pid": 41213, "created_at": "2026-12-09T14:05:44.120Z"
        }));
        assert_eq!(i.state, InstanceState::Ready);
        assert_eq!(i.ports[0].role, Some(PortRole::Game));
        assert_eq!(i.timings_ms.api_to_ready, Some(79.6));
    }

    #[test]
    fn failed_instance_carries_its_error() {
        let i: Instance = rt(json!({
            "id": "ins_x", "name": "a", "snapshot": "snp_y", "state": "failed", "slot": null,
            "backend": "firecracker", "memory_backing": "uffd-4k", "ports": [], "timings_ms": {}, "pid": null,
            "created_at": "2026-12-09T14:05:44Z",
            "error": {"code": "infra_kvm_entry_failed", "message": "KVM_EXIT_FAIL_ENTRY", "retryable": true}
        }));
        assert_eq!(i.error.unwrap().code, ErrorCode::InfraKvmEntryFailed);
    }

    #[test]
    fn a_uffd_instance_carries_its_handler_stats_and_log_offset() {
        let i: Instance = rt(json!({
            "id": "ins_u", "name": null, "snapshot": "snp_y", "state": "ready", "slot": 0,
            "backend": "firecracker", "memory_backing": "uffd-4k", "ports": [], "pid": 7, "created_at": "2026-12-09T14:05:44Z",
            "clock": {"offset_ms": 86400000, "target_ns": 1, "guest_wall_delta_ms": 0, "steps": 2,
                      "rng_injected": 0, "first_delta_ms": 412.5, "ur0": "00ff"},
            "timings_ms": {"load": 3.0, "load_to_slp": 120.5, "admit": 4.25, "queued": 1.5, "drain": 61.4},
            "log_offset": 51234, "transferred": 2,
            "uffd": {"demand_faults": 9, "bytes_copied": 589824, "zero_blocks": 2, "eexist": 1,
                     "eagain": 0, "removes": 0, "fault_us_p50": 21.0, "fault_us_p99": 80.5}
        }));
        assert_eq!(i.uffd.as_ref().unwrap().demand_faults, 9);
        assert_eq!(i.timings_ms.load_to_slp, Some(120.5));
        assert_eq!(i.timings_ms.queued, Some(1.5));
        assert_eq!(i.clock.unwrap().first_delta_ms, Some(412.5));
        assert_eq!((i.transferred, i.timings_ms.drain), (Some(2), Some(61.4)));
        // Every new field is optional: an older daemon's instance still parses.
        let _: UffdStats = rt(json!({"demand_faults": 0, "bytes_copied": 0, "zero_blocks": 0,
                                     "eexist": 0, "eagain": 0, "removes": 0}));
    }

    #[test]
    fn a_chunked_restore_carries_its_paging_counters() {
        let u: UffdStats = rt(
            json!({"demand_faults": 3, "bytes_copied": 196608, "zero_blocks": 0,
            "huge_chunks": 2, "small_chunks": 1, "eexist": 0, "eagain": 0, "removes": 0,
            "remote": {"bytes_before_login": 1048576, "bytes_total": 2097152, "requests": 4,
                       "retries": 1, "chunk_failures": 1, "stalls_over_100ms": 0,
                       "fault_wait_ms_p50": 2.5, "fault_wait_ms_p99": 9.0,
                       "prefetch": {"chunks": 0, "useful": 0, "wasted": 0}}}),
        );
        let r = u.remote.unwrap();
        assert_eq!(
            (r.bytes_before_login, r.requests, r.retries),
            (Some(1048576), 4, 1)
        );
        assert_eq!(u.disk, None);
        // Before any login there is no cut, and `prefetch` defaults when absent.
        let d: ChunkStats = serde_json::from_value(json!({"bytes_total": 0, "requests": 0,
            "retries": 0, "chunk_failures": 0, "stalls_over_100ms": 0}))
        .unwrap();
        assert_eq!(d, ChunkStats::default());
        let v = serde_json::to_value(&d).unwrap();
        assert!(v.get("bytes_before_login").is_none() && v.get("fault_wait_ms_p50").is_none());
        let _: UffdStats = rt(json!({"demand_faults": 0, "bytes_copied": 0, "zero_blocks": 0,
            "eexist": 0, "eagain": 0, "removes": 0, "disk": serde_json::to_value(&d).unwrap()}));
    }

    #[test]
    fn push_pull_and_remote_prune_are_strict_and_quiet_by_default() {
        let p: PushRequest = serde_json::from_value(json!({})).unwrap();
        assert_eq!(p, PushRequest::default());
        assert_eq!(serde_json::to_value(&p).unwrap(), json!({}));
        let _: PushRequest = rt(json!({"drop_local": true}));
        assert!(serde_json::from_value::<PushRequest>(json!({"drop": true})).is_err());

        let l: PullRequest = rt(json!({"remote": "snp_1"}));
        assert!(!l.chunks);
        let _: PullRequest = rt(json!({"remote": "https://cdn.example.com/s/fp/snp_1", "chunks": true}));
        assert!(serde_json::from_value::<PullRequest>(json!({"remote": "x", "url": "y"})).is_err());

        let g: RemotePruneResponse = rt(json!({"dry_run": true,
            "removed": [{"id": "snp_1", "key": "fp/snp_1", "reason": "expired", "bytes": 10}],
            "kept": [{"id": "snp_2", "key": "fp/snp_2", "reason": "leased", "bytes": 5,
                      "detail": "host-a until 2026-12-12T10:00:00Z"}],
            "freed_bytes": 10}));
        assert_eq!(
            g.kept[0].detail.as_deref(),
            Some("host-a until 2026-12-12T10:00:00Z")
        );
        assert_eq!(
            serde_json::from_value::<RemotePruneResponse>(json!({})).unwrap(),
            RemotePruneResponse::default()
        );

        let p: PruneRequest = rt(json!({"dry_run": false, "verify": false, "remote": true}));
        assert!(p.remote);
        assert!(
            !serde_json::to_string(&PruneRequest::default())
                .unwrap()
                .contains("remote")
        );
    }

    #[test]
    fn health_reports_its_object_store_without_credentials() {
        let i: RemoteInfo = rt(json!({"store": "https://s3.example.com/bkt", "prefix": "propel",
            "signed": true, "host_id": "h-0123456789abcdef", "pushes_pending": 1, "leases": 2}));
        assert_eq!((i.pushes_pending, i.leases), (1, 2));
        let o: RemoteInfo = serde_json::from_value(json!({"store": "s", "prefix": "",
            "signed": false, "host_id": "h"}))
        .unwrap();
        assert_eq!((o.pushes_pending, o.leases), (0, 0));
    }

    #[test]
    fn health_matches_spec_example() {
        let h: Health = rt(
            json!({"status":"ok","version":"0.1.0","build_id":"a1b2c3d","api":1,"backend":"firecracker",
            "host":{"arch":"x86_64","env":"hyperv-nested","kernel":"7.0.0-1020-azure","cpu":"AMD EPYC 9V74","kvm":true},
            "memory_backing":{"mode":"hugetlb-2m","reason":"hugetlbfs available; pool grown to 3136 pages"},
            "hugepages":{"policy":"dynamic","total":3136,"free":1088,"reserved":2048,"baseline":0},
            "slots":{"total":8,"used":1},"instances":1,"prepares_in_flight":0,
            "assets":{"provider":"local-build","assets_hash":"sha256:00","firecracker":"1.18.0"}}),
        );
        assert_eq!(h.memory_backing.mode, MemoryBacking::Hugetlb2m);
        let _: Health = rt(
            json!({"status":"degraded","version":"0.1.0","build_id":"x","api":1,"backend":"firecracker",
            "host":{"arch":"aarch64","env":"apple-vz-nested","kernel":"6.8","cpu":"Apple M3","kvm":true},
            "memory_backing":{"mode":"file-4k","reason":"explicit"},
            "hugepages":{"policy":"static","total":0,"free":0,"reserved":0,"baseline":0},
            "slots":{"total":8,"used":0},"instances":0,"prepares_in_flight":0,
            "assets":{"provider":"local-build","assets_hash":"sha256:00","firecracker":"1.18.0"}}),
        );
    }

    #[test]
    fn features_are_sorted_per_backend_and_optional_on_the_wire() {
        let fc = features::for_backend(BackendId::Firecracker);
        assert_eq!(
            fc,
            [
                "blobs",
                "guest.renew_entropy",
                "instances.checkpoint",
                "instances.checkpoint_lean",
                "instances.clock_from",
                "instances.clock_offset",
                "instances.metadata",
                "instances.owner",
                "instances.plugins",
                "instances.reset_snapshot",
                "networks",
                "plugins.resolve",
                "snapshots.cool",
                "snapshots.fail_on_log",
                "snapshots.layers",
                "snapshots.prune_grace",
                "snapshots.remote",
                "snapshots.wait_capacity",
                "volumes"
            ]
        );
        assert_eq!(
            features::for_backend(BackendId::Gvisor),
            [
                "blobs",
                "guest.renew_entropy",
                "instances.metadata",
                "instances.owner",
                "instances.reset_snapshot",
                "networks",
                "plugins.resolve",
                "snapshots.cool",
                "snapshots.fail_on_log",
                "snapshots.prune_grace",
                "snapshots.wait_capacity"
            ]
        );
        assert_eq!(
            features::for_backend(BackendId::Hvf),
            [
                "blobs",
                "guest.renew_entropy",
                "instances.checkpoint",
                "instances.clock_from",
                "instances.clock_offset",
                "instances.metadata",
                "instances.owner",
                "instances.plugins",
                "instances.reset_snapshot",
                "networks",
                "plugins.resolve",
                "snapshots.cool",
                "snapshots.fail_on_log",
                "snapshots.layers",
                "snapshots.prune_grace",
                "snapshots.wait_capacity",
                "volumes"
            ]
        );
        for f in features::for_backend(BackendId::Firecracker) {
            assert!(
                f.bytes()
                    .all(|b| b.is_ascii_lowercase() || b == b'.' || b == b'_'),
                "{f}"
            );
        }
        let base = json!({"status":"ok","version":"0.2.0","build_id":"x","api":1,"backend":"gvisor",
            "host":{"arch":"x86_64","env":"kvm-nested","kernel":"k","cpu":"c","kvm":false},
            "memory_backing":{"mode":"file-4k","reason":"r"},
            "hugepages":{"policy":"dynamic","total":0,"free":0,"reserved":0,"baseline":0},
            "slots":{"total":8,"used":0},"instances":0,"prepares_in_flight":0,
            "assets":{"provider":"local-build","assets_hash":"sha256:00","gvisor":"release-20250101.0"}});
        // An older daemon sends none: read as empty, and empty is never sent.
        let old: Health = rt(base.clone());
        assert!(old.features.is_empty());
        let mut with = base;
        with["features"] = json!(features::for_backend(BackendId::Gvisor));
        let h: Health = rt(with);
        assert_eq!(h.features, features::for_backend(BackendId::Gvisor));
    }

    #[test]
    fn busy_is_the_daemons_own_answer_else_the_counts() {
        let base = json!({"status":"ok","version":"0.2.0","build_id":"x","api":1,
            "backend":"firecracker",
            "host":{"arch":"x86_64","env":"kvm-nested","kernel":"k","cpu":"c","kvm":true},
            "memory_backing":{"mode":"hugetlb-2m","reason":"r"},
            "hugepages":{"policy":"dynamic","total":0,"free":0,"reserved":0,"baseline":0},
            "slots":{"total":8,"used":0},"instances":0,"prepares_in_flight":0,
            "assets":{"provider":"p","assets_hash":"sha256:00","firecracker":"1"}});
        // An older daemon: the counts decide.
        let mut h: Health = rt(base.clone());
        assert_eq!(h.busy, None);
        assert!(!h.is_busy());
        for f in ["instances", "prepares_in_flight"] {
            let mut b = base.clone();
            b[f] = json!(1);
            assert!(serde_json::from_value::<Health>(b).unwrap().is_busy(), "{f}");
        }
        h.disk_tiers_pending = Some(1);
        assert!(h.is_busy(), "a background job");
        // The daemon's own answer wins either way (a network group holds it up with no count).
        let mut b = base;
        b["busy"] = json!(true);
        let h: Health = rt(b.clone());
        assert!(h.busy == Some(true) && h.is_busy());
        b["busy"] = json!(false);
        b["instances"] = json!(2);
        assert!(!serde_json::from_value::<Health>(b).unwrap().is_busy());
    }

    #[test]
    fn version_info_round_trips_with_stub_guest_init() {
        let v: VersionInfo = rt(json!({"version":"0.1.0","build_id":"abc","agent_sha256":"00",
            "guest_init_sha256":null,"api":1}));
        assert_eq!(v.guest_init_sha256, None);
    }

    #[test]
    fn create_instance_applies_spec_defaults_and_is_strict() {
        let r: CreateInstanceRequest = serde_json::from_value(json!({"snapshot":"lp-demo"})).unwrap();
        assert_eq!(r, CreateInstanceRequest::new("lp-demo"));
        assert_eq!((r.count, r.timeout_ms, r.inject_entropy), (1, 30_000, true));
        let _: CreateInstanceRequest = rt(
            json!({"snapshot":"s","count":2,"clock_offset_ms":0,"wait":"ready",
            "timeout_ms":30000,"wait_capacity_ms":0,"rebuild_stale":true,"replace":true,"inject_entropy":false,
            "auto_name":true}),
        );
        // `auto_name` is off unless asked for, and never sent when off.
        assert!(!r.auto_name);
        assert!(!serde_json::to_string(&r).unwrap().contains("auto_name"));
        // Nor is `clock_from` while it is the host's: an older daemon doesn't know it.
        assert!(!serde_json::to_string(&r).unwrap().contains("clock_from"));
        let keep: CreateInstanceRequest = rt(json!({"snapshot":"s","count":1,"clock_offset_ms":0,
            "clock_from":"snapshot","wait":"ready","timeout_ms":1,"wait_capacity_ms":0}));
        assert_eq!(keep.clock_from, ClockFrom::Snapshot);
        let reset: ResetRequest = serde_json::from_value(json!({})).unwrap();
        assert_eq!(reset, ResetRequest::default());
        // An older daemon, which doesn't know the other fields, takes a plain reset.
        assert_eq!(serde_json::to_value(&reset).unwrap(), json!({"timeout_ms":30000}));
        let into: ResetRequest = rt(json!({"snapshot":"s","timeout_ms":1,"wait_capacity_ms":0}));
        assert_eq!(
            (into.snapshot.as_deref(), into.wait_capacity_ms),
            (Some("s"), Some(0))
        );
        assert!(serde_json::from_value::<ResetRequest>(json!({"timeout":1})).is_err());
        let _: LogEvent = rt(json!({"offset":0,"next":5,"text":"Done"}));
        let full = json!({"snapshot":"s","name":"n","count":4,"clock_offset_ms":-86400000,"wait":"none",
            "timeout_ms":5,"wait_capacity_ms":60000});
        let _: CreateInstanceRequest = rt(full);
        assert!(serde_json::from_value::<CreateInstanceRequest>(json!({"snapshot":"s","cnt":2})).is_err());
    }

    #[test]
    fn wake_policies_default_round_trip_and_are_strict() {
        let p: WakePolicy = serde_json::from_value(json!({})).unwrap();
        assert_eq!(p, WakePolicy::default());
        assert!(p.on_join && p.hold_ms == DEFAULT_WAKE_HOLD_MS && p.problem().is_none());
        assert_eq!(
            serde_json::to_value(&p).unwrap(),
            json!({"on_join": true, "hold_ms": 25000})
        );
        let full: WakePolicy = rt(
            json!({"on_join": false, "hold_ms": 5000, "known_players": ["Alice"],
            "starting_motd": "Booting ", "cold_boot_message": "brb"}),
        );
        assert_eq!(
            (full.starting_motd(), full.cold_boot_message()),
            ("Booting ", "brb")
        );
        assert_eq!(
            (p.starting_motd(), p.cold_boot_message()),
            (DEFAULT_STARTING_MOTD, DEFAULT_COLD_BOOT_MESSAGE)
        );
        assert!(serde_json::from_value::<WakePolicy>(json!({"hold": 1})).is_err());
        // The request carries it only when set.
        let r: CreateInstanceRequest = rt(json!({"snapshot": "s", "count": 1, "clock_offset_ms": 0,
            "wait": "ready", "timeout_ms": 30000, "wait_capacity_ms": 0, "volume": "world",
            "wake": {"on_join": true, "hold_ms": 25000}}));
        assert_eq!(r.wake, Some(WakePolicy::default()));
        let plain = serde_json::to_string(&CreateInstanceRequest::new("s")).unwrap();
        assert!(!plain.contains("wake"));
        // An instance's side: policy, counters (defaulted when absent), gateway.
        let w: InstanceWake = rt(json!({"policy": {"on_join": true, "hold_ms": 25000},
            "stats": {"count": 2, "last_ms": 812.5, "coalesced": 3, "held_max": 4},
            "gateway": "127.0.0.1:25600"}));
        assert_eq!(w.stats.count, 2);
        let w: InstanceWake = serde_json::from_value(json!({"policy": {}})).unwrap();
        assert_eq!(w, InstanceWake::default());
        // Stored or returned, a policy field from a later version is ignored (a request's is
        // refused, above); every field it knows still reads.
        let w: InstanceWake = serde_json::from_value(json!({"policy": {"on_join": false,
            "hold_ms": 5000, "known_players": ["Alice"], "starting_motd": "s",
            "cold_boot_message": "c", "wake_on_ping": true}}))
        .unwrap();
        assert_eq!(
            w.policy,
            WakePolicy {
                on_join: false,
                hold_ms: 5000,
                known_players: Some(vec!["Alice".into()]),
                starting_motd: Some("s".into()),
                cold_boot_message: Some("c".into()),
            }
        );
        assert!(serde_json::from_value::<InstanceWake>(json!({"policy": {"hold_ms": "x"}})).is_err());
    }

    #[test]
    fn wake_policy_problems_name_the_field() {
        let bad = |p: WakePolicy| p.problem().unwrap();
        let p = |f: fn(&mut WakePolicy)| {
            let mut p = WakePolicy::default();
            f(&mut p);
            p
        };
        assert!(bad(p(|p| p.hold_ms = 999)).contains("wake.hold_ms 999 must be in 1000..=29000"));
        assert!(bad(p(|p| p.hold_ms = 29_001)).contains("hold_ms"));
        assert!(p(|p| p.hold_ms = 1000).problem().is_none());
        assert!(p(|p| p.hold_ms = 29_000).problem().is_none());
        assert!(
            bad(p(|p| p.known_players = Some(vec!["ok".into(), "not ok".into()]))).contains("\"not ok\"")
        );
        assert!(
            bad(p(
                |p| p.known_players = Some(vec!["x".into(); MAX_KNOWN_PLAYERS + 1])
            ))
            .contains("10001 names")
        );
        assert!(p(|p| p.known_players = Some(vec![])).problem().is_none());
        assert!(bad(p(|p| p.starting_motd = Some("a\nb".into()))).contains("wake.starting_motd"));
        assert!(
            bad(p(|p| p.cold_boot_message = Some("x".repeat(MAX_WAKE_TEXT + 1))))
                .contains("wake.cold_boot_message")
        );
        assert!(
            p(|p| p.cold_boot_message = Some("é".repeat(MAX_WAKE_TEXT)))
                .problem()
                .is_none()
        );
    }

    #[test]
    fn known_players_match_case_insensitively_and_none_admits_anyone() {
        let p = WakePolicy::default();
        assert!(p.admits("anyone"));
        let p = WakePolicy {
            known_players: Some(vec!["Alice".into()]),
            ..WakePolicy::default()
        };
        assert!(p.admits("alice") && p.admits("ALICE") && !p.admits("Bob") && !p.admits("Alice2"));
        let none = WakePolicy {
            known_players: Some(vec![]),
            ..WakePolicy::default()
        };
        assert!(!none.admits("alice"), "an empty list wakes for nobody");
    }

    #[test]
    fn exec_request_validates_both_shapes() {
        let console: ExecRequest = rt(
            json!({"line":"lp creategroup x","expect":"was successfully created",
            "idle_ms":250,"timeout_ms":10000}),
        );
        assert_eq!(
            console.kind().unwrap(),
            ExecKind::Console {
                line: "lp creategroup x".into(),
                expect: Some("was successfully created".into()),
                idle_ms: 250,
                timeout_ms: 10_000
            }
        );
        let bare: ExecRequest = rt(json!({"line":"list"}));
        assert_eq!(
            bare.kind().unwrap(),
            ExecKind::Console {
                line: "list".into(),
                expect: None,
                idle_ms: 250,
                timeout_ms: 10_000
            }
        );
        let shell: ExecRequest = rt(json!({"shell":true,"argv":["ls","/srv"],"timeout_ms":3000}));
        assert_eq!(
            shell.kind().unwrap(),
            ExecKind::Shell {
                argv: vec!["ls".into(), "/srv".into()],
                timeout_ms: 3000
            }
        );

        for bad in [
            json!({}),
            json!({"line":"a","argv":["x"]}),
            json!({"shell":true}),
            json!({"shell":true,"argv":[]}),
            json!({"shell":true,"line":"a","argv":["x"]}),
            json!({"shell":true,"argv":["x"],"expect":"y"}),
            json!({"argv":["x"]}),
            json!({"line":"a\nb"}),
            json!({"line":"say hi\rstop"}),
            json!({"line":"a\u{0}b"}),
        ] {
            let r: ExecRequest = serde_json::from_value(bad.clone()).unwrap();
            assert!(r.kind().is_err(), "{bad}");
        }
        assert!(serde_json::from_value::<ExecRequest>(json!({"line":"a","bogus":1})).is_err());
    }

    #[test]
    fn a_request_for_plugins_is_strict() {
        let r: LoadPluginsRequest = rt(json!({
            "plugins": [{"sha256": "ab", "file_name": "Foo.jar"}],
            "files": [{"sha256": "cd", "dest": "plugins/Foo/config.yml"}],
            "timeout_ms": 1000}));
        assert_eq!(r.files[0].dest, "plugins/Foo/config.yml");
        let r: LoadPluginsRequest =
            serde_json::from_value(json!({"plugins": [{"sha256": "ab", "file_name": "Foo.jar"}]})).unwrap();
        assert_eq!((r.files.len(), r.timeout_ms), (0, 60_000));
        for bad in [
            json!({}),
            json!({"plugins": [], "file": []}),
            json!({"plugins": [{"sha256": "ab", "filename": "Foo.jar"}]}),
        ] {
            assert!(serde_json::from_value::<LoadPluginsRequest>(bad).is_err());
        }
        let _: LoadPluginsResponse =
            rt(json!({"loaded": [{"name": "Foo", "version": "1.2"}], "problems": ["x"], "duration_ms": 840}));
    }

    #[test]
    fn exec_responses_round_trip() {
        let _: ExecResponse = rt(json!({"matched":true,"lines":["a"],"offset_from":1,"offset_to":9}));
        let _: ShellExecResponse = rt(json!({"status":0,"stdout":"","stderr":"x"}));
        let _: DeleteInstanceResponse = rt(json!({"id":"ins_1","state":"gone"}));
        let _: BlobCreated = rt(json!({"sha256":"ab","bytes":3}));
        let _: PruneResponse = rt(json!({"removed":["snp_1"],"freed_bytes":10}));
    }

    #[test]
    fn snapshot_view_flattens_the_manifest() {
        let s: Snapshot = rt(
            json!({"schema":"propel.snapshot/v1","id":"snp_1","eligible":false,
            "ineligible_reasons":[{"field":"fingerprint.host_kernel.release","kind":"mismatch",
                "snapshot":"7.0.0-1018-aws","host":"7.0.0-1020-azure"},
                {"field":"expires_at","kind":"expired"}]}),
        );
        assert_eq!(s.manifest["id"], json!("snp_1"));
        assert_eq!(s.ineligible_reasons[1].kind, IneligibleKind::Expired);
        let cached: Snapshot =
            rt(json!({"id":"snp_2","eligible":true,"ineligible_reasons":[],"cached":true}));
        assert!(cached.cached);
    }

    #[test]
    fn create_snapshot_and_prune_defaults() {
        let r: CreateSnapshotRequest = serde_json::from_value(json!({"recipe":{"schema":1}})).unwrap();
        assert_eq!(
            (r.store, r.force, r.max_age_s.is_none()),
            (Store::Disk, false, true)
        );
        let _: CreateSnapshotRequest =
            rt(json!({"recipe":{},"name":"x","store":"memory","force":true,"max_age_s":60}));
        // `wait_capacity_ms`: 0 (refused at once) unless sent, and sent only when not 0.
        assert_eq!(r.wait_capacity_ms, 0);
        let w: CreateSnapshotRequest =
            rt(json!({"recipe":{},"store":"disk","force":false,"wait_capacity_ms":90000}));
        assert_eq!(w.wait_capacity_ms, 90_000);
        let p: PruneRequest = serde_json::from_value(json!({})).unwrap();
        assert_eq!(p, PruneRequest::default());
        // An empty body removes expired and stale snapshots too, and keeps young unreferenced
        // files for the default grace.
        assert!(p.removes_expired() && p.removes_stale() && p.contradiction().is_none());
        assert_eq!(p.grace().as_secs(), DEFAULT_PRUNE_GRACE_S);
        let g: PruneRequest = rt(json!({"dry_run":false,"verify":false,"grace_s":0}));
        assert!(g.grace().is_zero(), "0: no grace");
        let _: PruneRequest =
            rt(json!({"expired":true,"stale":true,"keep_last":3,"dry_run":true,"verify":true}));
        let k: PruneRequest = rt(
            json!({"expired":false,"stale":false,"keep_expired":true,"keep_stale":true,
            "dry_run":false,"verify":false}),
        );
        assert!(!k.removes_expired() && !k.removes_stale());
        // `{}`: the defaults remove both.
        let d: PruneRequest = rt(json!({"dry_run":false,"verify":false}));
        assert!(d.removes_expired() && d.removes_stale());
        // An older client always sent both flags: its plain prune (`false`) keeps both, as it
        // did then; its `--expired` removes only expired snapshots.
        let old: PruneRequest = rt(json!({"expired":false,"stale":false,"dry_run":false,"verify":false}));
        assert!(!old.removes_expired() && !old.removes_stale());
        let old: PruneRequest = rt(json!({"expired":true,"stale":false,"dry_run":false,"verify":false}));
        assert!(old.removes_expired() && !old.removes_stale());
        assert_eq!(old.contradiction(), None);
        // What a client sends: the old flags for an older daemon, `keep_*` only when set.
        assert_eq!(
            serde_json::to_value(PruneRequest::new(false, false)).unwrap(),
            json!({"expired":true,"stale":true,"dry_run":false,"verify":false})
        );
        assert_eq!(
            serde_json::to_value(PruneRequest::new(true, false)).unwrap(),
            json!({"expired":false,"stale":true,"keep_expired":true,"dry_run":false,"verify":false})
        );
        let both = PruneRequest {
            stale: Some(true),
            keep_stale: true,
            ..PruneRequest::default()
        };
        assert_eq!(
            both.contradiction(),
            Some("`stale` and `keep_stale` contradict each other")
        );
        let both = PruneRequest {
            expired: Some(true),
            keep_expired: true,
            ..PruneRequest::default()
        };
        assert!(both.contradiction().unwrap().contains("keep_expired"));
        // A typo must not silently drop a safety flag such as `dry_run`.
        assert!(serde_json::from_value::<PruneRequest>(json!({"stale":true,"dry-run":true})).is_err());
        assert!(serde_json::from_value::<CreateSnapshotRequest>(json!({"recipe":{},"forse":true})).is_err());
    }

    #[test]
    fn m4_build_request_carries_the_clients_lock_and_uploaded_inputs() {
        let r: CreateSnapshotRequest = rt(
            json!({"recipe":{},"store":"disk","force":false,"locked":true,"lock":{"version":1},
            "origin":"work/propel.toml",
            "inputs":{"plugins":{"1":[{"name":"P.jar","sha256":"ab"}]},"files":{"0":"cd"},"world":"ef"}}),
        );
        let i = r.inputs.unwrap();
        assert_eq!(i.plugins[&1][0].name, "P.jar");
        assert_eq!((i.files[&0].as_str(), i.world.as_deref()), ("cd", Some("ef")));
        // Every addition is optional: an M3-shaped request still parses, and nothing extra is sent.
        let bare: CreateSnapshotRequest = rt(json!({"recipe":{},"store":"disk","force":false}));
        assert!(!bare.locked && bare.inputs.is_none());
        assert!(serde_json::from_value::<UploadedInputs>(json!({"worlds":"x"})).is_err());
    }

    #[test]
    fn m4_snapshot_and_health_extras_are_optional() {
        let s: Snapshot = rt(json!({"id":"snp_1","eligible":true,"ineligible_reasons":[],
            "hot_state":"present","bytes":7,"lock":{"version":1},"lock_changed":true}));
        assert_eq!(
            (s.hot_state.as_deref(), s.bytes, s.lock_changed),
            (Some("present"), Some(7), true)
        );
        let v = serde_json::to_value(Snapshot::new(
            json!({"id":"x"}).as_object().cloned().unwrap(),
            false,
            vec![],
        ))
        .unwrap();
        assert_eq!(v, json!({"id":"x","eligible":false,"ineligible_reasons":[]}));
        let h: Health = rt(
            json!({"status":"ok","version":"0.1.0","build_id":"x","api":1,"backend":"firecracker",
            "host":{"arch":"x86_64","env":"kvm-nested","kernel":"k","cpu":"c","kvm":true},
            "memory_backing":{"mode":"uffd-4k","reason":"r"},
            "hugepages":{"policy":"dynamic","total":0,"free":0,"reserved":0,"baseline":0},
            "slots":{"total":8,"used":0},"instances":0,"prepares_in_flight":0,
            "assets":{"provider":"local-build","assets_hash":"sha256:00","firecracker":"1.18.0"},
            "pid":42,"max_instances":8,"capacity_waiters":0,"disk_tiers_pending":1,
            "reconcile":{"orphans_killed":0,"instances_removed":4,"staging_removed":1,"scratch_removed":0,
                "slots_torn_down":2,"hot_files_removed":0,"disk_tiers_resumed":1,
                "leases_released":1,"instances_stopped":1}}),
        );
        assert_eq!(
            h.backend,
            BackendId::Firecracker,
            "a v0.1 daemon runs Firecracker"
        );
        let rec = h.reconcile.unwrap();
        assert_eq!(
            (rec.instances_removed, rec.leases_released, rec.instances_stopped),
            (4, 1, 1)
        );
        let _: ReconcileReport = serde_json::from_value(json!({})).unwrap();
        assert!(h.memory.is_none(), "a daemon that predates `--room`");
        let m: MemoryInfo =
            rt(json!({"room":"expected","available_mib":7000,"promised_mib":1024,"short":false}));
        assert_eq!((m.room, m.room.as_str()), (RoomPolicy::Expected, "expected"));
        let m: MemoryInfo = rt(json!({"room":"full","promised_mib":0,"short":true}));
        assert_eq!((m.available_mib, m.room.to_string()), (None, "full".into()));
    }

    #[test]
    fn shared_vocabularies_display_their_wire_names() {
        for m in [
            MemoryBacking::Hugetlb2m,
            MemoryBacking::Uffd4k,
            MemoryBacking::File4k,
            MemoryBacking::Memfd,
        ] {
            assert_eq!(serde_json::to_value(m).unwrap(), json!(m.to_string()));
        }
        for b in [BackendId::Firecracker, BackendId::Gvisor, BackendId::Hvf] {
            assert_eq!(serde_json::to_value(b).unwrap(), json!(b.to_string()));
        }
        for e in [
            EnvClass::BareMetal,
            EnvClass::HypervNested,
            EnvClass::KvmNested,
            EnvClass::OtherNested,
            EnvClass::AppleVzNested,
            EnvClass::ArmNested,
        ] {
            assert_eq!(serde_json::to_value(e).unwrap(), json!(e.to_string()));
        }
    }

    #[test]
    fn build_events_match_the_ndjson_shapes() {
        let all = [
            json!({"event":"progress","phase":"resolve","pct":0.0,"msg":"fill v3"}),
            json!({"event":"progress","phase":"bake"}),
            json!({"event":"result","snapshot":{"id":"snp_1","eligible":true,"ineligible_reasons":[]}}),
            json!({"event":"error","error":{"code":"boot_failed","message":"x","retryable":false}}),
        ];
        for e in all {
            let _: BuildEvent = rt(e);
        }
        for p in [
            "resolve", "bake", "boot", "warmup", "settle", "prep", "snapshot", "hot", "commit",
        ] {
            let _: BuildEvent = rt(json!({"event":"progress","phase":p}));
        }
    }

    #[test]
    fn enum_vocabularies_are_closed() {
        for (ty, bad) in [
            ("backing", json!("hugetlb")),
            ("state", json!("paused")),
            ("wait", json!("slp")),
        ] {
            let ok = match ty {
                "backing" => serde_json::from_value::<MemoryBacking>(bad).is_ok(),
                "state" => serde_json::from_value::<InstanceState>(bad).is_ok(),
                _ => serde_json::from_value::<WaitMode>(bad).is_ok(),
            };
            assert!(!ok, "{ty}");
        }
        for s in ["starting", "ready", "killing", "gone", "failed", "crashed"] {
            let st: InstanceState = serde_json::from_value(json!(s)).unwrap();
            assert_eq!(serde_json::to_value(st).unwrap(), json!(s));
            assert_eq!((st.as_str(), st.to_string().as_str()), (s, s), "the wire name");
        }
        let _: PortProto = serde_json::from_value(json!("udp")).unwrap();
        // Port vocabularies are open: a newer daemon's value is preserved, not rejected.
        let p: InstancePort = rt(json!({"guest": 1, "proto": "sctp", "role": "voice"}));
        assert_eq!((p.proto.is_known(), p.role.unwrap().is_known()), (false, false));
    }

    #[test]
    fn build_phase_names_are_the_wire_names() {
        for p in BuildPhase::ALL {
            assert_eq!(serde_json::to_value(p).unwrap(), serde_json::json!(p.as_str()));
        }
    }

    #[test]
    fn volumes_hibernate_and_wake_have_their_wire_shapes() {
        let v: Volume = rt(json!({"id":"vol_1","name":"smp","generation":17,
            "lease":{"instance":"ins_1","since":"2026-12-11T10:00:00Z"},
            "committed_snapshot":"snp_1","cloned_from":{"snapshot":"snp_t"},"bytes":8589934592u64,
            "created_at":"2026-12-11T09:00:00Z","server":{"type":"paper","version":"26.3"},
            "instance":"ins_1"}));
        assert_eq!(v.lease.unwrap().instance, "ins_1");
        let bare: Volume = rt(json!({"id":"vol_2","generation":0,"lease":null,
            "committed_snapshot":null,"bytes":1,"created_at":"t"}));
        assert_eq!(bare.name, None);
        let c: CreateVolumeRequest = rt(json!({"from_snapshot":"web","name":"smp","size_mib":4096}));
        assert_eq!(c.size_mib, Some(4096));
        let e =
            serde_json::from_value::<CreateVolumeRequest>(json!({"from_snapshot":"x","sz":1})).unwrap_err();
        assert!(e.to_string().contains("unknown field"), "{e}");
        let _: DeleteVolumeResponse = rt(json!({"id":"vol_1","instances_removed":["ins_1"]}));

        let c: CreateNetworkRequest = rt(json!({"name":"hub","members":[
            {"instance":"proxy","role":"proxy"},
            {"instance":"lobby","role":"backend","service":"lobby"}]}));
        assert_eq!(c.members[1].role, NetworkRole::Backend);
        assert_eq!(c.members[0].service, None);
        assert!(
            serde_json::from_value::<CreateNetworkRequest>(json!({"name":"x","members":[],"z":1})).is_err()
        );
        assert!(serde_json::from_value::<NetworkMemberSpec>(json!({"instance":"a","role":"relay"})).is_err());
        let n: Network = rt(json!({"id":"net_1","name":"hub","created_at":"t","members":[
            {"instance":"ins_1","role":"backend","service":"lobby","address":"172.16.1.1:25565","slot":3},
            {"instance":"ins_2","role":"proxy","slot":null}]}));
        assert_eq!(n.members[0].slot, Some(3));
        assert_eq!(n.members[1].address, None);

        let h: HibernateRequest = serde_json::from_value(json!({})).unwrap();
        assert_eq!(h, HibernateRequest::default());
        assert_eq!(h.timeout_ms, DEFAULT_HIBERNATE_TIMEOUT_MS);
        let k: HibernateRequest = rt(json!({"players":"kick","timeout_ms":5}));
        assert_eq!(k.players, HibernatePlayers::Kick);
        // `push` is sent only when set, so an older daemon never sees it unasked.
        let p: HibernateRequest = rt(json!({"players":"refuse","timeout_ms":5,"push":true}));
        assert!(p.push && !serde_json::to_string(&k).unwrap().contains("push"));
        assert!(serde_json::from_value::<HibernateRequest>(json!({"upload":true})).is_err());
        for p in HibernatePhase::ALL {
            assert_eq!(serde_json::to_value(p).unwrap(), p.as_str());
        }
        let ev: HibernateEvent = rt(json!({"event":"progress","phase":"compress"}));
        assert_eq!(
            ev,
            HibernateEvent::Progress {
                phase: HibernatePhase::Compress,
                msg: None
            }
        );
        let _: HibernateEvent =
            rt(json!({"event":"error","error":{"code":"flush_failed","message":"m","retryable":false}}));
        let w: WakeRequest = serde_json::from_value(json!({})).unwrap();
        assert_eq!(w, WakeRequest::default());
        let w: WakeRequest = rt(json!({"timeout_ms":1,"clock_offset_ms":604800000}));
        assert_eq!(w.clock_offset_ms, Some(604_800_000));
        assert_eq!(
            serde_json::to_value(WakeRequest::default()).unwrap(),
            json!({"timeout_ms":30000})
        );

        for (st, s) in [
            (InstanceState::Hibernating, "hibernating"),
            (InstanceState::Asleep, "asleep"),
            (InstanceState::Waking, "waking"),
            (InstanceState::Stopped, "stopped"),
        ] {
            assert_eq!(st.as_str(), s);
            assert_eq!(serde_json::to_value(st).unwrap(), s);
        }
        assert!(InstanceState::Asleep.is_sleeping() && InstanceState::Stopped.is_sleeping());
        assert!(!InstanceState::Waking.is_sleeping() && !InstanceState::Ready.is_sleeping());

        let mut r = CreateInstanceRequest::new("web");
        r.volume = Some("smp".into());
        let wire = serde_json::to_value(&r).unwrap();
        assert_eq!(wire["volume"], "smp");
        assert_eq!(serde_json::from_value::<CreateInstanceRequest>(wire).unwrap(), r);
        assert!(
            serde_json::to_value(CreateInstanceRequest::new("web"))
                .unwrap()
                .get("volume")
                .is_none()
        );
    }

    #[test]
    fn a_plugin_to_resolve_is_a_shorthand_or_a_url_with_its_sha256() {
        let r: ResolvePluginsRequest = rt(json!({
            "server_type": "paper@26.3",
            "plugins": ["modrinth:luckperms@5.5.71", {"url": "https://e.org/a.jar", "sha256": "00"}],
            "lock": "version = 1",
            "offline": true,
        }));
        assert!(matches!(&r.plugins[1], ResolvePluginSpec::Url(u) if u.sha256 == "00"));
        let r: ResolvePluginsRequest = rt(json!({"server_type": "paper", "plugins": []}));
        assert_eq!((r.lock, r.offline), (None, false));
        for bad in [
            json!(1),
            json!({"url": "https://e.org/a.jar"}),
            json!({"url": "https://e.org/a.jar", "sha256": "00", "bogus": 1}),
            json!({"path": "a.jar"}),
        ] {
            let e = serde_json::from_value::<ResolvePluginSpec>(bad).unwrap_err();
            assert!(e.to_string().contains("modrinth:<project>@<version>"), "{e}");
        }
        assert!(serde_json::from_value::<ResolvePluginsRequest>(json!({"plugins": []})).is_err());
        let r: ResolvePluginsResponse =
            rt(json!({"plugins": [{"filename": "a.jar", "sha256": "sha256:00", "bytes": 2}]}));
        assert_eq!(r.plugins[0].bytes, 2);
    }

    #[test]
    fn checkpoint_request_defaults_and_refuses_unknown_fields() {
        let r: CheckpointRequest = serde_json::from_value(json!({})).unwrap();
        assert_eq!(r, CheckpointRequest::default());
        assert_eq!(
            (r.spawn, r.timeout_ms, r.name.as_deref()),
            (0, DEFAULT_READY_TIMEOUT_MS, None)
        );
        assert_eq!(
            serde_json::to_value(&r).unwrap(),
            json!({"spawn": 0, "timeout_ms": 30_000})
        );
        let r: CheckpointRequest = rt(json!({"name": "midgame", "spawn": 2, "timeout_ms": 5000}));
        assert_eq!(r.name.as_deref(), Some("midgame"));
        assert!(!r.prep, "no prep unless asked");
        let r: CheckpointRequest = rt(json!({"prep": true, "spawn": 0, "timeout_ms": 30_000}));
        assert!(r.prep);
        assert_eq!(serde_json::to_value(&r).unwrap()["prep"], json!(true));
        let r: CheckpointRequest = rt(json!({"restore_successor": false, "spawn": 0, "timeout_ms": 30_000}));
        assert!(!r.restore_successor);
        // Absent is yes, and yes is not sent.
        let r: CheckpointRequest = rt(json!({"spawn": 0, "timeout_ms": 30_000}));
        assert!(r.restore_successor);
        assert!(serde_json::from_value::<CheckpointRequest>(json!({"fork": 1})).is_err());
    }

    #[test]
    fn checkpoint_response_and_metadata_version_wire_shapes() {
        let snapshot = json!({"id": "snp_b", "name": "midgame", "eligible": true, "ineligible_reasons": []});
        let instance = json!({
            "id": "ins_b", "name": "a", "snapshot": "snp_b", "state": "ready", "slot": 0, "pid": null,
            "backend": "firecracker", "memory_backing": "hugetlb-2m", "ports": [], "timings_ms": {},
            "created_at": "2026-12-12T00:00:00Z"
        });
        // Bare: no forks, no fork error, no timings.
        let r: CheckpointResponse = serde_json::from_value(json!({
            "snapshot": snapshot, "instance": instance, "transferred": 0
        }))
        .unwrap();
        assert!(r.forks.is_empty() && r.fork_error.is_none());
        assert_eq!(r.timings_ms, CheckpointTimings::default());
        let wire = serde_json::to_value(&r).unwrap();
        assert!(wire.get("fork_error").is_none());
        assert_eq!(wire["instance"]["id"], json!("ins_b"));
        // Without a successor there is no `instance` at all.
        let r: CheckpointResponse =
            serde_json::from_value(json!({"snapshot": snapshot, "transferred": 0})).unwrap();
        assert!(r.instance.is_none() && serde_json::to_value(&r).unwrap().get("instance").is_none());
        assert_eq!(wire["timings_ms"], json!({}));
        // Full: every timing, a fork error.
        let full: CheckpointResponse = rt(json!({
            "snapshot": snapshot, "instance": instance, "forks": [instance], "transferred": 2,
            "fork_error": {"code": "capacity_exhausted", "message": "no room", "retryable": true},
            "timings_ms": {"admit": 1.0, "drain": 2.0, "prep": 3.0, "snapshot": 4.0, "hot": 5.0,
                           "commit": 6.0, "restore": 7.0, "blink": 8.0, "total": 9.0}
        }));
        assert_eq!(full.fork_error.unwrap().code, ErrorCode::CapacityExhausted);
        // `memory`: absent from older daemons (and on the wire when unknown), else the plan.
        assert!(full.memory.is_none() && serde_json::to_value(&r).unwrap().get("memory").is_none());
        let lean: CheckpointResponse = rt(json!({
            "snapshot": snapshot, "instance": instance, "forks": [], "transferred": 0, "timings_ms": {},
            "memory": {"hot": "parent", "staging": "disk", "changed_bytes": 4096}
        }));
        assert_eq!(
            lean.memory,
            Some(CheckpointMemory {
                hot: CheckpointHot::Parent,
                staging: DumpStaging::Disk,
                changed_bytes: 4096
            })
        );
        let fast: CheckpointMemory = rt(json!({"hot": "fresh", "staging": "ram", "changed_bytes": 0}));
        assert_eq!((fast.hot, fast.staging), (CheckpointHot::Fresh, DumpStaging::Ram));
        assert!(
            serde_json::from_value::<CheckpointMemory>(
                json!({"hot": "other", "staging": "ram", "changed_bytes": 0})
            )
            .is_err()
        );
        let v: MetadataVersion = rt(json!({"version": 3}));
        assert_eq!(v.version, 3);
        // `metadata` on a spawn: absent unless given.
        let mut c = CreateInstanceRequest::new("s");
        assert!(serde_json::to_value(&c).unwrap().get("metadata").is_none());
        c.metadata = Some(json!({"k": 1}));
        assert_eq!(serde_json::to_value(&c).unwrap()["metadata"], json!({"k": 1}));
    }
}
