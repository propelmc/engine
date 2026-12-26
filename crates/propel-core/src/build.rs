//! `propel-engine build` (spec §5.4): resolve → bake (cached) → boot → warmup → settle → prep →
//! pause → snapshot-and-kill → hot tier → commit → disk tier.
//!
//! The orchestration is portable and runs against any [`Hypervisor`] and [`ImageOps`]; unit tests
//! drive it with fakes, `kvm-it.yml` with Firecracker. Every intermediate (bake scratch, staging
//! dirs, the hot file before commit, the instance dir) is owned by a guard, so a failure at any
//! step leaves only what `prune` would remove anyway.
//!
//! The bake VM's and the snapshot VM's RAM is admitted just before each boots
//! ([`Builder::admission`]): the daemon queues both in its capacity gate, where they may wait for
//! room, saying so once in the phase they wait in. The snapshot's memory is dumped into RAM when a
//! copy of it fits too, else onto the store's disk ([`crate::staging`]).
//!
//! The VM that a snapshot is made of either booted from the recipe's image, or is a restored base that
//! got the plugins which changed ([`layered`]). From then on both go the same way ([`Builder::take`]).

use crate::assets::download::sha256_file;
use crate::assets::installed::InstalledFile;
use crate::boot;
use crate::console::strip_ansi;
use crate::digest::{Digest, Sha256Hex};
use crate::duration::HumanDuration;
use crate::eligibility::{FsProbe, HostFacts};
use crate::fsx::LockKind;
use crate::fsx::RemoveOnDrop;
use crate::layers;
use crate::lock::Lock;
use crate::manifest::{
    Artifacts, BootMemory, DiskMode, FileDigest, Fingerprint, GuestInfo, GuestPort, HotKind, HotTier,
    ImageRef, ImageRole, Lifecycle, Manifest, MemArtifact, SNAPSHOT_SCHEMA, ServerInfo, SnapshotState, Tiers,
};
use crate::recipe::{ReadyCondition, Recipe, ServerType};
use crate::resolve::{Request, Resolver};
use crate::resolved::{ArtifactRole, ImageKind, ResolvedRecipe};
use crate::snapshots::{self, DiskReport, hot::HotEnv};
use crate::staging::{DumpOf, Staged};
use crate::store::{self, Store};
use crate::vm::{Hypervisor, Ready, Started, VmSpec};
use crate::vsock::Control;
use crate::{PropelError, Result};

pub mod layered;
pub mod warmup_join;
pub mod world;
use jiff::{SignedDuration, Timestamp};
use layered::{Layers, Loaded};
use propel_proto::api::{BuildPhase, PortProto, PortRole, WarmupJoin};
use propel_proto::control::{
    HealthResult, JavaState, MemInfo, Op, PREP_TIMEOUT, PrepResult, RenewRandomResult,
};
use propel_proto::guest::{DirectLaunch, GAME_PORT, GuestMode, LAUNCH_PATH, LaunchConfig, LaunchEgress};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use warmup_join::Visit;

/// A boot (bake or snapshot) must reach ready within this (spec §5.4).
pub const READY_TIMEOUT: Duration = Duration::from_secs(300);
/// Free space left in a baked image's filesystem after `resize2fs -M`.
pub const IMAGE_SLACK_MIB: u64 = 64;
/// The manifest `stats` key holding the Paper log offset at the snapshot point: a restored
/// instance's `logs --from` starts there.
pub const SNAPSHOT_LOG_OFFSET: &str = "snapshot_log_offset";
/// Idle window of a warmup line without `expect` (the same as `propel-engine exec`'s default).
pub const WARMUP_IDLE: Duration = Duration::from_millis(propel_proto::api::DEFAULT_EXEC_IDLE_MS);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(10);
/// The guest's own limit on a renewal, and a margin for the reply.
const RENEW_TIMEOUT: Duration = propel_proto::control::RENEW_TIMEOUT.saturating_add(Duration::from_secs(2));

/// The e2fsprogs side of a bake, behind a trait so the pipeline is testable anywhere.
pub trait ImageOps {
    /// `mke2fs -d dir img` at `size_mib`.
    fn pack(&self, dir: &Path, img: &Path, size_mib: u64) -> Result<()>;
    /// `e2fsck -fy`: 0 clean, 1 fixed; anything else fails.
    fn fsck(&self, img: &Path) -> Result<i32>;
    /// `resize2fs -M`, then grows the filesystem by `slack_mib` and truncates the file to it.
    /// Returns the image's new size in bytes.
    fn shrink(&self, img: &Path, slack_mib: u64) -> Result<u64>;
    /// `debugfs rdump`: copies directory `dir` (relative to the image's root) out to
    /// `out/<dir's name>`, without mounting. A directory the image lacks is left absent.
    fn extract(&self, img: &Path, dir: &str, out: &Path) -> Result<()>;
}

/// [`ImageOps`] with the host's e2fsprogs.
#[derive(Debug, Clone, Copy, Default)]
pub struct E2fs;

/// `Block count` × `Block size` from `dumpe2fs -h`.
pub fn fs_bytes(dumpe2fs: &str) -> Option<u64> {
    let field = |name: &str| {
        dumpe2fs.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            (k.trim() == name).then(|| v.trim().parse::<u64>().ok())?
        })
    };
    field("Block count")?.checked_mul(field("Block size")?)
}

impl ImageOps for E2fs {
    fn pack(&self, dir: &Path, img: &Path, size_mib: u64) -> Result<()> {
        crate::tool::mke2fs(&boot::mke2fs_options(), dir, img, size_mib)
    }

    fn fsck(&self, img: &Path) -> Result<i32> {
        boot::fsck(img)
    }

    fn shrink(&self, img: &Path, slack_mib: u64) -> Result<u64> {
        let path = img.display().to_string();
        crate::tool::e2fs("resize2fs", &["-M".into(), path.clone()], &[0])?;
        let out = crate::tool::e2fs("dumpe2fs", &["-h".into(), path.clone()], &[0])?;
        let min = fs_bytes(&String::from_utf8_lossy(&out.stdout))
            .ok_or_else(|| PropelError::Internal(format!("dumpe2fs -h {path}: no block count/size")))?;
        let target = (min + (slack_mib << 20)).div_ceil(1 << 20) << 20;
        crate::tool::e2fs("resize2fs", &[path.clone(), format!("{}M", target >> 20)], &[0])?;
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(img)
            .map_err(|e| PropelError::io("open", img, e))?;
        f.set_len(target)
            .map_err(|e| PropelError::io("truncate", img, e))?;
        crate::fsx::fsync(&f).map_err(|e| PropelError::io("sync", img, e))?;
        Ok(target)
    }

    fn extract(&self, img: &Path, dir: &str, out: &Path) -> Result<()> {
        std::fs::create_dir_all(out).map_err(|e| PropelError::io("create", out, e))?;
        crate::tool::rdump(img, &format!("/{dir}"), out)
    }
}

/// Every non-directory under `dir`, as `/`-joined paths relative to it (none when it is absent).
fn files_under(dir: &Path) -> Result<Vec<String>> {
    fn walk(base: &Path, rel: &str, out: &mut Vec<String>) -> Result<()> {
        let d = base.join(rel);
        for e in std::fs::read_dir(&d).map_err(|e| PropelError::io("read", &d, e))? {
            let e = e.map_err(|e| PropelError::io("read", &d, e))?;
            let name = e.file_name().to_string_lossy().into_owned();
            let r = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            if e.file_type()
                .map_err(|e| PropelError::io("stat", &d, e))?
                .is_dir()
            {
                walk(base, &r, out)?;
            } else {
                out.push(r);
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    if dir.is_dir() {
        walk(dir, "", &mut out)?;
    }
    out.sort();
    Ok(out)
}

/// Fabric's launcher downloads the game and its libraries during the bake (with egress); this
/// checks what it wrote, in the image `extract`ed to `tree`, against the lock: the vanilla jar
/// (`.fabric/server/<version>-server.jar`), every Maven library at its path under `libraries/`,
/// and every other file under `libraries/` and `versions/` against the vanilla bundler's own
/// `META-INF/libraries.list` / `versions.list`. Any file missing, extra or different fails the
/// build (`download_failed`): the image is never cached.
pub fn verify_fabric(store: &Store, r: &ResolvedRecipe, tree: &Path) -> Result<()> {
    let s = &r.server;
    let vanilla = s
        .vanilla
        .ok_or_else(|| PropelError::internal("a Fabric server without its vanilla jar's digest"))?;
    let (bundled_libs, bundled_versions) = crate::jar::bundled(&store.blob(&vanilla)).map_err(|m| {
        PropelError::internal(format!("the vanilla jar sha256:{vanilla} in the blob store: {m}"))
    })?;
    let fail = |path: &str, m: String| PropelError::DownloadFailed {
        url: format!("the Fabric bake's {path}"),
        message: format!("{m}; the image was discarded"),
    };
    let digest = |path: &str| -> Result<Option<Sha256Hex>> {
        let full = tree.join(path);
        match std::fs::symlink_metadata(&full) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(PropelError::io("stat", &full, e)),
            Ok(m) if !m.file_type().is_file() => Err(fail(path, "is not a regular file".into())),
            Ok(_) => sha256_file(&full)
                .map(Some)
                .map_err(|e| PropelError::io("read", &full, e)),
        }
    };
    let check = |path: &str, want: Sha256Hex| -> Result<()> {
        match digest(path)? {
            None => Err(fail(path, "is missing".into())),
            Some(got) if got != want => Err(fail(path, format!("has sha256 {got}, the lock pins {want}"))),
            Some(_) => Ok(()),
        }
    };
    check(&format!(".fabric/server/{}-server.jar", s.version), vanilla)?;
    let mut expected: BTreeMap<String, Sha256Hex> = BTreeMap::new();
    for l in &s.libraries {
        let p = l
            .maven_path()
            .ok_or_else(|| PropelError::internal(format!("library {:?} has no Maven path", l.name)))?;
        expected.insert(format!("libraries/{p}"), l.sha256);
    }
    for b in &bundled_libs {
        expected
            .entry(format!("libraries/{}", b.path))
            .or_insert(b.sha256);
    }
    for b in &bundled_versions {
        expected.insert(format!("versions/{}", b.path), b.sha256);
    }
    for (path, want) in &expected {
        // The bundler's libraries are unpacked on the first start, so they must be there too.
        check(path, *want)?;
    }
    for dir in ["libraries", "versions"] {
        for f in files_under(&tree.join(dir))? {
            let rel = format!("{dir}/{f}");
            if !expected.contains_key(&rel) {
                return Err(fail(&rel, "is not in the lock or the vanilla jar's lists".into()));
            }
        }
    }
    Ok(())
}

/// A server image in the store.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BakedImage {
    path: PathBuf,
    meta: ImageMeta,
    kind: ImageKind,
    /// It starts a patched Paperclip directly.
    direct: bool,
}

/// The smallest `vm.run_mib` a single-boot build runs with: the server's first start (its
/// world, its default files) writes into the overlay's RAM.
pub const SINGLE_BOOT_MIN_RUN_MIB: u32 = 256;

/// How a build makes its server image (§5.4 steps 2–3).
#[derive(Debug, Clone)]
pub struct ImagePlan {
    /// The image's `launch.json`: a direct launch when the Paperclip is patched.
    pub launch: LaunchConfig,
    pub patched: Option<crate::paperclip::Record>,
    /// [`ImageKind::FirstStart`]: no bake boot, the snapshot boot is the server's first start.
    pub kind: ImageKind,
    pub world: WorldPlan,
    /// The image's bake key, or for a base what its record has it by.
    pub key: Digest,
    /// It is a base's, which is named by its content ([`Store::base_image`]).
    pub of_base: bool,
}

/// What the build does with the base world cache ([`world`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorldPlan {
    /// Not cached, and why.
    Off(String),
    /// A cached world is staged into the image.
    Stage {
        key: Digest,
        record: world::Record,
        plugins: world::Plugins,
    },
    /// The bake generates the world (pre-joined with `warmup_join`) and caches it.
    Save { key: Digest, plugins: world::Plugins },
}

/// Why there is a bake where the recipe has `snapshot.bake = true`.
pub(crate) const ASKS_FOR_BAKE: &str = "snapshot.bake asks for a start of its own";

/// Why a recipe whose Paperclip is patched still needs a bake boot, or `None`: single boot. The
/// bake boot is the server's first start with egress `nat` (a plugin may download what it needs,
/// as LuckPerms does its storage drivers); a snapshot boot has the recipe's egress, so a recipe
/// with plugins goes single-boot only with `egress = "nat"`, or when it says itself that they need
/// no such start (`snapshot.bake = false`).
pub fn single_boot_refusal(r: &ResolvedRecipe) -> Option<String> {
    if r.snapshot.bake == Some(true) {
        return Some(ASKS_FOR_BAKE.into());
    }
    if r.plugins_want_egress() && r.only_a_bake_is_online() {
        return Some(
            "its plugins may download what they need on their first start, which the bake does with egress"
                .into(),
        );
    }
    if r.vm.run_mib < SINGLE_BOOT_MIN_RUN_MIB {
        return Some(format!(
            "vm.run_mib {} is below the {SINGLE_BOOT_MIN_RUN_MIB} MiB the first start's writes need in RAM",
            r.vm.run_mib
        ));
    }
    None
}

/// The `level-seed` that an image pins where the recipe sets none and brings no world. It comes from the
/// server without its plugins ([`ResolvedRecipe::world_content`]), so every image of the recipe has the
/// same world: baked or not, generated or from the cache, with other plugins, and as the first start of
/// a volume generates it.
pub fn pinned_seed(r: &ResolvedRecipe) -> Option<i64> {
    let is_given =
        r.properties.contains_key("level-seed") || r.artifacts.iter().any(|a| a.role == ArtifactRole::World);
    let key = crate::jcs::digest(&r.world_content()).expect("resolved recipes contain only JCS-safe values");
    (!is_given).then(|| i64::from_le_bytes(key.0[..8].try_into().expect("8 bytes")))
}

/// Which tiers a snapshot's memory gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Keep {
    /// The one that instances restore from.
    Hot,
    /// That, and then a copy that survives a restart of the host.
    HotAndDisk,
    /// That copy alone, there with the snapshot: a base's, where builds restore it from its chunks
    /// ([`layered::CloneFrom::Chunks`]).
    Disk,
}

impl From<propel_proto::api::Store> for Keep {
    fn from(s: propel_proto::api::Store) -> Keep {
        match s {
            propel_proto::api::Store::Memory => Keep::Hot,
            propel_proto::api::Store::Disk => Keep::HotAndDisk,
        }
    }
}

/// What this build's snapshot is called and how long it lives (the options over the recipe).
#[derive(Debug, Clone)]
struct Effective {
    name: Option<String>,
    max_age_s: u64,
    keep: Keep,
    /// [`BuildOptions::fail_on_log`].
    fail_on_log: regex::RegexSet,
    /// Whether it may be layered (`snapshot.layers`).
    layers: bool,
}

/// A VM whose server is ready to become a snapshot, and the room that takes.
///
/// Dropped, it goes in this order: the staging's directory once nothing is allocated in it any more, the
/// room once the VM that fills it is gone.
struct Subject {
    allocating: Option<snapshots::hot::Staging>,
    vm: Box<dyn crate::vm::RunningVm>,
    /// The VM's directory.
    _instance: RemoveOnDrop,
    staged: Staged,
    /// The dump's room, until that shows as used itself.
    copy_room: Option<snapshots::hot::Hold>,
    /// The VM's, until its hot tier takes it over.
    room: Option<snapshots::hot::Hold>,
    op: String,
    t_critical: Instant,
    image: BakedImage,
    /// What a restored base got. `None`: it booted.
    loaded: Option<Loaded>,
    /// That base, which stays as long as the VM may read it.
    _base: Option<crate::fsx::FileLock>,
    /// What the server before it logged of the warmup join that it was ended for.
    joined_before: Vec<String>,
}

impl Subject {
    /// `e` of a step before the snapshot, with what the VM's console says of it ([`boot::explained`]).
    fn explained(&self, e: PropelError) -> PropelError {
        boot::explained(e, &self.vm.handle().dir)
    }
}

/// A baked image's record (`images/sha256-<key>.json`): what a build needs without rehashing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageMeta {
    pub bytes: u64,
    pub sha256: Sha256Hex,
}

/// `propel-engine build` options.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildOptions {
    pub name: Option<String>,
    pub store: propel_proto::api::Store,
    pub force: bool,
    pub locked: bool,
    /// Overrides the recipe's `snapshot.max_age`.
    pub max_age_s: Option<u64>,
    /// Regexes: a line of the snapshot VM's boot that one matches ends the build. Not asked of a
    /// bake, whose first start of a plugin may fail where the next one doesn't.
    pub fail_on_log: Vec<String>,
}

/// The recipe to build, as `propel-engine build` read it.
#[derive(Debug, Clone, Copy)]
pub struct BuildInput<'a> {
    pub recipe: &'a Recipe,
    /// The recipe's directory (`path`, `files` and `world` are relative to it).
    pub dir: &'a Path,
    pub origin: Option<&'a str>,
    pub lock: Option<&'a Lock>,
    /// The local inputs the client uploaded (the daemon builds from these, not from `dir`).
    pub inputs: Option<&'a propel_proto::api::UploadedInputs>,
}

/// Everything a build runs against.
pub struct Builder<'a> {
    pub store: &'a Store,
    pub resolver: Resolver<'a>,
    pub hv: &'a dyn Hypervisor,
    pub images: &'a dyn ImageOps,
    pub rootfs: &'a InstalledFile,
    pub host: &'a HostFacts,
    pub hot_kind: HotKind,
    /// How the daemon's servers get their memory, and what a snapshot falls back to with them.
    pub backing: &'a crate::backing::BackingDecision,
    pub hot_env: &'a dyn HotEnv,
    /// How the bake VM's and the snapshot VM's RAM is admitted ([`HotEnv::room`]): the daemon's
    /// capacity gate, which may wait for room; `None` asks once.
    pub admission: Option<&'a dyn Admission>,
    /// Commit with the disk tier `pending` and leave step 10 to the caller (the daemon writes
    /// it in the background, [`snapshots::finish_disk_tier`]).
    pub defer_disk_tier: bool,
    /// How a base's memory is compressed ([`Keep::Disk`]).
    pub compress: snapshots::Compress<'a>,
    /// What a layered build restores its base from here; `None` where no VM is restored for one.
    pub clones: Option<layered::CloneFrom>,
    /// Who makes bases when nothing else is to be done; it makes way for a build.
    pub bases: Option<&'a dyn layered::Bases>,
}

/// How the ids of a build's VMs start: the bake VM's, and the snapshot VM's.
const BAKE_VM: &str = "bake-";
const SNAPSHOT_VM: &str = "bld-";

/// Whether `id` is a build VM's (its instance dir's and cgroup's name).
pub fn is_build_vm_id(id: &str) -> bool {
    [BAKE_VM, SNAPSHOT_VM].iter().any(|p| store::is_id(p, id))
}

/// Where a build's memory is staged ([`crate::staging::admit`]).
struct SnapshotVm<'a, 'b> {
    b: &'a Builder<'b>,
    op: &'a str,
    mem: u64,
}

impl crate::staging::DumpHost for SnapshotVm<'_, '_> {
    type Room = snapshots::hot::Hold;
    type Staged = Staged;

    fn room(&mut self, parts: &[u64], what: crate::instance::RamUse) -> Result<Vec<snapshots::hot::Hold>> {
        self.b.hot_env.room(parts, what)
    }
    /// Its file in RAM isn't allocated yet: that is done while the server warms up. One on disk is:
    /// nothing else has admitted it.
    fn in_ram(
        &mut self,
        copy: Option<snapshots::hot::Hold>,
    ) -> Result<(Staged, Option<snapshots::hot::Hold>)> {
        let kind = &self.b.hot_kind;
        let dir = self.b.store.mem_staging(kind, self.op);
        if !kind.takes_ram() {
            return Staged::allocated_beside_hot(kind, dir, copy, |to| self.b.hot_env.stage(to, self.mem));
        }
        Ok((Staged::beside_hot(kind, dir)?, copy))
    }
    fn disk_space(&mut self, need: u64) -> Result<()> {
        let Builder { store, hot_env, .. } = self.b;
        snapshots::with_space_of_bases(store, *hot_env, || {
            snapshots::hot::DiskDump::space(&store.snapshots_dir(), need)
        })
    }
    fn on_disk(&mut self) -> Result<Staged> {
        let Builder { store, hot_env, .. } = self.b;
        snapshots::with_space_of_bases(store, *hot_env, || Staged::on_disk(store, self.op, self.mem))
    }
}

/// How a build's RAM admissions ([`HotEnv::room`]) are made: the daemon's queues each in its
/// capacity gate, beside spawns, and may wait for room (`daemon::gate::BuildAdmission`).
pub trait Admission {
    /// Runs `room` as this admission allows. If it waits, `waiting` gets one line saying what
    /// for (`waiting for room: needs 4624 MiB, 1280 MiB available`).
    fn admit(
        &self,
        room: &mut dyn FnMut() -> Result<Vec<snapshots::hot::Hold>>,
        waiting: &mut dyn FnMut(String),
    ) -> Result<Vec<snapshots::hot::Hold>>;

    /// Runs `create`, which makes a build's hot file in the room of its VM ([`HotEnv::create`]),
    /// again while that is refused for room, as long as this admission allows; `waiting` as for
    /// [`Admission::admit`].
    fn hot(
        &self,
        create: &mut dyn FnMut() -> Result<snapshots::hot::HotFile>,
        waiting: &mut dyn FnMut(String),
    ) -> Result<snapshots::hot::HotFile>;
}

impl std::fmt::Debug for Builder<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Builder")
            .field("store", self.store)
            .field("hot_kind", &self.hot_kind)
            .finish_non_exhaustive()
    }
}

/// What [`Builder::prepare`] produced.
struct Prepared {
    manifest: Manifest,
    disk: Option<DiskReport>,
    /// An identical eligible snapshot was reused.
    cached: bool,
    /// Its server image came from the bake cache.
    bake_cached: bool,
    bases: Option<layered::Wish>,
}

/// What a build produced.
#[derive(Debug, Clone, PartialEq)]
pub struct Built {
    pub manifest: Manifest,
    /// An identical eligible snapshot already existed (no boot happened).
    pub cached: bool,
    /// The server image came from the bake cache.
    pub bake_cached: bool,
    pub lock: Lock,
    /// `propel.lock` must be (re)written.
    pub lock_changed: bool,
    pub downloads: u32,
    pub disk: Option<DiskReport>,
    /// This run's timings (a cached hit has only `resolve`).
    pub timings_ms: BTreeMap<String, f64>,
    /// What it has to say of the bases of its server.
    pub bases: Option<layered::Wish>,
}

/// `--name` ([`crate::recipe::validate_snapshot_name`]).
pub fn check_name(name: &str) -> Result<()> {
    crate::recipe::validate_snapshot_name(name)
        .map_err(|e| PropelError::InvalidArgument(format!("--name {e}")))
}

/// `--max-age` ([`crate::recipe::max_age_problem`]).
pub fn check_max_age(secs: u64) -> Result<()> {
    match crate::recipe::max_age_problem("--max-age", HumanDuration::from_secs(secs)) {
        Some(p) => Err(PropelError::InvalidArgument(p)),
        None => Ok(()),
    }
}

/// [`BuildOptions::fail_on_log`], compiled.
pub fn fail_on_log(patterns: &[String]) -> Result<regex::RegexSet> {
    regex::RegexSet::new(patterns).map_err(|e| PropelError::InvalidArgument(format!("fail_on_log: {e}")))
}

/// The `server.properties` of an image: `server-port` is always the guest game port, and there is a
/// [`pinned_seed`] unless the recipe says otherwise.
pub fn server_properties(r: &ResolvedRecipe) -> String {
    let mut s = String::from("# Written by Propel from the recipe.\n");
    s.push_str(&format!("{}={GAME_PORT}\n", crate::recipe::SERVER_PORT));
    for (k, v) in &r.properties {
        s.push_str(&format!("{k}={v}\n"));
    }
    if let Some(seed) = pinned_seed(r) {
        s.push_str(&format!("level-seed={seed}\n"));
    }
    s
}

/// Assembles the server directory (§5.4 step 3.1) from the blob store: every artifact at its
/// `dest` (the world tar unpacked; the seeds a Paperclip or custom jar finds, the forwarding
/// secret), the [`ResolvedRecipe::default_files`] no artifact replaced (Velocity's
/// `velocity.toml` among them), a Minecraft server's `eula.txt` and `server.properties`, and
/// `.propel/launch.json`.
pub fn stage_server_dir(store: &Store, r: &ResolvedRecipe, dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).map_err(|e| PropelError::io("create", dir, e))?;
    for a in &r.artifacts {
        let src = store.blob(&a.sha256);
        // Destinations never overlap (`resolved::dest_conflict`) and worlds hold no links; this
        // is the last line before a root-run copy.
        crate::fsx::check_no_symlinks(dir, Path::new(&a.dest))?;
        let dst = dir.join(&a.dest);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent).map_err(|e| PropelError::io("create", parent, e))?;
        }
        match a.role {
            ArtifactRole::World => crate::resolve::world::unpack(&src, &dst)?,
            _ => {
                std::fs::copy(&src, &dst).map_err(|e| PropelError::io("copy", &src, e))?;
                crate::fsx::chmod(&dst, 0o644)?;
            }
        }
    }
    let write = |name: &str, body: &[u8]| crate::fsx::write_atomic(&dir.join(name), body, 0o644);
    for (name, body) in r.default_files() {
        write(name, body.as_bytes())?;
    }
    if !r.server.kind.is_proxy() {
        write("eula.txt", b"eula=true\n")?;
        write("server.properties", server_properties(r).as_bytes())?;
    }
    let launch = dir.join(LAUNCH_PATH);
    let parent = launch.parent().expect("LAUNCH_PATH has a parent");
    std::fs::create_dir_all(parent).map_err(|e| PropelError::io("create", parent, e))?;
    crate::fsx::write_atomic(&launch, &r.launch_config().to_json(), 0o644)
}

/// The server directory of an image made by `plan` ([`stage_server_dir`], then): a patched
/// Paperclip's tree in place of its jar and seeds, the plan's `launch.json`, and a cached base world.
pub fn stage_image_dir(store: &Store, r: &ResolvedRecipe, plan: &ImagePlan, dir: &Path) -> Result<()> {
    stage_server_dir(store, r, dir)?;
    if let Some(p) = &plan.patched {
        // Paperclip never runs: its jar and the vanilla jar it patched stay out of the image.
        // Any other seed (a plugin, a config) stays.
        for a in r.artifacts.iter().filter(|a| {
            a.role == ArtifactRole::ServerJar
                || (a.role == ArtifactRole::Seed && a.sha256 == p.vanilla_sha256)
        }) {
            crate::fsx::remove_any(&dir.join(&a.dest))?;
        }
        crate::paperclip::stage(store, p, dir)?;
    }
    if let WorldPlan::Stage { key, plugins, .. } = &plan.world {
        let _lock = crate::fsx::lock_file(&store.world_lock(key))?;
        // Gone or replaced since the plan: the server generates its world instead.
        world::stage(store, key, plugins, dir)?;
    }
    crate::fsx::write_atomic(&dir.join(LAUNCH_PATH), &plan.launch.to_json(), 0o644)
}

/// The progress line of a plan that stages a cached world.
fn staged_world_line(record: &world::Record) -> String {
    format!(
        "cached base world ({} KiB{})",
        record.bytes >> 10,
        if record.prejoined { ", pre-joined" } else { "" }
    )
}

/// The fingerprint a snapshot of `r` taken on `host` will have.
pub fn fingerprint(r: &ResolvedRecipe, host: &HostFacts) -> Fingerprint {
    Fingerprint {
        vmm: host.vmm.clone(),
        host_kernel: host.host_kernel.clone(),
        cpu_fingerprint: host.cpu_fingerprint,
        arch: host.arch.into(),
        recipe_hash: r.recipe_hash(),
        assets_hash: host.assets_hash,
        memory_mib: r.vm.memory_mib,
        vcpus: r.vm.vcpus,
        boot_memory: BootMemory::Anon4k,
        disk_mode: DiskMode::EphemeralOverlay,
        disk_generation: None,
        extra: Map::new(),
    }
}

/// Whether a build may take an identical snapshot that is there already.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reuse {
    /// `force`.
    No,
    /// A rebuild of a snapshot known to be stale: nothing more to say about it.
    Yes,
    /// And say why one of its name is not taken ([`Builder::why_again`]).
    OrSayWhyNot,
}

/// How the progress line starts that says why a snapshot is built again rather than reused
/// ([`Builder::why_again`]); clients show it past the build.
pub const BUILDING_AGAIN: &str = "building again: ";

/// How the progress line starts that says that a server has hardly any memory left once it is up; clients show
/// it past the build.
pub const SHORT_OF_MEMORY: &str = "short of memory: ";

/// With less left than this just before its snapshot, a server is likely to end as soon as somebody plays: those
/// that did had 2 to 20 MiB, and a plain Paper in 1 GiB, which keeps its players, has 53 or more.
const TIGHT_MIB: u64 = 40;

/// The [`SHORT_OF_MEMORY`] line of a guest whose memory is `mem`.
fn short_of_memory(mem: &MemInfo) -> Option<String> {
    let [total, left] = [mem.total, mem.available].map(|b| b >> 20);
    (left < TIGHT_MIB).then(|| {
        format!(
            "{SHORT_OF_MEMORY}only {left} of its {total} MiB are left before anyone plays, so the server may run \
             out of memory; set a larger `memory_mib` under [vm] in propel.toml"
        )
    })
}

/// How long a server settles at least that lacks the join it was to have: as long as one that is to have none.
const UNVISITED: Duration = Duration::from_millis(if cfg!(test) {
    20
} else {
    crate::recipe::SETTLE_UNVISITED.as_millis()
});

/// Whether `m` was made without the warmup join, though `r` asks for it itself.
fn lacks_the_join(r: &ResolvedRecipe, m: &Manifest) -> bool {
    r.snapshot.warmup_join_required && warmup_join::said(m).problem.is_some()
}

/// What the manifest of a snapshot of `r` says of its warmup join, and whoever builds hears if there was none:
/// because of what came of the `visit`, or because of what did in the last whole build (`before`).
fn joined(
    r: &ResolvedRecipe,
    visit: &Visit,
    before: Option<&str>,
    progress: &mut dyn FnMut(BuildPhase, String),
) -> Map<String, Value> {
    let what = match (visit, before) {
        (Visit::Failed(miss), _) => warmup_join::missing(&miss.why, true),
        (_, Some(why)) => warmup_join::missing(why, false),
        _ => WarmupJoin::default(),
    };
    if let Some(problem) = &what.problem {
        progress(BuildPhase::Warmup, problem.clone());
    }
    let mut marks = Map::new();
    let what = WarmupJoin {
        required: r.snapshot.warmup_join_required,
        ..what
    };
    warmup_join::say(&mut marks, &what);
    marks
}

fn ms_since(t: Instant) -> f64 {
    boot::ms(t.elapsed())
}

/// One of the files that a build recorded its recipe in.
fn recorded<T: serde::de::DeserializeOwned>(store: &Store, hash: &Digest, file: &str) -> Result<T> {
    let p = store.recipe_dir(hash).join(file);
    let b = std::fs::read(&p).map_err(|e| PropelError::NotFound {
        kind: "recipe".into(),
        id: format!("{} ({e}); rebuild it with `propel-engine build`", p.display()),
    })?;
    serde_json::from_slice(&b).map_err(|e| PropelError::Internal(format!("{}: {e}", p.display())))
}

/// The recipe with this hash, as a build of it recorded it.
pub fn recorded_recipe(store: &Store, hash: &Digest) -> Result<ResolvedRecipe> {
    let r: ResolvedRecipe = recorded(store, hash, store::RECIPE_JSON)?;
    if r.recipe_hash() != *hash {
        return Err(PropelError::Internal(format!(
            "{} doesn't hash to its directory's name",
            store.recipe_dir(hash).join(store::RECIPE_JSON).display()
        )));
    }
    Ok(r)
}

/// The run-mode readiness of a recipe.
pub fn ready_of(r: &ResolvedRecipe) -> Result<Ready> {
    Ok(match &r.snapshot.ready {
        ReadyCondition::Slp => Ready::Slp,
        ReadyCondition::Log(re) => Ready::Log(
            regex::Regex::new(re)
                .map_err(|e| PropelError::recipe_invalid(None, format!("snapshot.ready: {e}")))?,
        ),
    })
}

/// The progress line of a build waiting for the store ([`store::Store::lock_within`]).
pub fn store_wait_note() -> String {
    format!(
        "waiting for the snapshot store: {} holds it",
        store::holders_of(LockKind::Exclusive)
    )
}

impl Builder<'_> {
    /// Runs the pipeline. `progress` gets each phase as it starts.
    pub fn build(
        &self,
        input: BuildInput<'_>,
        opts: &BuildOptions,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> Result<Built> {
        let name = opts.name.clone().or_else(|| input.recipe.name.clone());
        if let Some(n) = &name {
            check_name(n)?;
        }
        if let Some(s) = opts.max_age_s {
            check_max_age(s)?;
        }
        let fail_on_log = fail_on_log(&opts.fail_on_log)?;
        let _lock = self.store.lock_within(LockKind::Shared, store::STORE_WAIT, || {
            progress(BuildPhase::Resolve, store_wait_note());
        })?;
        // Before anything is staged under shm: mounting later would hide it.
        self.hot_env.mount(&self.hot_kind)?;
        let mut timings = BTreeMap::new();

        // 1. resolve
        let t = Instant::now();
        progress(BuildPhase::Resolve, "resolving the recipe".into());
        let out = self.resolver.resolve(
            &Request {
                recipe: input.recipe,
                dir: input.dir,
                origin: input.origin,
                lock: input.lock,
                locked: opts.locked,
                inputs: input.inputs,
            },
            &mut |m| progress(BuildPhase::Resolve, m),
        )?;
        let r = &out.resolved;
        self.record_recipe(r, &out.lock)?;
        timings.insert("resolve".to_owned(), ms_since(t));
        let eff = Effective {
            name,
            max_age_s: opts.max_age_s.unwrap_or(r.snapshot.max_age_s),
            keep: opts.store.into(),
            fail_on_log,
            layers: input.recipe.snapshot.layers != Some(false),
        };
        let reuse = if opts.force { Reuse::No } else { Reuse::OrSayWhyNot };
        let p = self.prepare(r, &out.lock, &eff, reuse, &mut timings, progress)?;
        Ok(Built {
            manifest: p.manifest,
            cached: p.cached,
            bake_cached: p.bake_cached,
            lock: out.lock,
            lock_changed: out.lock_changed,
            downloads: out.downloads,
            disk: p.disk,
            timings_ms: timings,
            bases: p.bases,
        })
    }

    /// `spawn --rebuild-stale`: a fresh snapshot of the recipe `stale` was built from, as
    /// recorded at `recipes/<recipe_hash>/` — no resolution (the artifacts are in the blob store),
    /// same name, `max_age` and store. An identical eligible snapshot is reused.
    pub fn rebuild(&self, stale: &Manifest, progress: &mut dyn FnMut(BuildPhase, String)) -> Result<Built> {
        let _lock = self.store.lock_shared()?;
        self.hot_env.mount(&self.hot_kind)?;
        let hash = &stale.fingerprint.recipe_hash;
        let mut r = recorded_recipe(self.store, hash)?;
        r.snapshot.warmup_join_required = warmup_join::said(stale).required;
        let lock: Lock = recorded(self.store, hash, store::LOCK_JSON)?;
        let eff = Effective {
            name: stale.name.clone(),
            max_age_s: stale.max_age_s,
            keep: match stale.artifacts.mem.tiers.disk {
                Some(_) => Keep::HotAndDisk,
                None => Keep::Hot,
            },
            fail_on_log: regex::RegexSet::empty(),
            layers: !layers::layering(stale).is_some_and(|l| l.is_disabled()),
        };
        let mut timings = BTreeMap::new();
        let p = self.prepare(&r, &lock, &eff, Reuse::Yes, &mut timings, progress)?;
        Ok(Built {
            manifest: p.manifest,
            cached: p.cached,
            bake_cached: p.bake_cached,
            lock,
            lock_changed: false,
            downloads: 0,
            disk: p.disk,
            timings_ms: timings,
            bases: p.bases,
        })
    }

    /// A resolved recipe's snapshot: an identical eligible one (as `reuse` says), else one made of a
    /// base ([`layered`]), else baked (or from the bake cache) and taken.
    fn prepare(
        &self,
        r: &ResolvedRecipe,
        lock: &Lock,
        eff: &Effective,
        reuse: Reuse,
        timings: &mut BTreeMap<String, f64>,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> Result<Prepared> {
        let fp = fingerprint(r, self.host);
        let fp_hash = fp.hash()?;
        // Cached prepare: an identical, eligible, restorable snapshot with this name and life.
        let cached = if reuse == Reuse::No {
            None
        } else {
            self.cached(r, &fp_hash, eff)?
        };
        if let Some(mut m) = cached {
            progress(BuildPhase::Commit, format!("cached: {}", m.id));
            snapshots::mark_built(self.store, &m.id);
            // Whoever rebuilds it reads there whether it is to be whole, and to have the warmup join, as was asked
            // for last.
            let is_disabled = layers::layering(&m).is_some_and(|l| l.is_disabled());
            if is_disabled == eff.layers {
                m = snapshots::amend(self.store, &m.id, |m| match eff.layers {
                    true => drop(m.extra.remove(layers::LAYERING)),
                    false => m.extra.extend(Layers::disabled(r)),
                })?;
            }
            let mut joined = warmup_join::said(&m);
            if joined.required != r.snapshot.warmup_join_required {
                joined.required = r.snapshot.warmup_join_required;
                m = snapshots::amend(self.store, &m.id, |m| warmup_join::say(&mut m.extra, &joined))?;
            }
            let want_disk = eff.keep == Keep::HotAndDisk && !snapshots::disk_ready(&m);
            let disk = if want_disk && self.defer_disk_tier {
                // Pending already (being written), or marked now for the caller to write.
                if !snapshots::disk_pending(&m) {
                    m = snapshots::amend(self.store, &m.id, |m| {
                        if !snapshots::disk_ready(m) && !snapshots::disk_pending(m) {
                            snapshots::mark_disk_pending(m);
                        }
                    })?;
                }
                None
            } else if want_disk {
                // It was built `--store memory`; this build asks for durability.
                let hot = m.artifacts.mem.tiers.hot.as_ref().map(|h| PathBuf::from(&h.path));
                let hot = hot.ok_or_else(|| PropelError::Internal(format!("{} has no memory tier", m.id)))?;
                Some(snapshots::write_disk_tier(self.store, &mut m, &hot)?)
            } else {
                None
            };
            return Ok(Prepared {
                manifest: m,
                disk,
                cached: true,
                bake_cached: true,
                bases: None,
            });
        }
        if reuse == Reuse::OrSayWhyNot
            && let Some(why) = self.why_again(r, eff)?
        {
            progress(BuildPhase::Resolve, format!("{BUILDING_AGAIN}{why}"));
        }
        boot::stop_checkpoint("before the bake")?;
        let mut layers = self.layers(r, lock, eff, reuse == Reuse::No, timings, progress)?;
        if let Some((mut manifest, disk)) = self.layered(r, &fp, eff, &mut layers, timings, progress)? {
            return Ok(Prepared {
                bases: self.built(layers, r, lock, eff, &mut manifest),
                manifest,
                disk,
                cached: false,
                bake_cached: true,
            });
        }
        let (image, bake_cached) = self.image(r, false, timings, progress)?;
        boot::stop_checkpoint("before the snapshot boot")?;
        // 3–10.
        let mut marks = layers.marks();
        let (subject, visit) = self.start(r, &image, eff, None, timings, progress)?;
        marks.extend(joined(r, &visit, None, progress));
        layers.visit = visit;
        let ready = self.prep(r, &subject, PREP_TIMEOUT, timings, progress);
        ready.map_err(|e| subject.explained(e))?;
        self.see_how_they_ran(&mut layers, &subject, timings);
        let (mut manifest, disk) = self.take(r, fp, subject, eff, marks, timings, progress)?;
        Ok(Prepared {
            bases: self.built(layers, r, lock, eff, &mut manifest),
            manifest,
            disk,
            cached: false,
            bake_cached,
        })
    }

    fn record_recipe(&self, r: &ResolvedRecipe, lock: &Lock) -> Result<()> {
        let dir = self.store.recipe_dir(&r.recipe_hash());
        crate::fsx::write_atomic(&dir.join(store::RECIPE_JSON), &r.canonical_json(), 0o644)?;
        crate::fsx::write_json(&dir.join(store::LOCK_JSON), lock, 0o644)
    }

    /// Why a build finds no cached snapshot although one has its name (the last one built, never a
    /// checkpoint): what about it changed. `None` when nothing has that name, so the first build
    /// says nothing.
    fn why_again(&self, r: &ResolvedRecipe, eff: &Effective) -> Result<Option<String>> {
        let Some(name) = &eff.name else {
            return Ok(None);
        };
        let named = snapshots::list(self.store)?
            .into_iter()
            .filter_map(snapshots::Entry::ok)
            .filter(|m| m.name.as_ref() == Some(name) && !crate::checkpoint::is_checkpoint(m));
        Ok(snapshots::by_last_built(self.store, named).pop().map(|m| {
            let reasons = crate::eligibility::check(&m, self.host, Timestamp::now(), &FsProbe).reasons;
            let about = |fields: &[&str]| {
                reasons
                    .iter()
                    .any(|r| fields.iter().any(|f| r.field.starts_with(f)))
            };
            let why = if about(&["fingerprint.vmm", "fingerprint.assets_hash"]) {
                "was built by another version of the Propel runtime"
            } else if about(&[
                "fingerprint.host_kernel",
                "fingerprint.cpu_fingerprint",
                "fingerprint.arch",
            ]) {
                "was built on another kernel or CPU"
            } else if about(&["expires_at"]) {
                "expired"
            } else if !reasons.is_empty() {
                "can't be restored any more"
            } else if m.fingerprint.recipe_hash != r.recipe_hash() {
                "was built from another recipe, or from other versions of what it names"
            } else if !eff.layers && layers::is_layered(&m) {
                "got plugins while its server ran already"
            } else if lacks_the_join(r, &m) {
                "was made without the warmup join, which the recipe asks for"
            } else {
                "was built with another max_age"
            };
            format!("the snapshot {name:?} {why}")
        }))
    }

    /// The newest ready snapshot with this fingerprint, name and `max_age_s` that is eligible
    /// here and restorable, never a checkpoint nor a base; a layered one only if `eff` allows for it, and one made
    /// without the warmup join only if `r` doesn't ask for that.
    fn cached(&self, r: &ResolvedRecipe, fp_hash: &Digest, eff: &Effective) -> Result<Option<Manifest>> {
        let now = Timestamp::now();
        Ok(snapshots::list(self.store)?
            .into_iter()
            .filter_map(snapshots::Entry::ok)
            .filter(|m| m.fingerprint_hash == *fp_hash && m.state == SnapshotState::Ready)
            .filter(|m| m.name == eff.name && m.max_age_s == eff.max_age_s)
            // A checkpoint shares its parent's fingerprint, but its RAM is mid-game.
            .filter(|m| !crate::checkpoint::is_checkpoint(m))
            // A base goes when it isn't used, and nobody is told of it.
            .filter(|m| !layers::is_base(m) && (eff.layers || !layers::is_layered(m)))
            .filter(|m| !lacks_the_join(r, m))
            .filter(|m| crate::eligibility::check(m, self.host, now, &FsProbe).is_eligible())
            .min_by(snapshots::newest_first))
    }

    /// §5.4 steps 2–3: the server image, from the bake cache or made now ([`ImagePlan`]). A
    /// per-key lock makes concurrent builds of one recipe make it once: the second waits, then
    /// finds it cached. `of_base`: it goes to other stores with what is made of it, so it is another
    /// recipe's image there, and is never taken for one ([`Store::base_image`]).
    fn image(
        &self,
        r: &ResolvedRecipe,
        of_base: bool,
        timings: &mut BTreeMap<String, f64>,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> Result<(BakedImage, bool)> {
        let mut plan = self.plan(r, timings, progress);
        if of_base {
            plan.of_base = true;
            plan.key = Digest::of(format!("{} of a base", plan.key).as_bytes());
        }
        let key = plan.key;
        let t = Instant::now();
        let lock_path = self.store.bake_lock(&key);
        let _bake_lock = match crate::fsx::try_lock_file(&lock_path)? {
            Some(l) => l,
            None => {
                progress(
                    BuildPhase::Bake,
                    format!("waiting for another build baking image {}", key.short()),
                );
                // Held through that build's wait for room too: a cancel or a stop ends this wait.
                crate::fsx::lock_file_polled(
                    &lock_path,
                    crate::fsx::LockKind::Exclusive,
                    boot::stop_requested,
                )?
                .ok_or_else(|| boot::stopped("while waiting for another build's bake"))?
            }
        };
        if let Some((path, meta)) = self.cached_image(&plan) {
            progress(BuildPhase::Bake, format!("cached image {}", key.short()));
            return Ok((
                BakedImage {
                    path,
                    meta,
                    kind: plan.kind,
                    direct: plan.patched.is_some(),
                },
                true,
            ));
        }
        let image = match plan.kind {
            ImageKind::FirstStart => {
                let i = self.first_start_image(r, &plan, progress)?;
                timings.insert("image".to_owned(), ms_since(t));
                i
            }
            ImageKind::Baked => {
                let i = self.bake(r, &plan, progress)?;
                timings.insert("bake".to_owned(), ms_since(t));
                i
            }
        };
        Ok((image, false))
    }

    /// How this build makes its image: a Paper-family server whose Paperclip patches cleanly
    /// starts directly, and goes single-boot unless [`single_boot_refusal`]; anything else is
    /// baked the classic way. Never fails: whatever can't be used is reported and left out.
    fn plan(
        &self,
        r: &ResolvedRecipe,
        timings: &mut BTreeMap<String, f64>,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> ImagePlan {
        let mut launch = r.launch_config();
        let patched = self.patched(r, timings, progress);
        if let Some(p) = &patched {
            if p.native_access {
                // What the Paperclip's manifest grants a `-jar` start.
                launch.java.args.push("--enable-native-access=ALL-UNNAMED".into());
            }
            launch.java.direct = Some(DirectLaunch {
                main_class: p.main_class.clone(),
                classpath: p.classpath.clone(),
            });
        }
        let kind = match (&patched, single_boot_refusal(r)) {
            (Some(_), None) => ImageKind::FirstStart,
            (Some(_), Some(why)) => {
                progress(BuildPhase::Bake, format!("baking: {why}"));
                ImageKind::Baked
            }
            (None, _) => ImageKind::Baked,
        };
        let world = match world::eligible(self.store, r) {
            Err(why) => WorldPlan::Off(why),
            Ok(plugins) => {
                let key = world::key(r, &self.host.assets_hash);
                match world::usable(self.store, &key, &plugins) {
                    Some(record) => WorldPlan::Stage { key, record, plugins },
                    None if kind == ImageKind::FirstStart => {
                        WorldPlan::Off("a single-boot build keeps its world in RAM".into())
                    }
                    None => WorldPlan::Save { key, plugins },
                }
            }
        };
        let key = r.bake_key_with(&self.host.assets_hash, &launch, kind);
        ImagePlan {
            launch,
            patched,
            kind,
            world,
            key,
            of_base: false,
        }
    }

    /// The patched tree of a Paper-family server's Paperclip ([`crate::paperclip`]), patched
    /// now unless cached; `None` (reported) when it isn't a Paperclip, its vanilla jar isn't one
    /// of the recipe's inputs, or anything about it is unexpected.
    fn patched(
        &self,
        r: &ResolvedRecipe,
        timings: &mut BTreeMap<String, f64>,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> Option<crate::paperclip::Record> {
        if !r.server.kind.paper_family() {
            return None;
        }
        let title = r.server.kind.title();
        let classic = |why: String| format!("direct launch unavailable ({why}): Paperclip starts {title}");
        let server = r.server.sha256;
        let ctx = match crate::jar::download_context(&self.store.blob(&server)) {
            Ok(Some(c)) => c,
            Ok(None) => {
                progress(BuildPhase::Bake, classic("not a Paperclip".into()));
                return None;
            }
            Err(e) => {
                progress(BuildPhase::Bake, classic(e));
                return None;
            }
        };
        let seeded = r.server.vanilla == Some(ctx.sha256)
            || r.artifacts
                .iter()
                .any(|a| a.role == ArtifactRole::Seed && a.sha256 == ctx.sha256);
        if !seeded || !self.store.blob(&ctx.sha256).is_file() {
            progress(
                BuildPhase::Bake,
                classic(format!("its vanilla jar sha256:{} isn't seeded", ctx.sha256)),
            );
            return None;
        }
        let t = Instant::now();
        match crate::paperclip::ensure(self.store, server, ctx.sha256) {
            Ok((rec, cached)) => {
                if cached {
                    progress(
                        BuildPhase::Bake,
                        format!("patched {title} cached (direct launch)"),
                    );
                } else {
                    timings.insert("patch".to_owned(), ms_since(t));
                    progress(
                        BuildPhase::Bake,
                        format!(
                            "patched {title} once ({} files, {:.1} s): direct launch",
                            rec.files.len(),
                            t.elapsed().as_secs_f64()
                        ),
                    );
                }
                Some(rec)
            }
            Err(e) => {
                progress(BuildPhase::Bake, classic(e));
                None
            }
        }
    }

    fn cached_image(&self, plan: &ImagePlan) -> Option<(PathBuf, ImageMeta)> {
        let meta = std::fs::read(self.store.image_meta(&plan.key)).ok()?;
        let meta: ImageMeta = serde_json::from_slice(&meta).ok()?;
        let path = self.image_path(plan, &meta);
        let len = std::fs::metadata(&path).ok()?.len();
        (len == meta.bytes).then_some((path, meta))
    }

    fn image_path(&self, plan: &ImagePlan, image: &ImageMeta) -> PathBuf {
        match plan.of_base {
            true => self.store.base_image(&image.sha256),
            false => self.store.image(&plan.key),
        }
    }

    /// Room for a build VM's `parts` ([`HotEnv::room`]) through [`Builder::admission`]: a wait
    /// for it is reported in `phase`.
    fn room(
        &self,
        parts: &[u64],
        phase: BuildPhase,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> Result<Vec<snapshots::hot::Hold>> {
        let mut room = || self.hot_env.room(parts, crate::instance::RamUse::Build);
        self.admitted(&mut room, phase, progress)
    }

    /// `room` through [`Builder::admission`] (asked again after a wait), reported in `phase`.
    fn admitted(
        &self,
        room: &mut dyn FnMut() -> Result<Vec<snapshots::hot::Hold>>,
        phase: BuildPhase,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> Result<Vec<snapshots::hot::Hold>> {
        match self.admission {
            Some(a) => a.admit(room, &mut |line| progress(phase, line)),
            None => room(),
        }
    }

    /// What tells `room` which VM fills it, as that VM starts: from then on other admissions count
    /// what the VM has taken as used, and only the rest as promised.
    fn fills(&self, room: Option<&snapshots::hot::Hold>) -> Started {
        let Some(room) = room else {
            return Started::default();
        };
        let (filler, bytes, backend) = (room.filler(), room.ram(), self.hv.backend());
        Started::new(move |pid| {
            filler.tell(Some(crate::instance::Reservation::of_build_vm(
                backend, bytes, pid,
            )));
        })
    }

    /// Admits the snapshot VM of `mem` bytes and the dump of its memory ([`crate::staging::admit`]):
    /// the VM's room, the dump's while it still has to be held, and where it goes.
    fn admit_snapshot_vm(
        &self,
        op: &str,
        mem: u64,
        eff: &Effective,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> Result<(Option<snapshots::hot::Hold>, Option<snapshots::hot::Hold>, Staged)> {
        let of = DumpOf::Build {
            // Nobody waits for a base: where there is no room for its dump, there is none for it.
            disk: crate::staging::disk_for(&self.hot_kind, snapshots::hot::mapped())
                && eff.keep != Keep::Disk,
        };
        // The holds pass through the admission (which wraps them); the place stays here.
        let mut staged = None;
        let mut attempt = || {
            let a = crate::staging::admit(&mut SnapshotVm { b: self, op, mem }, of, mem)?;
            staged = Some(a.staged);
            Ok(a.vm.into_iter().chain(a.copy).collect())
        };
        let mut holds = self
            .admitted(&mut attempt, BuildPhase::Boot, progress)?
            .into_iter();
        let staged = staged.ok_or_else(|| PropelError::internal("admitted without a staging place"))?;
        if staged.for_want_of_ram() {
            progress(BuildPhase::Boot, crate::staging::ON_DISK.into());
        }
        Ok((holds.next(), holds.next(), staged))
    }

    /// Packs the staged server dir into `images/.tmp-<op>.ext4` (2 GiB of sparse scratch room
    /// for a bake's writes).
    fn pack(
        &self,
        r: &ResolvedRecipe,
        plan: &ImagePlan,
        op: &str,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> Result<(PathBuf, RemoveOnDrop, u64)> {
        let staging = self.store.shm_staging(op).join("server");
        let _staging_guard = RemoveOnDrop::new(self.store.shm_staging(op));
        progress(BuildPhase::Bake, "assembling the server directory".into());
        stage_image_dir(self.store, r, plan, &staging)?;
        boot::check_server_dir(&staging, &plan.launch)?;
        let images = self.store.images_dir();
        std::fs::create_dir_all(&images).map_err(|e| PropelError::io("create", &images, e))?;
        let tmp = self.store.image_tmp(op);
        let tmp_guard = RemoveOnDrop::new(&tmp);
        let mib = boot::image_mib(crate::assets::rootfs::tree_bytes(&staging)?, GuestMode::Bake);
        self.images.pack(&staging, &tmp, mib)?;
        Ok((tmp, tmp_guard, mib))
    }

    /// shrink → hash → publish it in `images/` ([`Builder::image_path`], 0444), then its record (whose
    /// presence means the image is complete).
    fn publish_image(&self, plan: &ImagePlan, tmp: &Path, tmp_guard: RemoveOnDrop) -> Result<BakedImage> {
        let bytes = self.images.shrink(tmp, IMAGE_SLACK_MIB)?;
        let sha256 = sha256_file(tmp).map_err(|e| PropelError::io("read", tmp, e))?;
        let meta = ImageMeta { bytes, sha256 };
        let path = self.image_path(plan, &meta);
        crate::fsx::publish(tmp, &path, 0o444)?;
        tmp_guard.disarm();
        crate::fsx::write_json(&self.store.image_meta(&plan.key), &meta, 0o444)?;
        Ok(BakedImage {
            path,
            meta,
            kind: plan.kind,
            direct: plan.patched.is_some(),
        })
    }

    /// A single-boot image: the server dir as staged, never started (no bake boot).
    fn first_start_image(
        &self,
        r: &ResolvedRecipe,
        plan: &ImagePlan,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> Result<BakedImage> {
        let op = store::op_id();
        let (tmp, tmp_guard, _) = self.pack(r, plan, &op, progress)?;
        if let WorldPlan::Stage { record, .. } = &plan.world {
            progress(BuildPhase::Bake, staged_world_line(record));
        }
        progress(
            BuildPhase::Bake,
            format!(
                "single boot: no bake; {} starts for the first time in the snapshot boot",
                r.server.kind.title()
            ),
        );
        self.publish_image(plan, &tmp, tmp_guard)
    }

    /// [`Builder::bake_once`]. A world that is cached is joined once first (`warmup_join`), so its chunks are
    /// generated and saved with it: every later warmup join finds them on disk. If that join fails and nobody knows
    /// what it left, the bake starts over without one.
    fn bake(
        &self,
        r: &ResolvedRecipe,
        plan: &ImagePlan,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> Result<BakedImage> {
        let prejoin = matches!(plan.world, WorldPlan::Save { .. }) && r.snapshot.warmup_join;
        if let Some(image) = self.bake_once(r, plan, prejoin, progress)? {
            return Ok(image);
        }
        progress(
            BuildPhase::Bake,
            "baking again without the warmup join, which may have left something".into(),
        );
        self.bake_once(r, plan, false, progress)?
            .ok_or_else(|| PropelError::internal("a bake that nobody joined was given up"))
    }

    /// stage → `mke2fs` → bake boot (rw drive; egress `nat` unless the server needs nothing) →
    /// fsck → (Fabric: verify) → (cache its world) → shrink → hash → publish. `None`: a `prejoin` left the server
    /// in doubt ([`warmup_join::Miss::is_clean`]).
    fn bake_once(
        &self,
        r: &ResolvedRecipe,
        plan: &ImagePlan,
        prejoin: bool,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> Result<Option<BakedImage>> {
        let op = store::op_id();
        let (tmp, tmp_guard, mib) = self.pack(r, plan, &op, progress)?;
        let launch = &plan.launch;
        let bake_egress = LaunchEgress::for_mode(GuestMode::Bake, &launch.network);
        let title = r.server.kind.title();
        match &plan.world {
            WorldPlan::Stage { record, .. } => progress(BuildPhase::Bake, staged_world_line(record)),
            WorldPlan::Off(why) if r.server.kind.paper_family() => {
                progress(BuildPhase::Bake, format!("base world not cached: {why}"))
            }
            WorldPlan::Off(_) => {}
            WorldPlan::Save { .. } => {}
        }
        // The boot's RAM is held against every other admission until it is gone. Hugepages nothing
        // needs go back only when it is short without them ([`HotEnv::room`]).
        let room = self.room(&[u64::from(r.vm.memory_mib) << 20], BuildPhase::Bake, progress)?;
        progress(
            BuildPhase::Bake,
            format!(
                "baking ({}; egress {}; {mib} MiB scratch image)",
                match r.server.kind {
                    ServerType::Fabric => "Fabric's launcher downloads the game".to_owned(),
                    ServerType::Velocity => "Velocity writes its defaults".to_owned(),
                    ref k if k.paper_family() && plan.patched.is_some() => {
                        format!("{title} starts directly, patched")
                    }
                    ref k if k.paper_family() && r.bake_offline() => {
                        "Paperclip patches the seeded vanilla jar".to_owned()
                    }
                    _ => format!("{title} starts once"),
                },
                if bake_egress == LaunchEgress::Nat {
                    "nat"
                } else {
                    "none"
                },
            ),
        );
        let mut visit = Visit::None;
        let report = {
            // The bake says what slows it down through one, and the pre-join what it does through the other.
            let progress = std::cell::RefCell::new(&mut *progress);
            let mut note = |line| progress.borrow_mut()(BuildPhase::Bake, line);
            let visit = &mut visit;
            let mut during = |h: &crate::vm::VmHandle| -> Result<()> {
                if !prejoin {
                    return Ok(());
                }
                boot::stop_checkpoint("before the bake's pre-join")?;
                let (mut ctl, _) = Control::connect(&h.vsock(), CONTROL_TIMEOUT)?;
                *visit = warmup_join::before_bake_ends(warmup_join::Host {
                    vm: h,
                    ctl: &mut ctl,
                    recipe: r,
                    progress: &mut *progress.borrow_mut(),
                })?;
                match &visit {
                    Visit::Failed(miss) if !miss.is_clean => {
                        Err(PropelError::internal("the warmup join left the server in doubt"))
                    }
                    _ => Ok(()),
                }
            };
            self.hv.bake(
                &VmSpec {
                    id: format!("{BAKE_VM}{}", store::op_suffix(&op)),
                    server_image: tmp.clone(),
                    vcpus: r.vm.vcpus,
                    mem_mib: r.vm.memory_mib,
                    // Only its disk is kept.
                    fast_boot: true,
                    egress: bake_egress,
                    extra_ports: Vec::new(),
                    ready: ready_of(r)?,
                    ready_timeout: READY_TIMEOUT,
                    fail_on_log: regex::RegexSet::empty(),
                    started: self.fills(room.first()),
                },
                &mut note,
                &mut during,
            )
        };
        drop(room);
        let report = match (report, &visit) {
            (Err(_), Visit::Failed(miss)) if !miss.is_clean => {
                boot::stop_checkpoint("during the bake")?;
                miss.log("the bake that starts over");
                return Ok(None);
            }
            (report, _) => report?,
        };
        progress(
            BuildPhase::Bake,
            format!(
                "baked: {title} {}, exit {}",
                match report.paper_done_secs {
                    Some(s) => format!("Done in {s:.1} s"),
                    None => format!("up in {:.1} s", report.boot_ms / 1e3),
                },
                report.paper_exit_code
            ),
        );
        if report.paper_exit_code != 0 {
            // A Paper that stopped by itself (a plugin crash, OOM) left a world to never cache.
            let message = format!(
                "{title} exited {} during the bake instead of at Propel's `{}`",
                report.paper_exit_code,
                launch.server.stop_command()
            );
            return Err(boot::failure_after(message, report.log_tail, &report.server_log));
        }
        boot::stop_checkpoint("after the bake")?;
        self.images.fsck(&tmp)?;
        if r.server.kind == ServerType::Fabric {
            progress(
                BuildPhase::Bake,
                "verifying what Fabric's launcher downloaded".into(),
            );
            let out = self.store.shm_staging(&op).join("verify");
            let _out_guard = RemoveOnDrop::new(self.store.shm_staging(&op));
            for dir in [".fabric", "libraries", "versions"] {
                self.images.extract(&tmp, dir, &out)?;
            }
            verify_fabric(self.store, r, &out).inspect_err(|_| {
                // What the store recorded for this build may be what failed: ask again next time.
                let s = &r.server;
                let key = crate::resolve::known::key(
                    &s.kind,
                    &s.version,
                    None,
                    s.loader.as_deref(),
                    s.installer.as_deref(),
                );
                if let Some(key) = key {
                    crate::resolve::known::forget(self.store, &key);
                }
            })?;
        }
        if let WorldPlan::Save { key, plugins } = &plan.world {
            let scratch = self.store.shm_staging(&op).join("world");
            let _lock = crate::fsx::lock_file(&self.store.world_lock(key))?;
            match world::save(
                self.store,
                self.images,
                &tmp,
                &scratch,
                key,
                r,
                plugins,
                matches!(visit, Visit::Made),
            ) {
                Ok(Some(rec)) => progress(
                    BuildPhase::Bake,
                    format!(
                        "cached the base world ({} KiB{})",
                        rec.bytes >> 10,
                        if rec.prejoined { ", pre-joined" } else { "" }
                    ),
                ),
                Ok(None) => {}
                // The image is good either way: the next build generates the world again.
                Err(e) => progress(BuildPhase::Bake, format!("base world not cached: {e}")),
            }
            let _ = crate::fsx::remove_any(&self.store.shm_staging(&op));
        }
        self.publish_image(plan, &tmp, tmp_guard).map(Some)
    }

    /// §5.4 steps 4–6: a server of `image` that is warm and has settled. `without`: why no player is to join it. If
    /// one does in vain and nobody knows what that left, the server is started again and joined by nobody.
    fn start(
        &self,
        r: &ResolvedRecipe,
        image: &BakedImage,
        eff: &Effective,
        without: Option<&str>,
        timings: &mut BTreeMap<String, f64>,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> Result<(Subject, Visit)> {
        let mut subject = self.boot(r, image, eff, timings, progress)?;
        let visit = self
            .warm(r, &subject, without, timings, progress)
            .map_err(|e| subject.explained(e))?;
        if let Visit::Failed(miss) = &visit
            && !miss.is_clean
        {
            drop(subject);
            miss.log("the server that is started again");
            progress(
                BuildPhase::Boot,
                "starting the server again without the warmup join, which may have left something".into(),
            );
            boot::stop_checkpoint("before the snapshot boot")?;
            subject = self.boot(r, image, eff, timings, progress)?;
            subject.joined_before = miss.log_tail().to_vec();
            self.warm(r, &subject, Some(&miss.why), timings, progress)
                .map_err(|e| subject.explained(e))?;
        }
        let is_missed = without.is_some() || matches!(visit, Visit::Failed(_));
        self.settle(r, &subject, is_missed, timings, progress)?;
        Ok((subject, visit))
    }

    /// §5.4 step 4: the snapshot VM, booted from `image`.
    fn boot(
        &self,
        r: &ResolvedRecipe,
        image: &BakedImage,
        eff: &Effective,
        timings: &mut BTreeMap<String, f64>,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> Result<Subject> {
        let op = store::op_id();
        let t_critical = Instant::now();

        // 3. boot
        // The VM's RAM (and its vmstate's), held until its hot tier takes it over, and the tmpfs copy
        // of it, held until that shows in `MemAvailable` itself.
        // Hugepages that nothing holds stay in the pool when all this fits beside them: the hot
        // tier takes them, and growing them anew takes the kernel over a second for 2 GiB.
        let mem_bytes = u64::from(r.vm.memory_mib) << 20;
        let (room, copy_room, staged) = self.admit_snapshot_vm(&op, mem_bytes, eff, progress)?;
        progress(BuildPhase::Boot, "booting the snapshot VM".into());
        let spec = VmSpec {
            id: format!("{SNAPSHOT_VM}{}", store::op_suffix(&op)),
            server_image: image.path.clone(),
            vcpus: r.vm.vcpus,
            mem_mib: r.vm.memory_mib,
            fast_boot: !r.snapshot.prep,
            egress: r.launch_config().network.egress,
            extra_ports: r.network.ports.clone(),
            ready: ready_of(r)?,
            ready_timeout: READY_TIMEOUT,
            fail_on_log: eff.fail_on_log.clone(),
            started: self.fills(room.as_ref()),
        };
        let vm = self
            .hv
            .boot(&spec, &mut |line| progress(BuildPhase::Boot, line))?;
        let h = vm.handle().clone();
        timings.insert("boot_to_ready".to_owned(), h.boot_ms);
        progress(
            BuildPhase::Boot,
            format!(
                "ready in {:.1} s{}",
                h.boot_ms / 1e3,
                h.paper_done_secs.map_or_else(String::new, |s| format!(
                    " ({} Done {s:.1} s)",
                    r.server.kind.title()
                ))
            ),
        );
        let subject = Subject {
            allocating: None,
            vm,
            _instance: RemoveOnDrop::new(&h.dir),
            staged,
            copy_room,
            room,
            op,
            t_critical,
            image: image.clone(),
            loaded: None,
            _base: None,
            joined_before: Vec::new(),
        };
        Ok(self.stage_ahead(subject, mem_bytes, eff.keep))
    }

    /// Allocates the dump's file in RAM while the server warms up and settles (the VM's RAM and this
    /// copy are held already), on the 2 MiB-page tmpfs when it is copied into hugetlbfs; one on disk is
    /// allocated since it was admitted.
    fn stage_ahead(&self, mut s: Subject, mem_bytes: u64, keep: Keep) -> Subject {
        let is_ahead =
            self.hv.backend() != propel_proto::api::BackendId::Gvisor && !s.staged.dir().is_on_disk();
        s.allocating = is_ahead.then(|| {
            self.hot_env
                .stage_ahead(s.staged.dir(), mem_bytes, s.copy_room.take(), keep != Keep::Disk)
        });
        s
    }

    /// §5.4 step 5: the recipe's warmup lines and a player's join, for the subject's server. `without`: why there is
    /// to be no join. What fails here is what the server does, plugins and all.
    fn warm(
        &self,
        r: &ResolvedRecipe,
        subject: &Subject,
        without: Option<&str>,
        timings: &mut BTreeMap<String, f64>,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> Result<Visit> {
        let h = subject.vm.handle();
        let t = Instant::now();
        for (i, w) in r.snapshot.warmup.iter().enumerate() {
            boot::stop_checkpoint("during the warmup")?;
            progress(
                BuildPhase::Warmup,
                format!("[{}/{}] {}", i + 1, r.snapshot.warmup.len(), w.line),
            );
            let expect = w
                .expect
                .as_deref()
                .map(regex::Regex::new)
                .transpose()
                .map_err(|e| {
                    PropelError::recipe_invalid(None, format!("snapshot.warmup[{i}].expect: {e}"))
                })?;
            crate::vsock::console_exec(
                &h.vsock(),
                &w.line,
                expect.as_ref(),
                WARMUP_IDLE,
                Duration::from_millis(w.timeout_ms),
            )?;
        }
        timings.insert("warmup".to_owned(), ms_since(t));
        if !r.snapshot.warmup_join || without.is_some() {
            return Ok(Visit::None);
        }
        boot::stop_checkpoint("before the warmup join")?;
        let (mut ctl, _) = Control::connect(&h.vsock(), CONTROL_TIMEOUT)?;
        let host = warmup_join::Host {
            vm: h,
            ctl: &mut ctl,
            recipe: r,
            progress,
        };
        warmup_join::before_snapshot(host, timings)
    }

    /// §5.4 step 6: what the subject's server still does after its start and the warmup is over before the snapshot.
    /// `is_missed`: it lacks the join that the recipe's `settle` may count on, so it gets the time of one without.
    fn settle(
        &self,
        r: &ResolvedRecipe,
        subject: &Subject,
        is_missed: bool,
        timings: &mut BTreeMap<String, f64>,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> Result<()> {
        let still = subject.loaded.as_ref().map(Loaded::has_to_settle_for);
        let least = if is_missed { UNVISITED } else { Duration::ZERO };
        let settle = Duration::from_millis(r.snapshot.settle_ms)
            .max(still.unwrap_or_default())
            .max(least);
        progress(BuildPhase::Settle, format!("settling {} s", settle.as_secs_f64()));
        let t = Instant::now();
        sleep_checked(settle)?;
        timings.insert("settle".to_owned(), ms_since(t));
        Ok(())
    }

    /// Has the subject's guest do what makes its memory small, or its restores quick, `within` that time.
    fn prep(
        &self,
        r: &ResolvedRecipe,
        subject: &Subject,
        within: Duration,
        timings: &mut BTreeMap<String, f64>,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> Result<()> {
        let (mut ctl, _) = Control::connect(&subject.vm.handle().vsock(), CONTROL_TIMEOUT)?;
        if self.collects(r) {
            boot::stop_checkpoint("before prep")?;
            progress(BuildPhase::Prep, "GC.run + drop_caches".into());
            let t = Instant::now();
            let done = ctl.call::<PrepResult>(crate::vm::prep(self.hv.backend()), within);
            let p = done.map_err(|e| match e {
                PropelError::Timeout { .. } => {
                    PropelError::timeout("the server's garbage collection", t.elapsed())
                }
                e => e,
            })?;
            timings.insert("prep".to_owned(), ms_since(t));
            timings.insert("prep_gc".to_owned(), p.gc_ms as f64);
            timings.insert("prep_drop_caches".to_owned(), p.drop_ms as f64);
        } else if let Err(e) = ctl.call::<RenewRandomResult>(Op::RenewRandom, RENEW_TIMEOUT) {
            // `prep` rehearses the renewal that each restore waits for; here nothing else has. A
            // server without it only answers its first one slower.
            crate::logln!("build {}: no rehearsal of renew_random: {e}", subject.op);
        }
        Ok(())
    }

    /// Whether the server of `r` is made small before its snapshot.
    fn collects(&self, r: &ResolvedRecipe) -> bool {
        r.snapshot.prep && self.hv.backend() != propel_proto::api::BackendId::Gvisor
    }

    /// Asks the guest `h` with the server of `r`, whose CPUs stop next, for what goes with its snapshot.
    fn last_words(
        &self,
        r: &ResolvedRecipe,
        h: &crate::vm::VmHandle,
        mut loaded: Option<Loaded>,
    ) -> Result<LastWords> {
        let explained = |e| boot::explained(e, &h.dir);
        let (mut ctl, _) = Control::connect(&h.vsock(), CONTROL_TIMEOUT).map_err(explained)?;
        let mut paper_log = Vec::new();
        let log_end = ctl.drain_logs(0, CONTROL_TIMEOUT, |l| {
            let is_theirs = |loaded: &mut Loaded| loaded.log_offset.is_some_and(|at| l.offset >= at);
            if let Some(l) = loaded.take_if(is_theirs) {
                paper_log.push(l.boot_log_line());
            }
            paper_log.push(strip_ansi(&l.text));
            Ok(())
        });
        let log_end = log_end.map_err(explained)?;
        let health: HealthResult = ctl.call(Op::Health, CONTROL_TIMEOUT).map_err(explained)?;
        if health.java.state == JavaState::Exited {
            // Of a server that died of the collection, or as it settled.
            let code = health.java.exit_code.unwrap_or(-1);
            let message = format!("{} exited with {code} before the snapshot", r.server.kind.title());
            let e = boot::boot_failure(message, &h.dir, &paper_log);
            return Err(boot::explained_exit(e, &h.dir));
        }
        Ok(LastWords {
            paper_log,
            log_end,
            uptime_ms: health.uptime_ms,
            short: short_of_memory(&health.mem).filter(|_| self.collects(r)),
        })
    }

    /// §5.4 steps 7–11: makes the snapshot of the subject's server, which is all [prepared](Self::prep), with
    /// `marks` in its manifest. What fails here is the host's doing, or the guest's own: no plugin has a part in it.
    #[allow(clippy::too_many_arguments)]
    fn take(
        &self,
        r: &ResolvedRecipe,
        fingerprint: Fingerprint,
        subject: Subject,
        eff: &Effective,
        marks: Map<String, Value>,
        timings: &mut BTreeMap<String, f64>,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> Result<(Manifest, Option<DiskReport>)> {
        // Backwards, so that they go as the subject would.
        let Subject {
            image,
            t_critical,
            op,
            mut room,
            mut copy_room,
            staged,
            _instance,
            vm,
            allocating,
            loaded,
            _base,
            joined_before,
        } = subject;
        let id = store::snapshot_id();
        let h = vm.handle().clone();

        // Any failure kills the VM (the box drops).
        let last = self.last_words(r, &h, loaded);
        let last = last.map_err(|e| vm.memory_failure().unwrap_or(e))?;
        if let Some(short) = last.short {
            crate::logln!("build: snapshot {id}: {short}");
            progress(BuildPhase::Prep, short);
        }
        boot::stop_checkpoint("before the snapshot")?;

        // 7. snapshot: pause → snapshot_and_kill (the VM dies either way).
        progress(BuildPhase::Snapshot, "pause + snapshot/create".into());
        if let Some(s) = allocating {
            let t = Instant::now();
            copy_room = s.finish()?;
            timings.insert("stage".to_owned(), ms_since(t));
        }
        let paused = vm.pause()?;
        timings.insert("pause".to_owned(), paused.pause_ms());
        // Its hot tier takes the whole room over, so before the VM ends nothing fills it any more.
        let (files, _exited) = paused.snapshot_and_kill(staged.dir(), &mut || {
            if let Some(room) = &room {
                room.filler().tell(None);
            }
        })?;
        drop(copy_room);
        timings.insert("snapshot_create".to_owned(), files.create_ms);
        boot::stop_checkpoint("after the snapshot")?;

        // What is kept of the staging besides the memory, which a disk then frees once it is read.
        let commit = self.store.snapshot_staging(&op);
        let commit_guard = RemoveOnDrop::new(&commit);
        std::fs::create_dir_all(&commit).map_err(|e| PropelError::io("create", &commit, e))?;
        let vmstate = crate::staging::keep(&files.vmstate, &commit.join(store::VMSTATE))?;
        let pages_meta = match &files.pages_meta {
            Some(src) => Some(crate::staging::keep(
                src,
                &commit.join(crate::gvisor::PAGES_META_IMG),
            )?),
            None => None,
        };

        // 8. hot
        let dump = staged.dump(&files);
        let staged_on = dump.place();
        let mem_bytes = std::fs::metadata(dump.path())
            .map_err(|e| PropelError::io("read", dump.path(), e))?
            .len();
        let mut hot = None;
        if eff.keep != Keep::Disk {
            hot = Some(self.hot_tier(&id, dump, mem_bytes, room.take(), timings, progress)?);
            boot::stop_checkpoint("after the memory was kept")?;
        }
        // The VM is gone, and nothing takes its room over.
        drop(room);

        // 9. commit
        progress(BuildPhase::Commit, id.clone());
        let t = Instant::now();
        write_boot_log(
            &commit.join(store::BOOT_LOG),
            &last.paper_log,
            &h.dir,
            &joined_before,
        )?;
        timings.insert("critical_path".to_owned(), ms_since(t_critical));
        let mut m = new_manifest(Taken {
            r,
            id: id.clone(),
            eff,
            fingerprint,
            vmstate,
            rootfs: self.rootfs,
            image: &image,
            mem_bytes,
            nonzero_bytes: hot.as_ref().map_or(0, |h| h.nonzero_bytes),
            hot: hot.as_ref().map(|h| HotTier {
                kind: h.kind.clone(),
                path: h.path.to_string_lossy().into_owned(),
                extra: Map::new(),
            }),
            vm: &h,
            log_end: last.log_end,
            guest_uptime_ms: last.uptime_ms,
            timings,
        });
        m.stats.insert(crate::staging::STAT.to_owned(), json!(staged_on));
        if files.never_loaded > 0 {
            m.stats
                .insert("never_loaded_bytes".to_owned(), json!(files.never_loaded));
        }
        m.extra = marks;
        if let Some(d) = &pages_meta {
            m.artifacts.set_pages_meta(d);
        }
        // gVisor: no prep (its checkpoint copies out what the sandbox holds; the guest's page cache
        // is the host's).
        if self.hv.backend() == propel_proto::api::BackendId::Gvisor && r.snapshot.prep {
            m.stats.insert("prep_ms".to_owned(), Value::Null);
        }
        let mut disk = None;
        match eff.keep {
            Keep::Disk => {
                let cancel = boot::current_cancel();
                let dump = staged.dump(&files);
                let d = snapshots::stage_disk_tier(&commit, &mut m, &dump, &cancel, self.compress)?;
                timings.insert("disk_tier".to_owned(), d.ms);
                disk = Some(d);
            }
            Keep::HotAndDisk if self.defer_disk_tier => snapshots::mark_disk_pending(&mut m),
            Keep::Hot | Keep::HotAndDisk => {}
        }
        // Its blocks go now: nothing waits for the disk to write a dump that was read.
        drop(staged);
        m.seal()?;
        boot::stop_checkpoint("before the commit")?;
        snapshots::commit(self.store, &commit, &m)?;
        commit_guard.disarm();
        if let Some(hot) = &mut hot {
            hot.is_kept = true;
        }
        timings.insert("commit".to_owned(), ms_since(t));

        // 10. disk tier
        if let Some(hot) = hot.filter(|_| eff.keep == Keep::HotAndDisk && !self.defer_disk_tier) {
            progress(BuildPhase::Commit, "disk tier (zstd-1 per 2 MiB)".into());
            let d = snapshots::write_disk_tier(self.store, &mut m, &hot.path)?;
            timings.insert("disk_tier".to_owned(), d.ms);
            disk = Some(d);
        }
        Ok((m, disk))
    }

    /// The memory in `dump` as the hot tier of snapshot `id`, in the `room` its VM had. It goes with its
    /// guard, unless the snapshot is committed.
    fn hot_tier(
        &self,
        id: &str,
        dump: snapshots::hot::Dump<'_>,
        mem_bytes: u64,
        room: Option<snapshots::hot::Hold>,
        timings: &mut BTreeMap<String, f64>,
        progress: &mut dyn FnMut(BuildPhase, String),
    ) -> Result<HotGuard<'_>> {
        progress(
            BuildPhase::Hot,
            format!("{} MiB → {}", mem_bytes >> 20, self.hot_kind),
        );
        let mut instead = None;
        let hot = snapshots::hot::install_with(
            self.hot_env,
            &self.hot_kind,
            dump,
            &self.store.hot_path(&self.hot_kind, id),
            room,
            &mut |len, vm| {
                let mut create = || {
                    // Before it waits for anything: no memory that others give back makes 2 MiB pages.
                    let got = self.backing.first_or(self.backing.mode, &mut |on| {
                        let kind = match on == self.backing.mode {
                            true => self.hot_kind.clone(),
                            false => crate::backing::hot_kind(on),
                        };
                        let path = self.store.hot_path(&kind, id);
                        self.hot_env.create(&kind, &path, len, vm)
                    })?;
                    instead = got.instead;
                    Ok(got.it)
                };
                match self.admission {
                    Some(a) => a.hot(&mut create, &mut |line| progress(BuildPhase::Hot, line)),
                    None => create(),
                }
            },
        )?;
        timings.insert("hot_copy".to_owned(), hot.ms);
        timings.insert("hot_alloc".to_owned(), hot.alloc_ms);
        let guard = HotGuard {
            path: hot.path,
            nonzero_bytes: hot.nonzero_bytes,
            is_kept: false,
            kind: hot.kind,
            store: self.store,
            env: self.hot_env,
        };
        if let Some(why) = instead {
            let line = in_small_pages(&why, &guard.kind);
            crate::logln!("build: snapshot {id}: {line}");
            progress(BuildPhase::Hot, line);
        }
        Ok(guard)
    }
}

/// [`Builder::last_words`].
struct LastWords {
    /// The Paper log so far, for `boot.log` (the guard agent's report is in it).
    paper_log: Vec<String>,
    /// Its end, where a restored instance's log starts (`logs --from`).
    log_end: u64,
    /// The guest's CLOCK_MONOTONIC (≈ at the pause): a restore must not advance it by the downtime (spec §4.4).
    uptime_ms: u64,
    /// The [`SHORT_OF_MEMORY`] line, if it is.
    short: Option<String>,
}

/// What a build says whose snapshot isn't in 2 MiB pages, for want of which it is on `kind`: `why`.
fn in_small_pages(why: &str, kind: &HotKind) -> String {
    format!(
        "{why}, though it has the memory: the snapshot is in 4 KiB pages ({kind}); {}",
        crate::backing::IN_SMALL_PAGES
    )
}

/// What a snapshot's manifest is made of.
struct Taken<'a> {
    r: &'a ResolvedRecipe,
    id: String,
    eff: &'a Effective,
    fingerprint: Fingerprint,
    vmstate: FileDigest,
    rootfs: &'a InstalledFile,
    image: &'a BakedImage,
    mem_bytes: u64,
    nonzero_bytes: u64,
    hot: Option<HotTier>,
    vm: &'a crate::vm::VmHandle,
    /// The Paper log offset at the snapshot point.
    log_end: u64,
    /// The guest's monotonic uptime just before the pause.
    guest_uptime_ms: u64,
    timings: &'a BTreeMap<String, f64>,
}

/// The guest ports a snapshot of `r` exposes: the game port, then the recipe's extra ports.
fn guest_ports(r: &ResolvedRecipe) -> Vec<GuestPort> {
    let port = |guest, role| GuestPort {
        guest,
        proto: PortProto::Tcp,
        role,
        extra: Map::new(),
    };
    std::iter::once(port(GAME_PORT, Some(PortRole::Game)))
        .chain(r.network.ports.iter().map(|&p| port(p, None)))
        .collect()
}

/// The (unsealed) manifest of a just-taken snapshot.
fn new_manifest(t: Taken<'_>) -> Manifest {
    let created_at = Timestamp::now();
    let max_age_s = t.eff.max_age_s;
    let expires_at = created_at
        .checked_add(SignedDuration::from_secs(
            i64::try_from(max_age_s).unwrap_or(i64::MAX),
        ))
        .unwrap_or(Timestamp::MAX);
    let stats: BTreeMap<String, Value> = t
        .timings
        .iter()
        .map(|(k, v)| (format!("{k}_ms"), json!(v)))
        .chain([
            // Fabric's `Done (` times only the server thread, not the start: no Paper figure.
            (
                "paper_done_s".to_owned(),
                json!(
                    t.vm.paper_done_secs
                        .filter(|_| t.r.server.kind != ServerType::Fabric)
                ),
            ),
            ("slot".to_owned(), json!(t.vm.slot)),
            // How the image was made: `first_start` (single boot) or `baked`.
            (
                "image".to_owned(),
                json!(match t.image.kind {
                    ImageKind::FirstStart => "first_start",
                    ImageKind::Baked => "baked",
                }),
            ),
            ("direct_launch".to_owned(), json!(t.image.direct)),
            (SNAPSHOT_LOG_OFFSET.to_owned(), json!(t.log_end)),
            ("snapshot_guest_uptime_ms".to_owned(), json!(t.guest_uptime_ms)),
        ])
        .collect();
    let image = |role, path: &Path, sha256, bytes| ImageRef {
        role,
        path: path.to_string_lossy().into_owned(),
        sha256,
        bytes,
        extra: Map::new(),
    };
    let r = t.r;
    Manifest {
        schema: SNAPSHOT_SCHEMA.into(),
        id: t.id,
        name: t.eff.name.clone(),
        state: SnapshotState::Ready,
        created_at,
        max_age_s,
        expires_at,
        lifecycle: Lifecycle::Ephemeral,
        fingerprint: t.fingerprint,
        fingerprint_hash: Digest([0; 32]),
        artifacts: Artifacts {
            vmstate: t.vmstate,
            images: vec![
                image(ImageRole::Rootfs, &t.rootfs.path, t.rootfs.sha256, t.rootfs.bytes),
                image(
                    ImageRole::Server,
                    &t.image.path,
                    t.image.meta.sha256,
                    t.image.meta.bytes,
                ),
            ],
            mem: MemArtifact {
                bytes: t.mem_bytes,
                nonzero_bytes: t.nonzero_bytes,
                tiers: Tiers {
                    hot: t.hot,
                    disk: None,
                    remote: None,
                    extra: Map::new(),
                },
                extra: Map::new(),
            },
            extra: Map::new(),
        },
        guest: GuestInfo {
            ports: guest_ports(r),
            server: ServerInfo {
                kind: r.server.kind.clone(),
                version: r.server.version.clone(),
                build: r.server.build.unwrap_or(0),
                protocol: t
                    .vm
                    .slp
                    .as_ref()
                    .and_then(|s| u32::try_from(s.protocol).ok())
                    .unwrap_or(0),
                extra: Map::new(),
            },
            java_args: r.java.args.clone(),
            egress: r.network.egress.clone(),
            debug_exec: r.snapshot.debug_exec,
            up_by_line: match &r.snapshot.ready {
                ReadyCondition::Log(line) if t.vm.slp.is_none() => Some(line.clone()),
                _ => None,
            },
            extra: Map::new(),
        },
        stats,
        extra: Map::new(),
    }
}

/// A hot file: removed, its pages handed back, unless its snapshot was committed.
struct HotGuard<'a> {
    path: PathBuf,
    nonzero_bytes: u64,
    is_kept: bool,
    kind: HotKind,
    store: &'a Store,
    env: &'a dyn HotEnv,
}

impl Drop for HotGuard<'_> {
    fn drop(&mut self) {
        if !self.is_kept {
            snapshots::remove_hot_file(self.store, &self.path, &self.kind, self.env);
        }
    }
}

/// Sleeps `d`, waking early (as a failure) on SIGINT/SIGTERM.
fn sleep_checked(d: Duration) -> Result<()> {
    let end = Instant::now() + d;
    loop {
        boot::stop_checkpoint("while settling")?;
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(());
        }
        std::thread::sleep(left.min(Duration::from_millis(100)));
    }
}

/// `boot.log`: the Paper log up to the snapshot, then the serial console's tail, and what the server before it
/// logged of a warmup join that it was started again for ([`Subject::joined_before`]).
fn write_boot_log(
    path: &Path,
    paper: &[String],
    instance_dir: &Path,
    joined_before: &[String],
) -> Result<()> {
    let mut f = std::fs::File::create(path).map_err(|e| PropelError::io("write", path, e))?;
    let io = |e| PropelError::io("write", path, e);
    writeln!(f, "# paper").map_err(io)?;
    for l in paper {
        writeln!(f, "{l}").map_err(io)?;
    }
    writeln!(f, "# serial (tail)").map_err(io)?;
    for l in boot::tail(
        &instance_dir.join(crate::fc::config::SERIAL_LOG),
        boot::TAIL_LINES,
    ) {
        writeln!(f, "{}", strip_ansi(&l)).map_err(io)?;
    }
    if !joined_before.is_empty() {
        writeln!(
            f,
            "# the warmup join that failed, in the server before this one (tail)"
        )
        .map_err(io)?;
    }
    for l in joined_before {
        writeln!(f, "{l}").map_err(io)?;
    }
    crate::fsx::fsync(&f).map_err(io)
}

#[cfg(all(test, unix))]
mod tests;
