//! Persistent volumes (spec §2.1): a world disk that outlives every instance mounted on it.
//!
//! ```text
//! $PROPEL_HOME/volumes/vol_<ULID>/
//!   volume.json   the record (generation, lease, committed snapshot), written atomically
//!   disk.ext4     sparse ext4: a clone of a snapshot's baked server image, grown once at creation
//!   volume.lock   flock: the single-writer lease, held by the instance thread that owns the VM
//! ```
//!
//! **One writer, generation first.** Before a VM that writes `disk.ext4` is forked (a cold boot
//! or a restore), its instance takes `volume.lock` ([`acquire`]: `in_use` once [`LOCK_PATIENCE`]
//! has passed), then [`Lease::advance`]s the generation and records the lease, committed to disk
//! (temp + fsync + rename + fsync of the directory). A hibernate snapshot records the generation
//! its VM wrote, and eligibility restores it only while the volume is still at that generation
//! and free, so no RAM snapshot is ever restored over a disk that moved on, or restored twice.
//!
//! The host never reads a guest-written filesystem: `e2fsck` and `resize2fs` run only in
//! [`create`], on the fresh clone before any guest has mounted it.

use crate::eligibility::{FsProbe, ImageProbe, VolumeFacts};
use crate::fsx::{self, RemoveOnDrop};
use crate::manifest::{Lifecycle, Manifest};
use crate::store::Store;
use crate::{PropelError, Result};
use propel_proto::api::{ClonedFrom, Volume, VolumeLease, VolumeServer};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

pub const SCHEMA: &str = "propel.volume/v1";
pub const ID_PREFIX: &str = "vol_";
pub const RECORD: &str = "volume.json";
pub const DISK: &str = "disk.ext4";
pub const LOCK: &str = "volume.lock";
/// The largest volume `create` makes (1 TiB).
pub const MAX_MIB: u64 = 1 << 20;
pub(crate) const STAGING_PREFIX: &str = ".staging-";
/// `volumes/.names.lock`: held from a creation's last name check to its rename, so two creations
/// never publish one name.
pub(crate) const NAMES_LOCK: &str = ".names.lock";

pub fn is_volume_id(s: &str) -> bool {
    crate::store::is_id(ID_PREFIX, s)
}

/// `volume.json`: the API object's fields plus the snapshot manifest it was cloned from (the VM
/// shape a cold boot uses, and the base of every hibernate snapshot's manifest).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VolumeRecord {
    pub schema: String,
    pub id: String,
    pub name: Option<String>,
    pub generation: u64,
    pub lease: Option<VolumeLease>,
    pub committed_snapshot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloned_from: Option<ClonedFrom>,
    pub bytes: u64,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<VolumeServer>,
    pub template: Manifest,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl VolumeRecord {
    /// The API object; `instance` is the one it is attached to, if any.
    pub fn view(&self, instance: Option<String>) -> Volume {
        Volume {
            id: self.id.clone(),
            name: self.name.clone(),
            generation: self.generation,
            lease: self.lease.clone(),
            committed_snapshot: self.committed_snapshot.clone(),
            cloned_from: self.cloned_from.clone(),
            bytes: self.bytes,
            created_at: self.created_at.clone(),
            server: self.server.clone(),
            instance,
        }
    }

    /// `name` if it has one, else the id.
    pub fn label(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.id)
    }
}

pub fn dir(store: &Store, id: &str) -> PathBuf {
    store.home.join("volumes").join(id)
}

pub fn disk(store: &Store, id: &str) -> PathBuf {
    dir(store, id).join(DISK)
}

fn record_path(store: &Store, id: &str) -> PathBuf {
    dir(store, id).join(RECORD)
}

fn not_found(arg: &str) -> PropelError {
    PropelError::NotFound {
        kind: "volume".into(),
        id: arg.to_owned(),
    }
}

/// Reads volume `id`'s record.
pub fn load(store: &Store, id: &str) -> Result<VolumeRecord> {
    if !is_volume_id(id) {
        return Err(not_found(id));
    }
    let p = record_path(store, id);
    let bytes = match std::fs::read(&p) {
        Ok(b) => b,
        // A published volume always has its record (`create` renames a staging directory that
        // holds it, `rm` renames the directory away first): a directory without one is damage,
        // and its disk may still hold a world.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return match std::fs::symlink_metadata(dir(store, id)) {
                Ok(_) => Err(PropelError::Internal(format!(
                    "{}: missing, but the volume's directory (and maybe its disk) is there",
                    p.display()
                ))),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(not_found(id)),
                Err(e) => Err(PropelError::io("stat", &dir(store, id), e)),
            };
        }
        Err(e) => return Err(PropelError::io("read", &p, e)),
    };
    let r: VolumeRecord =
        serde_json::from_slice(&bytes).map_err(|e| PropelError::Internal(format!("{}: {e}", p.display())))?;
    if r.schema != SCHEMA || r.id != id {
        return Err(PropelError::Internal(format!(
            "{}: schema {:?} for {:?} is not a {SCHEMA} record of {id}",
            p.display(),
            r.schema,
            r.id
        )));
    }
    Ok(r)
}

fn save(store: &Store, r: &VolumeRecord) -> Result<()> {
    fsx::write_json(&record_path(store, &r.id), r, 0o644)
}

/// Every volume record: the readable ones, oldest first, and the ones that exist but can't be
/// read (id, why), which may hold any name or world.
#[derive(Debug, Default)]
pub struct Scan {
    pub ok: Vec<VolumeRecord>,
    pub broken: Vec<(String, PropelError)>,
    /// The volumes directory couldn't be listed in full (why): any volume may be missing.
    pub listing: Option<String>,
}

impl Scan {
    /// Whether every volume was listed and read.
    pub fn complete(&self) -> bool {
        self.broken.is_empty() && self.listing.is_none()
    }

    /// What an incomplete scan may hide, for a refusal or a kept snapshot's warning: `None` when
    /// complete.
    pub fn unsure(&self) -> Option<String> {
        if let Some(why) = &self.listing {
            return Some(format!(
                "an unlisted volume (the volumes couldn't be listed: {why})"
            ));
        }
        let (id, _) = self.broken.first()?;
        Some(format!("volume {id} (its record is unreadable)"))
    }

    /// Refuses what an incomplete scan makes unsafe to decide (`doing`, e.g. "find volume
    /// \"w\""): an unlisted or unreadable volume may be the one meant, so going on could make a
    /// second world under its name.
    pub fn fail_closed(&self, doing: &str) -> Result<()> {
        if let Some(why) = &self.listing {
            return Err(PropelError::Internal(format!(
                "can't {doing}: the volumes couldn't be listed ({why})"
            )));
        }
        match self.broken.first() {
            None => Ok(()),
            Some((id, e)) => Err(PropelError::Internal(format!(
                "can't {doing}: volume {id}'s record is unreadable ({e}){}; repair it, or remove it \
                 with `propel-engine volumes rm {id} --force`",
                match self.broken.len() {
                    1 => String::new(),
                    n => format!(", and {} more", n - 1),
                }
            ))),
        }
    }
}

/// Reads every volume record ([`Scan`]).
pub fn scan(store: &Store) -> Scan {
    let mut s = Scan::default();
    let root = store.home.join("volumes");
    let rd = match std::fs::read_dir(&root) {
        Ok(rd) => rd,
        // No volume made yet.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return s,
        Err(e) => {
            s.listing = Some(format!("{}: {e}", root.display()));
            return s;
        }
    };
    let mut ids = Vec::new();
    for e in rd {
        match e {
            Ok(e) => ids.extend(e.file_name().into_string().ok().filter(|n| is_volume_id(n))),
            Err(e) => s.listing = Some(format!("{}: {e}", root.display())),
        }
    }
    ids.sort();
    for id in ids {
        match load(store, &id) {
            Ok(r) => s.ok.push(r),
            // Gone since the listing (a `rm`).
            Err(PropelError::NotFound { .. }) => {}
            Err(e) => s.broken.push((id, e)),
        }
    }
    s
}

/// Every readable volume, oldest first.
pub fn list(store: &Store) -> Vec<VolumeRecord> {
    scan(store).ok
}

/// Resolves a volume argument: an id, a unique id prefix (`vol_` plus at least 4), or a name.
/// An argument no readable record matches fails closed while any record is unreadable: that
/// one may be it (a spawn would otherwise make a new world under its name).
pub fn find(store: &Store, arg: &str) -> Result<VolumeRecord> {
    if is_volume_id(arg) {
        return load(store, arg);
    }
    let scan = scan(store);
    let all = &scan.ok;
    let broken_hit = scan.broken.iter().any(|(id, _)| id.starts_with(arg));
    if let Some(hits) = crate::store::by_id_prefix(all, |v| &v.id, ID_PREFIX, arg)
        && !broken_hit
    {
        match hits.as_slice() {
            [v] => return Ok((*v).clone()),
            [] => {}
            many => {
                return Err(PropelError::InvalidArgument(format!(
                    "{arg:?} matches {} volumes; give more of the id",
                    many.len()
                )));
            }
        }
    }
    if let Some(v) = all.iter().find(|v| v.name.as_deref() == Some(arg)) {
        return Ok(v.clone());
    }
    scan.fail_closed(&format!("find volume {arg:?}"))?;
    Err(not_found(arg))
}

/// What the generation rule reads: the record's generation and lease.
pub fn facts(store: &Store, id: &str) -> Option<VolumeFacts> {
    load(store, id).ok().map(|r| VolumeFacts {
        generation: r.generation,
        leased: r.lease.is_some(),
    })
}

/// [`ImageProbe`] over the real filesystem that also reads the store's volumes.
#[derive(Debug, Clone, Copy)]
pub struct StoreProbe<'a>(pub &'a Store);

impl ImageProbe for StoreProbe<'_> {
    fn size(&self, path: &Path) -> Option<u64> {
        FsProbe.size(path)
    }

    fn volume(&self, id: &str) -> Option<VolumeFacts> {
        facts(self.0, id)
    }

    fn remote(&self, tier: &crate::manifest::RemoteTier) -> bool {
        tier.public || self.0.remote.as_deref() == Some(tier.store.as_str())
    }

    fn remote_store(&self) -> Option<String> {
        self.0.remote.clone()
    }

    fn home(&self) -> Option<&Path> {
        Some(&self.0.home)
    }
}

// ---- creation ----------------------------------------------------------------------------------

/// The host-side disk operations of [`create`], faked in tests.
pub trait VolumeOps {
    /// A sparse copy of `src` at `dst` (reflinked where the filesystem can).
    fn clone_image(&self, src: &Path, dst: &Path) -> Result<()>;
    /// Checks the fresh clone and grows its filesystem to `mib`.
    fn grow(&self, img: &Path, mib: u64) -> Result<()>;
}

/// [`VolumeOps`] through `cp` (an APFS clone on macOS), `e2fsck` and `resize2fs`.
#[derive(Debug, Clone, Copy, Default)]
pub struct E2fsVolumes;

impl VolumeOps for E2fsVolumes {
    fn clone_image(&self, src: &Path, dst: &Path) -> Result<()> {
        // macOS's `cp` knows neither flag; the standard library's copy is an APFS clone there.
        if cfg!(target_os = "macos") {
            std::fs::copy(src, dst).map_err(|e| PropelError::io("clone", src, e))?;
            // The baked image is read-only for everyone, and nothing here runs as root.
            return crate::fsx::chmod(dst, 0o600);
        }
        let args = ["--reflink=auto", "--sparse=always", "--"]
            .map(String::from)
            .into_iter()
            .chain([src.display().to_string(), dst.display().to_string()])
            .collect::<Vec<_>>();
        crate::tool::run(Path::new("cp"), &args, &[0]).map(drop)
    }

    fn grow(&self, img: &Path, mib: u64) -> Result<()> {
        let img = img.display().to_string();
        // 0: clean, 1: errors fixed (a baked image is clean; anything else is refused).
        crate::tool::e2fs("e2fsck", &["-fy".into(), img.clone()], &[0, 1])?;
        crate::tool::e2fs("resize2fs", &[img, format!("{mib}M")], &[0]).map(drop)
    }
}

/// Refuses a volume `name` of `size_mib` that [`create`] would refuse whatever the state of `template`'s server
/// image: for a caller that has to make the image first. Not under the names lock, so [`create`] looks again.
pub fn check_new(store: &Store, template: &Manifest, name: Option<&str>, size_mib: u64) -> Result<()> {
    if let Some(n) = name {
        check_name(n)?;
        check_free(store, n)?;
    }
    if template.lifecycle != Lifecycle::Ephemeral {
        return Err(PropelError::InvalidArgument(format!(
            "snapshot {} is a hibernate snapshot; create a volume from a built snapshot",
            template.id
        )));
    }
    // A checkpoint's world is in its RAM and its overlay, never in its server image: a volume
    // copied from that image would hold the base world, not what the checkpoint shows.
    if crate::checkpoint::is_checkpoint(template) {
        return Err(PropelError::DurableIneligible {
            id: template.id.clone(),
            reason: "a checkpoint's world lives in its memory, not its server image; \
                     create the volume from the built snapshot it came from"
                .into(),
        });
    }
    if let Some(reason) = durable_refusal(&template.guest.server.kind) {
        return Err(PropelError::DurableIneligible {
            id: template.id.clone(),
            reason: reason.into(),
        });
    }
    // Of a layered snapshot it is its base's, which has less in it.
    let image_mib = server_image(template)?.bytes.div_ceil(1 << 20);
    if !(image_mib..=MAX_MIB).contains(&size_mib) {
        return Err(PropelError::InvalidArgument(format!(
            "size_mib must be between the server image's {image_mib} and {MAX_MIB}, not {size_mib}"
        )));
    }
    Ok(())
}

fn server_image(template: &Manifest) -> Result<&crate::manifest::ImageRef> {
    template
        .artifacts
        .server_image()
        .ok_or_else(|| PropelError::InvalidArgument(format!("snapshot {} has no server image", template.id)))
}

/// Refuses the name of a volume there is, or one that can't be told to be free.
fn check_free(store: &Store, name: &str) -> Result<()> {
    let scan = scan(store);
    if scan.ok.iter().any(|v| v.name.as_deref() == Some(name)) {
        return Err(PropelError::NameConflict {
            name: name.to_owned(),
        });
    }
    scan.fail_closed(&format!("tell whether volume name {name:?} is free"))
}

/// `POST /v1/volumes`: a new volume cloned from `template`'s baked server image, grown to
/// `size_mib`, at generation 0 with no lease. The volume appears only once complete: it is built
/// in a staging directory and renamed into place.
pub fn create(
    store: &Store,
    template: &Manifest,
    name: Option<&str>,
    size_mib: u64,
    ops: &dyn VolumeOps,
) -> Result<VolumeRecord> {
    check_new(store, template, name, size_mib)?;
    let image = server_image(template)?;
    // The copy's source: only an image this store baked, never a path the manifest made up
    // (another tenant's volume, a host file).
    if let Some(why) =
        crate::eligibility::image_path_problem(&store.home, &template.fingerprint.assets_hash, image)
    {
        return Err(PropelError::InvalidArgument(format!(
            "snapshot {}: {why}",
            template.id
        )));
    }
    let src = Path::new(&image.path);
    if !src.is_file() {
        return Err(PropelError::NotFound {
            kind: "server image".into(),
            id: image.path.clone(),
        });
    }
    let id = crate::store::new_id(ID_PREFIX);
    let root = store.home.join("volumes");
    let staging = root.join(format!("{STAGING_PREFIX}{id}"));
    std::fs::create_dir_all(&staging).map_err(|e| PropelError::io("create", &staging, e))?;
    let guard = RemoveOnDrop::new(&staging);
    let img = staging.join(DISK);
    ops.clone_image(src, &img)?;
    ops.grow(&img, size_mib)?;
    let bytes = std::fs::metadata(&img)
        .map_err(|e| PropelError::io("stat", &img, e))?
        .len();
    let r = VolumeRecord {
        schema: SCHEMA.into(),
        id: id.clone(),
        name: name.map(str::to_owned),
        generation: 0,
        lease: None,
        committed_snapshot: None,
        cloned_from: Some(ClonedFrom {
            snapshot: template.id.clone(),
        }),
        bytes,
        created_at: jiff::Timestamp::now().to_string(),
        server: Some(VolumeServer {
            kind: template.guest.server.kind.as_str().to_owned(),
            version: template.guest.server.version.clone(),
        }),
        template: template.clone(),
        extra: Map::new(),
    };
    fsx::write_json(&staging.join(RECORD), &r, 0o644)?;
    fsx::sync_file(&img)?;
    let dst = dir(store, &id);
    // The name checked again, and published, under the names lock (a creation that took it
    // meanwhile wins; this one goes with its staging directory).
    let _names = fsx::lock_file(&root.join(NAMES_LOCK))?;
    if let Some(n) = name {
        check_free(store, n)?;
    }
    std::fs::rename(&staging, &dst).map_err(|e| {
        PropelError::Internal(format!("rename {} to {}: {e}", staging.display(), dst.display()))
    })?;
    guard.disarm();
    fsx::sync_dir(&root)?;
    Ok(r)
}

/// Removes the staging directories of creations that never finished; how many.
pub fn sweep_staging(store: &Store) -> u32 {
    let Ok(rd) = std::fs::read_dir(store.home.join("volumes")) else {
        return 0;
    };
    let mut n = 0;
    for e in rd.flatten() {
        if e.file_name()
            .to_str()
            .is_some_and(|s| s.starts_with(STAGING_PREFIX))
            && fsx::remove_any(&e.path()).is_ok()
        {
            n += 1;
        }
    }
    n
}

/// A volume name: a valid snapshot name that doesn't look like a volume id.
pub fn check_name(n: &str) -> Result<()> {
    crate::recipe::validate_snapshot_name(n)
        .map_err(|e| PropelError::InvalidArgument(format!("volume name {e}")))?;
    if n.starts_with(ID_PREFIX) {
        return Err(PropelError::InvalidArgument(format!(
            "volume name {n:?} must not start with `{ID_PREFIX}` (volume ids do)"
        )));
    }
    Ok(())
}

// ---- what a volume-backed instance refuses -----------------------------------------------------

/// Why a server type can't run on a volume: durable mode flushes the live world before every
/// hibernate, and these have no flush to trust (spec D7/D8).
pub fn durable_refusal(kind: &crate::recipe::ServerType) -> Option<&'static str> {
    use crate::recipe::ServerType;
    match kind {
        ServerType::Folia => Some(
            "is a Folia snapshot: Folia saves its worlds on each region's own thread, and a \
             plugin's save is a no-op there, so a hibernate can't flush them; run Folia \
             ephemeral (no --volume)",
        ),
        ServerType::Velocity => Some(
            "is a Velocity snapshot: a proxy has no world for a volume to keep; run it ephemeral \
             (no --volume)",
        ),
        _ => None,
    }
}

/// `reset` of an instance that writes volume `label`: a reset would throw its world away.
pub fn reset_refused(instance: &str, label: &str) -> PropelError {
    PropelError::DurableIneligible {
        id: instance.to_owned(),
        reason: format!(
            "it writes volume {label}, and reset restores a fresh snapshot; use `propel-engine hibernate` \
             and `propel-engine wake`, or `propel-engine kill` (the volume stays) and `propel-engine spawn --volume {label}`"
        ),
    }
}

/// `hibernate` of an instance without a volume: nothing would keep its world.
pub fn no_volume(instance: &str) -> PropelError {
    PropelError::DurableIneligible {
        id: instance.to_owned(),
        reason: "has no volume to hibernate onto; spawn it with `--volume NAME`".into(),
    }
}

/// `hibernate` of an instance that isn't `ready`.
pub fn not_ready(instance: &str, state: propel_proto::api::InstanceState) -> PropelError {
    let state = serde_json::to_value(state)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
    PropelError::DurableIneligible {
        id: instance.to_owned(),
        reason: format!("is {state}; only a ready instance hibernates"),
    }
}

/// Refuses a `hibernate` without `kick` of an instance with `players` online (`None`: nobody can say).
pub fn nobody_online(instance: &str, players: Option<usize>) -> Result<()> {
    match players {
        Some(0) => Ok(()),
        Some(n) => Err(players_connected(instance, u32::try_from(n).unwrap_or(u32::MAX))),
        None => Err(players_unknown(instance)),
    }
}

/// `hibernate` with players connected and no `kick`.
pub fn players_connected(instance: &str, players: u32) -> PropelError {
    PropelError::InUse {
        kind: "instance".into(),
        id: instance.to_owned(),
        dependents: vec![format!(
            "{players} connected player(s); pass --kick to disconnect them"
        )],
    }
}

/// A hibernate refused because the server's status says nothing about its players.
fn players_unknown(instance: &str) -> PropelError {
    PropelError::InUse {
        kind: "instance".into(),
        id: instance.to_owned(),
        dependents: vec![
            "players the server may list (its status doesn't say how many); pass --kick to disconnect them"
                .into(),
        ],
    }
}

// ---- the lease ---------------------------------------------------------------------------------

/// The single-writer lease on a volume: `volume.lock` held. The record's `lease` names the
/// writer; dropping this releases the flock only (see [`Lease::release`]).
#[derive(Debug)]
pub struct Lease {
    store: Store,
    id: String,
    /// [`Lease::advance`] ran: a VM may have written the volume.
    advanced: std::sync::atomic::AtomicBool,
    _lock: fsx::FileLock,
}

/// How long [`acquire`] retries a held lock. A writer holds it for its instance's life; one that
/// is just letting go (its thread ending, or a child that a killed daemon left before its
/// `exec`) must not read as `in_use`.
pub const LOCK_PATIENCE: std::time::Duration = std::time::Duration::from_millis(250);

/// How often [`acquire`] (and a caller retrying [`try_acquire`]) tries a held lock again.
pub const LOCK_RETRY: std::time::Duration = std::time::Duration::from_millis(5);

/// Takes volume `id`'s lock, retrying for [`LOCK_PATIENCE`]: `in_use` when another writer holds
/// it.
pub fn acquire(store: &Store, id: &str) -> Result<Lease> {
    load(store, id)?;
    lock_patiently(store, id)
}

/// [`lock`], retried for [`LOCK_PATIENCE`]: every path that refuses with [`held`] goes through
/// it, so a lock just being let go never reads as `in_use`.
fn lock_patiently(store: &Store, id: &str) -> Result<Lease> {
    let deadline = std::time::Instant::now() + LOCK_PATIENCE;
    loop {
        if let Some(l) = lock(store, id)? {
            return Ok(l);
        }
        if std::time::Instant::now() >= deadline {
            return Err(held(id));
        }
        std::thread::sleep(LOCK_RETRY);
    }
}

/// Takes volume `id`'s lock if it is free now: `None` while another holder has it. For a caller
/// that must not wait holding a lock of its own (it retries after letting go, for
/// [`LOCK_PATIENCE`], then fails with [`held`]).
pub fn try_acquire(store: &Store, id: &str) -> Result<Option<Lease>> {
    load(store, id)?;
    lock(store, id)
}

/// Takes volume `id`'s lock if it is free now, whatever its record holds.
fn lock(store: &Store, id: &str) -> Result<Option<Lease>> {
    Ok(fsx::try_lock_file(&dir(store, id).join(LOCK))?.map(|lock| Lease {
        store: store.clone(),
        id: id.to_owned(),
        advanced: std::sync::atomic::AtomicBool::new(false),
        _lock: lock,
    }))
}

/// Volume `id`'s lock stayed held past [`LOCK_PATIENCE`]: another writer has it.
pub fn held(id: &str) -> PropelError {
    PropelError::InUse {
        kind: "volume".into(),
        id: id.to_owned(),
        dependents: vec!["the instance it is attached to".into()],
    }
}

impl Lease {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn record(&self) -> Result<VolumeRecord> {
        load(&self.store, &self.id)
    }

    /// Advance before write: `generation += 1` and the lease for `instance`, committed to disk
    /// before this returns. Call it before every fork of a VM that writes the volume. Returns
    /// the new generation (the one that VM writes).
    pub fn advance(&self, instance: &str) -> Result<u64> {
        let mut r = self.record()?;
        r.generation += 1;
        r.lease = Some(VolumeLease {
            instance: instance.to_owned(),
            since: jiff::Timestamp::now().to_string(),
        });
        save(&self.store, &r)?;
        self.advanced.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(r.generation)
    }

    /// Whether this lease advanced the generation (a VM may have written the volume since).
    pub fn advanced(&self) -> bool {
        self.advanced.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// After a hibernate's snapshot commit: the snapshot that matches the generation, and no
    /// writer.
    pub fn sleep(&self, snapshot: &str) -> Result<()> {
        let mut r = self.record()?;
        r.committed_snapshot = Some(snapshot.to_owned());
        r.lease = None;
        save(&self.store, &r)
    }

    /// The writer is gone without a snapshot: no writer, and no snapshot to restore. A lease
    /// that never advanced (refused before its fork) keeps the committed snapshot: the disk is
    /// still the one it was taken with.
    pub fn release(&self) -> Result<()> {
        let mut r = self.record()?;
        r.lease = None;
        if self.advanced() {
            r.committed_snapshot = None;
        }
        save(&self.store, &r)
    }
}

/// Reconcile: a lease recorded for an instance that is not live is released (the generation
/// already moved past any snapshot the dead writer could have left). Skips volumes whose lock
/// someone holds. Returns the volumes it released.
pub fn release_stale(store: &Store, live: &dyn Fn(&str) -> bool) -> Vec<String> {
    let mut released = Vec::new();
    for v in list(store) {
        let Some(l) = &v.lease else { continue };
        if live(&l.instance) {
            continue;
        }
        let Ok(lease) = acquire(store, &v.id) else {
            continue;
        };
        // Read again under the lock: what it saves is the record as it is now.
        let Ok(mut r) = lease.record() else {
            continue;
        };
        r.lease = None;
        if save(store, &r).is_ok() {
            released.push(v.id.clone());
        }
        drop(lease);
    }
    released
}

/// Removes volume `id` and its disk, if no writer holds it (`in_use`). The caller checks it is
/// attached to no instance.
pub fn rm(store: &Store, id: &str) -> Result<u64> {
    let lease = acquire(store, id)?;
    remove_locked(store, id, lease)
}

/// Removes volume `id` whose record can't be read or is missing (`volumes rm ID --force`): its
/// lock taken as any removal's (`in_use` while a writer holds it). A readable or missing record
/// is refused: those go through [`rm`].
pub fn rm_unreadable(store: &Store, id: &str) -> Result<u64> {
    match load(store, id) {
        Ok(_) => {
            return Err(PropelError::InvalidArgument(format!(
                "volume {id}'s record is readable; remove it as usual"
            )));
        }
        Err(e @ PropelError::NotFound { .. }) => return Err(e),
        Err(_) => {}
    }
    let lease = lock_patiently(store, id)?;
    remove_locked(store, id, lease)
}

/// Removes volume `id`, its lock held (`lease`).
fn remove_locked(store: &Store, id: &str, lease: Lease) -> Result<u64> {
    let d = dir(store, id);
    let bytes = std::fs::metadata(d.join(DISK)).map(|m| m.len()).unwrap_or(0);
    // Renamed out of the way first, the lock still held: from here the volume is gone for every
    // reader, and a crash before the removal leaves a staging directory the next reconcile
    // sweeps, never a disk no listing shows.
    let doomed = store
        .home
        .join("volumes")
        .join(format!("{STAGING_PREFIX}rm-{id}"));
    std::fs::rename(&d, &doomed)
        .map_err(|e| PropelError::Internal(format!("rename {} to {}: {e}", d.display(), doomed.display())))?;
    let _ = fsx::sync_dir(&store.home.join("volumes"));
    drop(lease);
    fsx::remove_any(&doomed)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests;
