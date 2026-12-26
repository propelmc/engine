//! The snapshot store (spec §2.1, §5.4 steps 9–11): committing a snapshot, its hot and disk memory
//! tiers, and the lifecycle commands — `ls`, `inspect`, `rm`, `prune`, `warm`.
//!
//! A snapshot is visible only once `snapshots/<id>/manifest.json` exists: commit makes the
//! staging dir durable, moves it into place and writes the manifest last, and every later change
//! (the disk tier becoming ready, a warm) re-commits it atomically. `rm` removes the manifest
//! first, so a half-removed snapshot is invisible and `prune` finishes the job.
//!
//! A hot tier leaves a snapshot whose disk tier is ready in one of two ways, both dropping it from
//! the manifest first ([`drop_hot_record`]): evicted (the file removed, [`evict_hot`]), or handed
//! to a checkpoint of its only live instance (the file moved, [`rehome_take`]; given back while
//! unwritten, [`rehome_give_back`]).
//!
//! The bases of layered builds ([`crate::layers`]) are nobody's but Propel's. So whatever runs short, RAM or
//! disk, for a request, a prune or by the keeper's looks, one that no build uses goes before anything else
//! does: [`drop_a_base`] or a prune removes it, and [`crate::layers::surplus`] alone says which.
//!
//! Forward compatibility: a manifest this build can't read (a newer schema, an I/O error) or one
//! with values it doesn't know is never removed by `prune`, and while one exists nothing it might
//! reference (images, recipes, blobs) is collected either.
//!
//! A prune runs beside other work: builds and spawns hold the store, so it never sees their
//! staging or removes what they use, and unreferenced files changed within its grace
//! (`PruneRequest::grace_s`) are kept: an upload (or a `HEAD`, which renews it,
//! [`Store::renew_blob`]) for a build that hasn't started yet.

pub mod hot;
pub mod stamp;

use crate::assets::download::sha256_file;
use crate::chunks::{ChunkIndex, ChunkReader};
use crate::daemon::keeper::Resource;
use crate::digest::Sha256Hex;
use crate::eligibility::{Eligibility, FsProbe, HostFacts};
use crate::first::First;
use crate::fsx::{RemoveOnDrop, remove_any};
use crate::manifest::{DiskTier, DiskTierState, HotKind, HotTier, Manifest, SnapshotState};
use crate::resolved::ResolvedRecipe;
use crate::store::{self, Store};
use crate::{PropelError, Result};
use hot::HotEnv;
use jiff::Timestamp;
use propel_proto::api::{CooledHot, IneligibleKind, IneligibleReason, PruneRequest, PruneResponse};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// Publishes `m` as `snapshots/<id>/manifest.json` (temp + fsync + rename + fsync dir).
pub fn write_manifest(store: &Store, m: &Manifest) -> Result<()> {
    crate::fsx::write_atomic(
        &store.snapshot_dir(&m.id).join(store::MANIFEST),
        &m.to_json_pretty(),
        0o644,
    )
}

/// Makes `change` to the manifest of snapshot `id` as it is by then, and returns it: others write it too, for a tier of
/// the snapshot's, and each reads and writes it under the tier lock. So this waits for that, unless a stop is asked for.
pub fn amend(store: &Store, id: &str, change: impl FnOnce(&mut Manifest)) -> Result<Manifest> {
    let lock = tier_lock_path(store, id);
    let _alone = crate::fsx::lock_file_polled(
        &lock,
        crate::fsx::LockKind::Exclusive,
        crate::boot::stop_requested,
    )?
    .ok_or_else(|| crate::boot::stopped("while waiting for a snapshot's tiers"))?;
    let mut m = load(store, id)?;
    change(&mut m);
    write_manifest(store, &m)?;
    Ok(m)
}

/// Makes a staging dir (vmstate, boot.log) durable, moves it to `snapshots/<id>/`, then writes the
/// manifest: only now is the snapshot visible. A failed manifest write leaves nothing behind.
pub fn commit(store: &Store, staging: &Path, m: &Manifest) -> Result<PathBuf> {
    for e in std::fs::read_dir(staging).map_err(|e| PropelError::io("read", staging, e))? {
        let p = e.map_err(|e| PropelError::io("read", staging, e))?.path();
        crate::fsx::sync_file(&p)?;
    }
    crate::fsx::sync_dir(staging)?;
    let dst = store.snapshot_dir(&m.id);
    std::fs::rename(staging, &dst).map_err(|e| PropelError::io("rename", staging, e))?;
    let guard = RemoveOnDrop::new(&dst);
    crate::fsx::sync_dir(&store.snapshots_dir())?;
    write_manifest(store, m)?;
    guard.disarm();
    Ok(dst)
}

/// A hibernate's steps 7–8 (spec §2.4): the paused VM's staged `vmstate` and memory `dump` become
/// snapshot `m` with a disk tier only — the memory compressed into `propel.chunks/v1` beside the
/// vmstate, moved there, in `snapshots/.staging/<op>` — committed like any snapshot (renamed into
/// place, the manifest written last). `m` brings its identity, fingerprint and guest; this fills in
/// its artifacts. `first`: what the server asked for first of its memory when it last woke, which goes
/// beside it. Before the commit nothing is visible, and a failure leaves nothing behind.
///
/// Where hot files are on disk (`hot`, [`HotKind::takes_ram`]) the dump becomes the
/// snapshot's hot tier instead, its disk tier `pending` for a background job: the wake maps it
/// at once, and the hibernate doesn't wait for the compression.
pub fn commit_hibernate(
    store: &Store,
    m: &mut Manifest,
    vmstate: &Path,
    dump: hot::Dump<'_>,
    first: Option<&First>,
    op: &str,
    hot: Option<(&HotKind, &dyn HotEnv)>,
) -> Result<HibernateReport> {
    let staging = store.snapshot_staging(op);
    std::fs::create_dir_all(&staging).map_err(|e| PropelError::io("create", &staging, e))?;
    let guard = RemoveOnDrop::new(&staging);
    let dst = staging.join(store::VMSTATE);
    m.artifacts.vmstate = crate::staging::keep(vmstate, &dst)?;
    let mem = dump.path();
    m.artifacts.mem.bytes = std::fs::metadata(mem)
        .map_err(|e| PropelError::io("read", mem, e))?
        .len();
    m.artifacts.mem.tiers.hot = None;
    // Only a hint: the server's memory isn't given up for it.
    if let Some(Err(e)) = first.map(|f| f.write(&staging)) {
        crate::logln!("hibernate {}: its next wake isn't loaded ahead: {e}", m.id);
    }
    m.stats
        .insert(crate::staging::STAT.to_owned(), json!(dump.place()));
    let Some((kind, env)) = hot else {
        let report = stage_disk_tier(&staging, m, &dump, &AtomicBool::new(false), &compress_now)?;
        m.seal()?;
        commit(store, &staging, m)?;
        guard.disarm();
        return Ok(HibernateReport::Compressed(report));
    };
    let path = store.hot_path(kind, &m.id);
    let kept = hot::Unfinished::new(&path);
    let made = hot::install(env, kind, dump, &path)?;
    m.artifacts.mem.nonzero_bytes = made.nonzero_bytes;
    m.artifacts.mem.tiers.hot = Some(HotTier {
        kind: kind.clone(),
        path: path.to_string_lossy().into_owned(),
        extra: Map::new(),
    });
    mark_disk_pending(m);
    m.seal()?;
    commit(store, &staging, m)?;
    kept.disarm();
    guard.disarm();
    Ok(HibernateReport::Kept(made.nonzero_bytes))
}

/// What a hibernate's memory became ([`commit_hibernate`]).
#[derive(Debug, Clone, PartialEq)]
pub enum HibernateReport {
    /// A disk tier.
    Compressed(DiskReport),
    /// A hot tier on disk with this many non-zero bytes; its disk tier is still to be written.
    Kept(u64),
}

/// Why a snapshot dir has no usable manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unusable {
    /// No manifest: an aborted commit or a half-done `rm` (prune finishes it).
    Missing,
    /// A `propel.snapshot/v1` manifest that doesn't parse or verify (a prune someone asked for
    /// removes it).
    Malformed,
    /// Unreadable, or a schema this build doesn't know: never removed by prune.
    Unknown,
}

fn read_manifest(store: &Store, id: &str) -> std::result::Result<Manifest, (Unusable, PropelError)> {
    if !store::is_snapshot_id(id) {
        return Err((Unusable::Missing, not_found(id)));
    }
    let path = store.snapshot_dir(id).join(store::MANIFEST);
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err((Unusable::Missing, not_found(id))),
        Err(e) => return Err((Unusable::Unknown, PropelError::io("read", &path, e))),
    };
    let m = Manifest::from_json(&bytes).map_err(|e| match e {
        PropelError::UnsupportedSnapshot { .. } => (Unusable::Unknown, e),
        e => (Unusable::Malformed, e),
    })?;
    if m.id != id {
        return Err((
            Unusable::Malformed,
            PropelError::Internal(format!("{}: records the id {:?}", path.display(), m.id)),
        ));
    }
    // Its images are drives a VM opens (as root) and a volume's source: only this store's.
    // Unusable, but never removed by `prune` for it: a store reached by another spelling of its
    // path (moved, then linked) must not lose an asleep instance's committed snapshot.
    if let Some(why) = crate::eligibility::images_problem(&store.home, &m) {
        return Err((
            Unusable::Unknown,
            PropelError::Internal(format!("{}: {why}", path.display())),
        ));
    }
    Ok(m)
}

/// Reads and verifies `snapshots/<id>/manifest.json`, which must record `id`.
pub fn load(store: &Store, id: &str) -> Result<Manifest> {
    read_manifest(store, id).map_err(|(_, e)| e)
}

fn not_found(id: &str) -> PropelError {
    PropelError::NotFound {
        kind: "snapshot".into(),
        id: id.to_owned(),
    }
}

/// One `snapshots/<id>/` dir.
#[derive(Debug)]
pub struct Entry {
    pub id: String,
    pub dir: PathBuf,
    /// The manifest, or why it can't be used.
    pub manifest: std::result::Result<Manifest, (Unusable, PropelError)>,
}

impl Entry {
    pub fn ok(self) -> Option<Manifest> {
        self.manifest.ok()
    }
}

/// Every snapshot dir, oldest first (ids are ULIDs).
pub fn list(store: &Store) -> Result<Vec<Entry>> {
    let dir = store.snapshots_dir();
    let rd = match std::fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(PropelError::io("read", &dir, e)),
    };
    let mut ids: Vec<String> = rd
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| store::is_snapshot_id(n))
        .collect();
    ids.sort();
    Ok(ids
        .into_iter()
        .map(|id| Entry {
            dir: store.snapshot_dir(&id),
            manifest: read_manifest(store, &id),
            id,
        })
        .collect())
}

/// Newest first: by `created_at`, then id.
pub fn newest_first(a: &Manifest, b: &Manifest) -> std::cmp::Ordering {
    b.created_at.cmp(&a.created_at).then_with(|| b.id.cmp(&a.id))
}

/// The eligibility of `m` here ([`crate::eligibility::check_here`] on the real filesystem and the
/// store's volumes).
pub fn eligibility(store: &Store, m: &Manifest, host: Option<&HostFacts>, now: Timestamp) -> Eligibility {
    crate::eligibility::check_here(m, host, now, &crate::volume::StoreProbe(store))
}

/// Resolves a snapshot argument (spec §5.1): an exact id, a unique id prefix (at least `snp_`
/// plus 4), or a name — the ready snapshot with it that was built last ([`last_built`]) and is eligible
/// here, else the ready one built last (whose eligibility then explains why it can't be used).
pub fn find(store: &Store, arg: &str, host: Option<&HostFacts>, now: Timestamp) -> Result<Manifest> {
    find_to_start(store, arg, host, now).map(|(m, _)| m)
}

/// [`find`], for what is started from it: with the reason if `arg` is a name whose newest snapshot lost its
/// memory, so that it is an older one ([`propel_proto::api::Instance::older_snapshot_reason`]).
pub fn find_to_start(
    store: &Store,
    arg: &str,
    host: Option<&HostFacts>,
    now: Timestamp,
) -> Result<(Manifest, Option<String>)> {
    if store::is_snapshot_id(arg) {
        return Ok((load(store, arg)?, None));
    }
    let all: Vec<Manifest> = list(store)?.into_iter().filter_map(Entry::ok).collect();
    if let Some(hits) = store::by_id_prefix(&all, |m| &m.id, store::SNAPSHOT_ID_PREFIX, arg) {
        match hits.as_slice() {
            [m] => return Ok(((*m).clone(), None)),
            [] => {}
            many => {
                return Err(PropelError::InvalidArgument(format!(
                    "{arg:?} matches {} snapshots ({}); give more of the id (`propel-engine snapshots ls` lists them)",
                    many.len(),
                    many.iter().map(|m| m.id.as_str()).collect::<Vec<_>>().join(", ")
                )));
            }
        }
    }
    let named = all.iter().filter(|m| m.name.as_deref() == Some(arg));
    let (m, newest) = meant(store, named, host, now).ok_or_else(|| not_found(arg))?;
    let lost = || memory_lost(&eligibility(store, newest, host, now).reasons);
    let why = (newest.id != m.id && lost()).then(|| {
        format!(
            "the newest {arg}, {}, lost its memory, which was only in RAM when the machine went off \
             (`propel-engine snapshots rm {}` removes it)",
            newest.id, newest.id
        )
    });
    Ok((m.clone(), why))
}

/// Of the snapshots of one name, the one that the name means: the one that was built last of those that can be
/// restored here, or if none can, of all. With the one that was built last of all.
fn meant<'a>(
    store: &Store,
    named: impl Iterator<Item = &'a Manifest>,
    host: Option<&HostFacts>,
    now: Timestamp,
) -> Option<(&'a Manifest, &'a Manifest)> {
    let ready = by_last_built(store, named.filter(|m| m.state == SnapshotState::Ready));
    let usable = |m: &&&Manifest| eligibility(store, m, host, now).is_eligible();
    let newest = ready.last()?;
    Some((ready.iter().rev().find(usable).unwrap_or(newest), newest))
}

/// [`find`] for a removal: a snapshot that can't be read, or whose files aren't this store's, is found too, by
/// its id or as much of it as `ls` shows. Its manifest is `None`.
pub fn find_any(
    store: &Store,
    arg: &str,
    host: Option<&HostFacts>,
    now: Timestamp,
) -> Result<(String, Option<Manifest>)> {
    let broken: Vec<Entry> = list(store)?
        .into_iter()
        .filter(|e| matches!(e.manifest, Err((u, _)) if u != Unusable::Missing))
        .collect();
    let hits = store::by_id_prefix(&broken, |e| &e.id, store::SNAPSHOT_ID_PREFIX, arg).unwrap_or_default();
    match (find(store, arg, host, now), hits.as_slice()) {
        (Ok(m), []) => Ok((m.id.clone(), Some(m))),
        (Err(e), []) | (Err(e @ PropelError::InvalidArgument(_)), _) => Err(e),
        (Err(_), [one]) => Ok((one.id.clone(), None)),
        _ => Err(PropelError::InvalidArgument(format!(
            "{arg:?} matches several snapshots; give more of the id"
        ))),
    }
}

/// The state of a snapshot's hot tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HotState {
    /// The file is there with the snapshot's memory size.
    Present,
    /// Recorded, but the file is gone (a reboot) or the wrong size.
    Missing,
    /// No hot tier recorded.
    None,
}

impl HotState {
    pub fn as_str(self) -> &'static str {
        match self {
            HotState::Present => "present",
            HotState::Missing => "missing",
            HotState::None => "none",
        }
    }
}

pub fn hot_state(m: &Manifest) -> HotState {
    match &m.artifacts.mem.tiers.hot {
        None => HotState::None,
        Some(h) if hot::present(Path::new(&h.path), m.artifacts.mem.bytes) => HotState::Present,
        Some(_) => HotState::Missing,
    }
}

/// Whether the disk tier is complete.
pub fn disk_ready(m: &Manifest) -> bool {
    m.artifacts
        .mem
        .tiers
        .disk
        .as_ref()
        .is_some_and(|d| d.state == DiskTierState::Ready)
}

/// A snapshot that can never be restored again: memory-only and its hot file is gone
/// ([`crate::eligibility::memory_reason`]). A ready remote tier is somewhere, whichever store
/// holds it (a host without its credentials finds it stale, not lost).
pub fn is_lost(m: &Manifest) -> bool {
    crate::eligibility::remote_ready(m).is_none() && crate::eligibility::memory_reason(m, &FsProbe).is_some()
}

/// Whether `reasons` say that a snapshot's memory is nowhere any more.
fn memory_lost(reasons: &[IneligibleReason]) -> bool {
    reasons.iter().any(|r| r.kind == IneligibleKind::MemoryLost)
}

/// Why `m` doesn't start, as `el` found it. A checkpoint whose memory is lost isn't made again from its recipe,
/// as a build is: that one gets words of its own, and how to start another one of its name if that is there.
pub fn refused(
    store: &Store,
    m: &Manifest,
    el: Eligibility,
    host: &HostFacts,
    now: Timestamp,
) -> PropelError {
    let lost = crate::checkpoint::is_checkpoint(m) && memory_lost(&el.reasons);
    let Err(e) = el.into_result(&m.id) else {
        return PropelError::Internal(format!("snapshot {} would have started", m.id));
    };
    if !lost {
        return e;
    }
    let shown = match &m.name {
        Some(name) => format!("{name} ({})", m.id),
        None => m.id.clone(),
    };
    let mut message =
        format!("checkpoint {shown} can't start: its memory was only in RAM when the machine went off");
    let other = m.name.as_deref().and_then(|n| {
        let o = find(store, n, Some(host), now).ok()?;
        eligibility(store, &o, Some(host), now)
            .is_eligible()
            .then_some((n, o.created_at))
    });
    if let Some((name, made)) = other {
        message.push_str(&format!(
            ". `propel-engine spawn {name}` starts the one from {}",
            made.strftime("%Y-%m-%d %H:%M UTC")
        ));
    }
    let mut o = e.to_object();
    o.message = message;
    if let Some(Value::Object(d)) = &mut o.details {
        d.insert(
            "hint".into(),
            json!(format!("propel-engine snapshots rm {}", m.id)),
        );
    }
    PropelError::Reported(o)
}

/// What writing the disk tier did.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DiskReport {
    /// `mem.chunks` bytes (compressed).
    pub bytes: u64,
    pub stored_pages: u64,
    pub total_pages: u64,
    pub ms: f64,
}

/// The lock that orders changes to snapshot `id`'s memory tiers and their manifest updates:
/// [`pin_hot`] prepares a hot tier under it, and a background disk tier publishes under it.
pub fn tier_lock_path(store: &Store, id: &str) -> PathBuf {
    store.run.join("warm").join(format!("{id}.lock"))
}

/// Marks `m`'s disk tier as being written in the background (`pending`, spec §5.4 step 11): the
/// daemon commits a snapshot as soon as its hot tier is in place and compresses after.
pub fn mark_disk_pending(m: &mut Manifest) {
    m.artifacts.mem.tiers.disk = Some(DiskTier {
        state: DiskTierState::Pending,
        format: crate::chunks::FORMAT.into(),
        page_bytes: crate::chunks::DEFAULT_PAGE_BYTES,
        compression: crate::chunks::COMPRESSION.into(),
        bytes: 0,
        index_sha256: Sha256Hex([0; 32]),
        extra: Map::new(),
    });
}

/// Whether `m`'s disk tier is still to be written ([`mark_disk_pending`]).
pub fn disk_pending(m: &Manifest) -> bool {
    m.artifacts
        .mem
        .tiers
        .disk
        .as_ref()
        .is_some_and(|d| d.state == DiskTierState::Pending)
}

/// The checkpoints whose memory is only in RAM so far, which the end of the machine loses. Nothing makes one
/// again, as a build does its snapshot.
pub fn checkpoints_only_in_ram(store: &Store) -> Vec<Manifest> {
    list(store)
        .unwrap_or_default()
        .into_iter()
        .filter_map(Entry::ok)
        .filter(|m| crate::checkpoint::is_checkpoint(m) && disk_pending(m))
        .filter(|m| {
            let hot = m.artifacts.mem.tiers.hot.as_ref();
            hot.is_some_and(|h| h.kind.takes_ram()) && hot_state(m) == HotState::Present
        })
        .collect()
}

/// What compresses a memory file into a disk tier's `mem.chunks`: writes the chunks of `mem`
/// to the new file `out` and returns their index, stopping (an error) once `cancel` is set. The
/// daemon's background jobs run it in a helper process of an idle cgroup
/// ([`crate::daemon::disk`]); everything else runs [`compress_here`].
pub type Compress<'a> = &'a (dyn Fn(&Path, &Path, &AtomicBool) -> Result<ChunkIndex> + Sync);

/// [`Compress`] on this process's threads ([`crate::chunks::THREADS`]), `pause` called between
/// pages (it returns once compressing may go on, or an error if it may not).
pub fn compress_here(
    mem: &Path,
    out: &Path,
    cancel: &AtomicBool,
    pause: &(dyn Fn() -> std::io::Result<()> + Sync),
) -> Result<ChunkIndex> {
    let src = std::fs::File::open(mem).map_err(|e| PropelError::io("read", mem, e))?;
    let f = std::fs::File::create(out).map_err(|e| PropelError::io("write", out, e))?;
    let mut w = std::io::BufWriter::with_capacity(1 << 20, f);
    let between = || {
        pause()?;
        if cancel.load(Ordering::SeqCst) {
            Err(std::io::Error::other("cancelled"))
        } else {
            Ok(())
        }
    };
    let index = crate::chunks::write_chunks_parallel(
        &src,
        crate::chunks::DEFAULT_PAGE_BYTES,
        crate::chunks::THREADS,
        &mut w,
        &between,
    )
    .map_err(|e| PropelError::Internal(format!("writing {}: {e}", out.display())))?;
    drop(
        w.into_inner()
            .map_err(|e| PropelError::io("write", out, e.into_error()))?,
    );
    Ok(index)
}

/// [`compress_here`] without pauses.
pub fn compress_now(mem: &Path, out: &Path, cancel: &AtomicBool) -> Result<ChunkIndex> {
    compress_here(mem, out, cancel, &|| Ok(()))
}

/// The compressed chunks of `mem` (snapshot `m`'s memory) written to `snapshots/<id>/`, and the
/// index's JSON.
fn write_chunk_files(
    dir: &Path,
    m: &Manifest,
    mem: &Path,
    cancel: &AtomicBool,
    compress: Compress<'_>,
) -> Result<(ChunkIndex, Vec<u8>)> {
    let chunks = dir.join(store::MEM_CHUNKS);
    let index_path = dir.join(store::MEM_INDEX);
    let tmp = crate::fsx::temp_sibling(&chunks);
    let guard = RemoveOnDrop::new(&tmp);
    let index = compress(mem, &tmp, cancel).map_err(|e| {
        if cancel.load(Ordering::SeqCst) {
            PropelError::Internal(format!("{}: the disk tier was cancelled", m.id))
        } else {
            e
        }
    })?;
    if index.total_bytes != m.artifacts.mem.bytes {
        return Err(PropelError::Internal(format!(
            "{} is {} bytes; the snapshot's memory is {}",
            mem.display(),
            index.total_bytes,
            m.artifacts.mem.bytes
        )));
    }
    let on_disk = std::fs::metadata(&tmp)
        .map_err(|e| PropelError::io("read", &tmp, e))?
        .len();
    if on_disk != index.stored_bytes() {
        return Err(PropelError::Internal(format!(
            "{} is {on_disk} bytes; its index says {}",
            tmp.display(),
            index.stored_bytes()
        )));
    }
    crate::fsx::publish(&tmp, &chunks, 0o444)?;
    guard.disarm();
    let json = index.to_json();
    crate::fsx::write_atomic(&index_path, &json, 0o444)?;
    Ok((index, json))
}

/// `dump`, the memory of a snapshot that is being made in `staging`, as its disk tier: ready with the
/// commit, and without a hot tier.
pub fn stage_disk_tier(
    staging: &Path,
    m: &mut Manifest,
    dump: &hot::Dump<'_>,
    cancel: &AtomicBool,
    compress: Compress<'_>,
) -> Result<DiskReport> {
    let t = Instant::now();
    let (index, json) = write_chunk_files(staging, m, dump.path(), cancel, compress)?;
    dump.check_read()?;
    m.artifacts.mem.nonzero_bytes = index.pages.len() as u64 * index.page_bytes;
    Ok(record_disk_tier(m, &index, &json, t))
}

/// Records a written disk tier in `m` (ready) and returns its report.
fn record_disk_tier(m: &mut Manifest, index: &ChunkIndex, json: &[u8], t: Instant) -> DiskReport {
    m.artifacts.mem.tiers.disk = Some(DiskTier {
        state: DiskTierState::Ready,
        format: index.format.clone(),
        page_bytes: index.page_bytes,
        compression: index.compression.clone(),
        bytes: index.stored_bytes(),
        index_sha256: Sha256Hex::of(json),
        extra: Map::new(),
    });
    let ms = crate::boot::ms(t.elapsed());
    m.stats.insert("disk_tier_ms".to_owned(), json!(ms));
    DiskReport {
        bytes: index.stored_bytes(),
        stored_pages: index.pages.len() as u64,
        total_pages: index.page_count(),
        ms,
    }
}

/// Step 10 of a build: compresses the memory file `mem` into `m`'s disk tier (zstd-1 per 2 MiB
/// page, all-zero pages omitted) and re-commits the manifest with it ready.
pub fn write_disk_tier(store: &Store, m: &mut Manifest, mem: &Path) -> Result<DiskReport> {
    let t = Instant::now();
    let (index, json) = write_chunk_files(
        &store.snapshot_dir(&m.id),
        m,
        mem,
        &AtomicBool::new(false),
        &compress_now,
    )?;
    let report = record_disk_tier(m, &index, &json, t);
    write_manifest(store, m)?;
    Ok(report)
}

/// The daemon's background step 10 for snapshot `id`, whose manifest says `pending`: compresses
/// its hot file and publishes the disk tier into the manifest as it is *then* (reloaded under
/// the tier lock, so a hot-tier change made meanwhile is kept). `compress` writes the chunks.
/// Stops within one page once `cancel` is set (`snapshots rm`, shutdown), leaving no chunk file
/// behind; a snapshot removed meanwhile is `not_found`.
pub fn finish_disk_tier(
    store: &Store,
    id: &str,
    cancel: &AtomicBool,
    compress: Compress<'_>,
) -> Result<DiskReport> {
    let t = Instant::now();
    let m = load(store, id)?;
    if !disk_pending(&m) {
        return Err(PropelError::InvalidArgument(format!(
            "{id}: its disk tier is not pending"
        )));
    }
    let hot = m
        .artifacts
        .mem
        .tiers
        .hot
        .as_ref()
        .filter(|_| hot_state(&m) == HotState::Present)
        .map(|h| PathBuf::from(&h.path))
        .ok_or_else(|| {
            PropelError::Internal(format!(
                "{id}: its hot tier is gone before the disk tier was written"
            ))
        })?;
    let dir = store.snapshot_dir(id);
    let unpublish = || {
        let _ = std::fs::remove_file(dir.join(store::MEM_CHUNKS));
        let _ = std::fs::remove_file(dir.join(store::MEM_INDEX));
    };
    let (index, json) = write_chunk_files(&store.snapshot_dir(id), &m, &hot, cancel, compress)?;
    // Polled, not waited for: a restore pins the tier (from its admission until its VM has
    // mapped it) while `rm`, `prune` or a shutdown cancels this job and joins it.
    let l = crate::fsx::lock_file_unless(&tier_lock_path(store, id), cancel)?;
    let mut now = match load(store, id) {
        Ok(m) if l.is_some() && !cancel.load(Ordering::SeqCst) => m,
        Ok(_) => {
            unpublish();
            return Err(PropelError::Internal(format!(
                "{id}: the disk tier was cancelled"
            )));
        }
        Err(e) => {
            unpublish();
            return Err(e);
        }
    };
    let report = record_disk_tier(&mut now, &index, &json, t);
    write_manifest(store, &now)?;
    Ok(report)
}

fn restore_err(m: &Manifest, message: impl std::fmt::Display) -> PropelError {
    PropelError::restore_failed(format!("snapshot {}: {message}", m.id))
}

/// Loads the disk tier's index, checked against the manifest.
fn disk_index(store: &Store, m: &Manifest) -> Result<ChunkIndex> {
    let Some(disk) = m.artifacts.mem.tiers.disk.as_ref().filter(|_| disk_ready(m)) else {
        return Err(restore_err(m, "has no ready disk tier"));
    };
    let path = store.snapshot_dir(&m.id).join(store::MEM_INDEX);
    let raw = std::fs::read(&path).map_err(|e| restore_err(m, format!("{}: {e}", path.display())))?;
    let actual = Sha256Hex::of(&raw);
    if actual != disk.index_sha256 {
        return Err(restore_err(
            m,
            format!(
                "{} has sha256 {actual}; the manifest says {}",
                store::MEM_INDEX,
                disk.index_sha256
            ),
        ));
    }
    let index = ChunkIndex::from_json(&raw).map_err(|e| restore_err(m, e))?;
    if index.total_bytes != m.artifacts.mem.bytes {
        return Err(restore_err(
            m,
            format!(
                "{} describes {} bytes; the snapshot's memory is {}",
                store::MEM_INDEX,
                index.total_bytes,
                m.artifacts.mem.bytes
            ),
        ));
    }
    Ok(index)
}

fn chunk_reader(store: &Store, m: &Manifest) -> Result<ChunkReader<std::io::BufReader<std::fs::File>>> {
    let index = disk_index(store, m)?;
    let path = store.snapshot_dir(&m.id).join(store::MEM_CHUNKS);
    let f = std::fs::File::open(&path).map_err(|e| restore_err(m, format!("{}: {e}", path.display())))?;
    ChunkReader::new(index, std::io::BufReader::new(f)).map_err(|e| e.into_propel())
}

/// Checks every disk-tier chunk's sha256 (no decompression). Returns the chunks checked.
pub fn verify_chunks(store: &Store, m: &Manifest) -> Result<u64> {
    chunk_reader(store, m)?
        .verify_frames()
        .map_err(|e| e.into_propel())
}

/// Full-content checks of snapshot files (`warm`, `prune --verify`), each file hashed at most
/// once however many snapshots share it. Every image whose sha256 matches has its stamp recorded
/// ([`stamp`]); a re-warm's verifier ([`Verifier::trusting_stamps`]) skips the images whose
/// stamp is unchanged since.
#[derive(Debug, Default)]
pub struct Verifier {
    seen: HashMap<(PathBuf, Sha256Hex, u64), Option<String>>,
    trust_stamps: bool,
    /// Images not hashed again: their stamp was unchanged.
    pub trusted: u64,
}

impl Verifier {
    /// A daemon's re-warm of its own local snapshot: an image unchanged since Propel verified it
    /// (its stamp) isn't hashed again. Never for `snapshots warm`, `prune --verify`, a pull or an
    /// upload, which hash everything.
    pub fn trusting_stamps() -> Verifier {
        Verifier {
            trust_stamps: true,
            ..Verifier::default()
        }
    }

    /// `image`: a server or rootfs image, whose stamp may stand for its hash.
    fn check(
        &mut self,
        store: &Store,
        what: &str,
        path: &Path,
        want: &Sha256Hex,
        bytes: u64,
        image: bool,
    ) -> Option<String> {
        let key = (path.to_path_buf(), *want, bytes);
        let trust = self.trust_stamps && image;
        let mut trusted = false;
        let found = self.seen.entry(key).or_insert_with(|| {
            let md = match std::fs::metadata(path) {
                Err(e) => return Some(format!("{}: {e}", path.display())),
                Ok(md) if md.len() != bytes => {
                    return Some(format!("{} is {} bytes, not {bytes}", path.display(), md.len()));
                }
                Ok(md) => md,
            };
            if trust && stamp::unchanged(store, path, want, bytes) {
                trusted = true;
                return None;
            }
            let before = stamp::Stamp::of(&md);
            match sha256_file(path) {
                Err(e) => Some(format!("{}: {e}", path.display())),
                Ok(got) if got != *want => {
                    stamp::forget(store, path);
                    Some(format!(
                        "{} has sha256 {got}; the manifest says {want}",
                        path.display()
                    ))
                }
                Ok(_) => {
                    if let (true, Some(seen)) = (image, before) {
                        stamp::record(store, path, want, bytes, seen);
                    }
                    None
                }
            }
        });
        if trusted {
            self.trusted += 1;
        }
        found.as_ref().map(|p| format!("{what} {p}"))
    }

    /// Every problem with `m`'s vmstate, images and (gVisor) `pages_meta.img`.
    pub fn files(&mut self, store: &Store, m: &Manifest) -> Vec<String> {
        let a = &m.artifacts;
        let mut problems: Vec<String> = Vec::new();
        problems.extend(self.check(
            store,
            "vmstate",
            &store.snapshot_dir(&m.id).join(store::VMSTATE),
            &a.vmstate.sha256,
            a.vmstate.bytes,
            false,
        ));
        for img in &a.images {
            problems.extend(self.check(
                store,
                &format!("{} image", img.role),
                Path::new(&img.path),
                &img.sha256,
                img.bytes,
                true,
            ));
        }
        // A gVisor checkpoint's page index, which every restore hands to runsc.
        if let Some(d) = a.pages_meta() {
            problems.extend(self.check(
                store,
                "pages_meta",
                &store.snapshot_dir(&m.id).join(crate::gvisor::PAGES_META_IMG),
                &d.sha256,
                d.bytes,
                false,
            ));
        }
        problems
    }
}

/// How much a [`warm`] checks before it trusts a snapshot's files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verify {
    /// Everything hashed (`snapshots warm`).
    Full,
    /// An image unchanged since Propel verified it isn't hashed again (the daemon's re-warms of
    /// its own store: [`ensure_hot`], the start's pre-warm).
    TrustStamps,
}

/// What `warm` did.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WarmReport {
    pub id: String,
    /// `false` when the hot tier was already present (then `warm` only verified).
    pub rehydrated: bool,
    pub hot: HotTier,
    /// Why it was put into small pages, where the daemon's servers are in 2 MiB ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hot_reason: Option<String>,
    /// Disk-tier chunks read and verified (0 without a disk tier).
    pub verified_chunks: u64,
    pub timings_ms: BTreeMap<String, f64>,
}

/// `snapshots warm`: verifies the snapshot (the vmstate and images in full, every disk-tier
/// chunk's sha256) and, when the hot tier is missing, rehydrates it as `kind` from the disk tier
/// ([`HotFile::fill_chunks`]: 4 threads, straight into the hot file). Re-commits the manifest
/// when the hot tier changes. `verify` [`Verify::TrustStamps`] skips re-hashing unchanged images
/// (a re-warm); `cancel` stops a rehydrate between chunks, leaving nothing behind.
///
/// [`HotFile::fill_chunks`]: hot::HotFile::fill_chunks
pub fn warm(
    store: &Store,
    m: &mut Manifest,
    kind: &HotKind,
    env: &dyn HotEnv,
    verify: Verify,
    cancel: &AtomicBool,
) -> Result<WarmReport> {
    let t = Instant::now();
    let mut timings = BTreeMap::new();
    let mut verifier = match verify {
        Verify::Full => Verifier::default(),
        Verify::TrustStamps => Verifier::trusting_stamps(),
    };
    let problems = verifier.files(store, m);
    timings.insert("verify".to_owned(), crate::boot::ms(t.elapsed()));
    if !problems.is_empty() {
        return Err(restore_err(m, problems.join("; ")));
    }
    if hot_state(m) == HotState::Present {
        let verified = if disk_ready(m) {
            let tv = Instant::now();
            let n = verify_chunks(store, m)?;
            timings.insert("verify_chunks".to_owned(), crate::boot::ms(tv.elapsed()));
            n
        } else {
            0
        };
        return Ok(WarmReport {
            id: m.id.clone(),
            rehydrated: false,
            hot: m.artifacts.mem.tiers.hot.clone().expect("present"),
            hot_reason: None,
            verified_chunks: verified,
            timings_ms: timings,
        });
    }
    if !disk_ready(m) {
        return Err(restore_err(
            m,
            "is memory-only (`--store memory`) and its hot tier is gone; rebuild it with `propel-engine build --force`",
        ));
    }
    let tw = Instant::now();
    let index = disk_index(store, m)?;
    let chunks = store.snapshot_dir(&m.id).join(store::MEM_CHUNKS);
    let src =
        std::fs::File::open(&chunks).map_err(|e| restore_err(m, format!("{}: {e}", chunks.display())))?;
    let bytes = m.artifacts.mem.bytes;
    let dst = store.hot_path(kind, &m.id);
    env.mount(kind)?;
    let tmp = crate::fsx::temp_sibling(&dst);
    let result = (|| {
        let guard = hot::Unfinished::new(&tmp);
        let mut file = env.create(kind, &tmp, bytes, &mut None)?;
        let n = file.fill_chunks(&index, &src, cancel)?;
        file.finish()?;
        env.settle(kind, &tmp, &m.id, false);
        std::fs::rename(&tmp, &dst).map_err(|e| PropelError::io("rename", &tmp, e))?;
        guard.disarm();
        Ok(n)
    })();
    let verified = match result {
        Ok(n) => n,
        Err(e) => {
            env.release(kind, m.artifacts.mem.bytes);
            return Err(e);
        }
    };
    // A stale record (another kind, or a file that went missing) is replaced.
    if let Some(old) = &m.artifacts.mem.tiers.hot
        && Path::new(&old.path) != dst
    {
        remove_hot_file(store, Path::new(&old.path), &old.kind, env);
    }
    let hot = HotTier {
        kind: kind.clone(),
        path: dst.to_string_lossy().into_owned(),
        extra: Map::new(),
    };
    m.artifacts.mem.tiers.hot = Some(hot.clone());
    write_manifest(store, m)?;
    timings.insert("warm".to_owned(), crate::boot::ms(tw.elapsed()));
    Ok(WarmReport {
        id: m.id.clone(),
        rehydrated: true,
        hot,
        hot_reason: None,
        verified_chunks: verified,
        timings_ms: timings,
    })
}

/// A hot tier a restore can map, held there (shared): while it is pinned, no other process
/// converts, rehydrates or evicts this snapshot's hot tier, so the file stays until the restore
/// has mapped it (a mapping outlives the file's removal). [`HotReady::unpin`] lets it go and
/// keeps where it was.
#[derive(Debug)]
pub struct HotReady {
    pub path: PathBuf,
    pub kind: HotKind,
    /// Rehydrated or converted now (ms); `None` when it was ready.
    pub warm_ms: Option<f64>,
    hold: Option<crate::fsx::FileLock>,
}

impl HotReady {
    /// Lets the tier go (it may be evicted from now on); whether it was still pinned.
    pub fn unpin(&mut self) -> bool {
        self.hold.take().is_some()
    }
}

/// Whether `m`'s hot tier is present as `want` (`None`: either kind): a restore needs no warm.
pub fn hot_ready_as(m: &Manifest, want: Option<&HotKind>) -> bool {
    hot_state(m) == HotState::Present
        && m.artifacts
            .mem
            .tiers
            .hot
            .as_ref()
            .is_some_and(|h| want.is_none_or(|k| *k == h.kind))
}

/// What `m`'s hot tier is on, if that is present.
pub fn hot_there(m: &Manifest) -> Option<HotKind> {
    let hot = m.artifacts.mem.tiers.hot.as_ref();
    hot.filter(|_| hot_state(m) == HotState::Present)
        .map(|h| h.kind.clone())
}

/// [`hot_there`] of snapshot `id` as it is on disk now: another start may have made or moved it since this one read
/// its manifest.
pub fn hot_now(store: &Store, id: &str) -> Option<HotKind> {
    hot_there(&load(store, id).ok()?)
}

/// How many times [`ensure_hot`] prepares a tier that is gone again before it holds it.
const PREPARE_TRIES: u32 = 3;

/// Makes snapshot `m`'s hot tier usable by a restore: present as `want` (`None`: either kind).
/// Missing, it is rehydrated from the disk tier ([`warm`], which verifies the snapshot: its
/// images by stamp when they are unchanged since Propel hashed them, [`Verify::TrustStamps`]);
/// present as the other kind (a backing on another filesystem than the build's), it is copied
/// over — either only once `room` (given the manifest) admits it.
///
/// `<run>/warm/<id>.lock` orders it: a tier that is ready is pinned under a shared hold (`m`
/// re-read under it: what the caller read may predate an eviction), and one process at a time
/// prepares one under an exclusive hold, then pins it shared like any other. A hold is never
/// kept exclusive, so a pin waits at most for a preparation, never for a restore; and every
/// wait for the lock ends when this thread is stopped ([`crate::boot::stop_requested`]), so
/// whoever kills it and joins it never waits on the lock. The caller holds the store lock
/// (shared).
fn ensure_hot(
    store: &Store,
    m: &mut Manifest,
    want: Option<&HotKind>,
    env: &dyn HotEnv,
    room: &mut dyn FnMut(&Manifest) -> Result<()>,
) -> Result<HotReady> {
    let present = |m: &Manifest| {
        (hot_state(m) == HotState::Present)
            .then(|| m.artifacts.mem.tiers.hot.clone())
            .flatten()
            .filter(|h| want.is_none_or(|k| *k == h.kind))
    };
    let lock = tier_lock_path(store, &m.id);
    let take = |kind| {
        crate::fsx::lock_file_polled(&lock, kind, crate::boot::stop_requested)?
            .ok_or_else(|| crate::boot::stopped("while waiting for a snapshot's hot tier"))
    };
    let mut warm_ms: Option<f64> = None;
    for _ in 0..=PREPARE_TRIES {
        // Present (checked under the hold: a conversion or an eviction changes it only alone).
        let shared = take(crate::fsx::LockKind::Shared)?;
        *m = load(store, &m.id)?;
        if let Some(h) = present(m) {
            return Ok(HotReady {
                path: PathBuf::from(h.path),
                kind: h.kind,
                warm_ms,
                hold: Some(shared),
            });
        }
        drop(shared);
        let _alone = take(crate::fsx::LockKind::Exclusive)?;
        // Another process may have prepared it while this one waited.
        *m = load(store, &m.id)?;
        if present(m).is_some() {
            continue;
        }
        room(m)?;
        let t = Instant::now();
        let kind = want.cloned().unwrap_or_else(HotKind::file);
        match m.artifacts.mem.tiers.hot.clone() {
            Some(old) if hot_state(m) == HotState::Present => {
                convert_hot(store, m, &old, &kind, env)?;
            }
            _ => {
                warm(store, m, &kind, env, Verify::TrustStamps, &AtomicBool::new(false))?;
            }
        }
        warm_ms = Some(warm_ms.unwrap_or_default() + crate::boot::ms(t.elapsed()));
    }
    Err(restore_err(
        m,
        "its hot tier was evicted each time it was prepared",
    ))
}

/// Pins snapshot `m`'s hot tier for a restore ([`ensure_hot`], as `want`): when it must be
/// rehydrated or converted first, `room` checks that it fits beside what the restore needs. A
/// refusal for capacity evicts (`evict`, which says whether something went) and tries again,
/// else it is returned: also where a tier that is there in small pages would only be moved to 2 MiB ones
/// ([`BackingDecision::moves`](crate::backing::BackingDecision::moves)). A spawn pins it to plan and again under its turn in the capacity gate
/// ([`crate::daemon::gate`]: a waiter holds nothing the head needs).
pub fn pin_hot(
    store: &Store,
    m: &mut Manifest,
    want: Option<&HotKind>,
    env: &dyn HotEnv,
    mut room: impl FnMut(&Manifest) -> Result<()>,
    mut evict: impl FnMut(&PropelError) -> bool,
) -> Result<HotReady> {
    let id = m.id.clone();
    let big = HotKind::Hugetlbfs;
    let moves =
        || env.falls_back() && want == Some(&big) && hot_now(store, &id).is_some_and(|there| there != big);
    crate::instance::with_eviction(
        || ensure_hot(store, m, want, env, &mut room),
        |e| !moves() && evict(e),
    )
}

/// Records that an instance restored from snapshot `id` came up now ([`mark_restored_at`]).
pub fn mark_restored(store: &Store, id: &str) {
    mark_restored_at(store, id, std::time::SystemTime::now());
}

/// Records a restore of snapshot `id` at `at`: the mtime of its [`store::RESTORED`] file
/// (`last_restored_at`), set in place — no temp file, no fsync — and never creating the dir of a
/// snapshot removed meanwhile. Best effort: a failure is logged.
pub fn mark_restored_at(store: &Store, id: &str, at: std::time::SystemTime) {
    mark(store, id, store::RESTORED, at);
}

/// Records that a build found snapshot `id` up to date: its name means it again, also where one of
/// another recipe was built since.
pub fn mark_built(store: &Store, id: &str) {
    mark(store, id, store::BUILT, std::time::SystemTime::now());
}

fn mark(store: &Store, id: &str, what: &str, at: std::time::SystemTime) {
    let p = store.snapshot_dir(id).join(what);
    let r = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&p)
        .and_then(|f| f.set_modified(at));
    if let Err(e) = r {
        crate::logln!("propel-engine serve: {id}: not recorded as {what} now ({e})");
    }
}

/// Keeps `first`, what a server restored from snapshot `id` asked for first of its memory, beside the
/// snapshot, for the ones after it to have that loaded ahead ([`crate::first`]), unless a list that can be
/// used is there. All of them start from the same memory, so the first one's list is as good as any other:
/// it is written once, not at every restore, and of two first servers at once whichever was last to look.
///
/// Best effort: a failure is logged, and the next server learns it again. Called while an instance of `id`
/// lives, or a build holds that base, so that no removal is under way; the dir of a snapshot that is gone is
/// never made anew.
pub fn keep_first(store: &Store, id: &str, first: First) {
    let dir = store.snapshot_dir(id);
    if !first.is_unknown()
        && dir.join(store::MANIFEST).is_file()
        && First::read(&dir, first.page_bytes()).is_unknown()
        // Not flushed: torn by a power cut, it is learned again.
        && let Err(e) = crate::fsx::write_json_volatile(&dir.join(crate::first::FILE), &first.for_all(), 0o644)
    {
        crate::logln!("propel-engine serve: {id}: what its server asked for first not kept ({e})");
    }
}

/// When an instance restored from snapshot `id` last came up ([`mark_restored`]); `None` when
/// none has (or the record can't be read).
pub fn last_restored(store: &Store, id: &str) -> Option<Timestamp> {
    marked(store, id, store::RESTORED)
}

/// When a build last answered with snapshot `m`: its creation, unless one found it up to date since
/// ([`mark_built`]).
pub fn last_built(store: &Store, m: &Manifest) -> Timestamp {
    marked(store, &m.id, store::BUILT).map_or(m.created_at, |t| t.max(m.created_at))
}

fn marked(store: &Store, id: &str, what: &str) -> Option<Timestamp> {
    let p = store.snapshot_dir(id).join(what);
    let t = std::fs::symlink_metadata(p).ok()?.modified().ok()?;
    Timestamp::try_from(t).ok()
}

/// When snapshot `m` was last used: its last restore ([`last_restored`]), else its creation. The
/// pre-warm takes the most recently used; eviction drops the least recently used first.
pub fn last_used(store: &Store, m: &Manifest) -> Timestamp {
    last_restored(store, &m.id).map_or(m.created_at, |t| t.max(m.created_at))
}

/// When each of `ms` was built last ([`last_built`]), or was made of one that has been since: no build
/// finds a checkpoint up to date, and what somebody saved outlives the build it came from.
fn built_or_saved(store: &Store, ms: &[Manifest]) -> Vec<Timestamp> {
    let at: HashMap<&str, usize> = ms.iter().enumerate().map(|(i, m)| (m.id.as_str(), i)).collect();
    let parent = |m: &Manifest| {
        let id = m.extra.get(crate::checkpoint::LINEAGE)?.get("parent_snapshot")?;
        at.get(id.as_str()?).map(|&i| &ms[i])
    };
    let built = |m: &Manifest| {
        // As many as there can be: a manifest that isn't Propel's may go in a circle.
        let line = std::iter::successors(Some(m), |m| parent(m)).take(ms.len());
        line.map(|m| last_built(store, m)).max().unwrap_or(m.created_at)
    };
    ms.iter().map(built).collect()
}

/// Orders `ms` by [`last_used`], least recent first (ties: the older first).
fn by_last_used(store: &Store, ms: impl IntoIterator<Item = Manifest>) -> Vec<Manifest> {
    by(|m| last_used(store, m), ms)
}

/// Orders `ms` by [`last_built`], least recent first (ties: the older first).
pub fn by_last_built<M: Borrow<Manifest>>(store: &Store, ms: impl IntoIterator<Item = M>) -> Vec<M> {
    by(|m| last_built(store, m), ms)
}

fn by<M: Borrow<Manifest>>(when: impl Fn(&Manifest) -> Timestamp, ms: impl IntoIterator<Item = M>) -> Vec<M> {
    let mut v: Vec<(Timestamp, M)> = ms.into_iter().map(|m| (when(m.borrow()), m)).collect();
    v.sort_by(|(ta, a), (tb, b)| {
        let by_age = || newest_first(b.borrow(), a.borrow());
        ta.cmp(tb).then_with(by_age)
    });
    v.into_iter().map(|(_, m)| m).collect()
}

/// Of `ms`, the snapshot a pre-warm considers: the most recently used ([`last_used`]) that a
/// re-warm could serve (ephemeral, its disk tier ready). Whether it needs one is the caller's.
pub fn prewarm_candidate(store: &Store, ms: impl IntoIterator<Item = Manifest>) -> Option<Manifest> {
    // A hibernate snapshot's wake restores it from its chunks, never from a hot tier. Nobody waits for a
    // base.
    let ms = ms.into_iter().filter(|m| {
        m.lifecycle != crate::manifest::Lifecycle::Durable && !crate::layers::is_base(m) && disk_ready(m)
    });
    by_last_used(store, ms).pop()
}

/// The snapshot a daemon's start pre-warms: the most recently used one a re-warm could serve
/// ([`prewarm_candidate`]) — if it is ready, eligible here and its hot tier missing (a re-warm is
/// all it needs). The most recent or nothing: an older snapshot isn't worth the room.
pub fn prewarm_pick(store: &Store, host: Option<&HostFacts>, now: Timestamp) -> Option<Manifest> {
    prewarm_candidate(store, list(store).ok()?.into_iter().filter_map(Entry::ok)).filter(|m| {
        m.state == SnapshotState::Ready
            && hot_state(m) != HotState::Present
            && eligibility(store, m, host, now).is_eligible()
    })
}

/// The daemon start's pre-warm of snapshot `id` as `kind` ([`warm`], images trusted by stamp):
/// under the tier lock, not waited for — `None` when another holds it (a restore preparing it),
/// its hot tier is there already or it has no ready disk tier. `cancel` stops it between chunks
/// (a shutdown, a restore of another snapshot needing the room), leaving nothing behind. `env`
/// decides what room it may take (the daemon's evicts nothing for it).
pub fn prewarm(
    store: &Store,
    id: &str,
    kind: &HotKind,
    env: &dyn HotEnv,
    cancel: &AtomicBool,
) -> Result<Option<WarmReport>> {
    let Some(_alone) = crate::fsx::try_lock_file(&tier_lock_path(store, id))? else {
        return Ok(None);
    };
    let mut m = load(store, id)?;
    if hot_state(&m) == HotState::Present || !disk_ready(&m) {
        return Ok(None);
    }
    warm(store, &mut m, kind, env, Verify::TrustStamps, cancel).map(Some)
}

/// Copies a present hot tier onto `kind`'s filesystem, records it and removes the old file (a
/// running instance's mapping of it stays valid).
fn convert_hot(
    store: &Store,
    m: &mut Manifest,
    old: &HotTier,
    kind: &HotKind,
    env: &dyn HotEnv,
) -> Result<HotTier> {
    let dst = store.hot_path(kind, &m.id);
    env.mount(kind)?;
    let tmp = crate::fsx::temp_sibling(&dst);
    let result = (|| {
        let guard = hot::Unfinished::new(&tmp);
        let mut file = env.create(kind, &tmp, m.artifacts.mem.bytes, &mut None)?;
        file.fill_from(Path::new(&old.path))?;
        file.finish()?;
        env.settle(kind, &tmp, &m.id, false);
        std::fs::rename(&tmp, &dst).map_err(|e| PropelError::io("rename", &tmp, e))?;
        guard.disarm();
        Ok(())
    })();
    if let Err(e) = result {
        env.release(kind, m.artifacts.mem.bytes);
        return Err(e);
    }
    let hot = HotTier {
        kind: kind.clone(),
        path: dst.to_string_lossy().into_owned(),
        extra: Map::new(),
    };
    m.artifacts.mem.tiers.hot = Some(hot.clone());
    write_manifest(store, m)?;
    remove_hot_file(store, Path::new(&old.path), &old.kind, env);
    Ok(hot)
}

/// Removes a hot file and hands its pages back. Returns the bytes freed. Only a file in a hot-tier
/// directory is touched, whatever path a manifest records.
pub(crate) fn remove_hot_file(store: &Store, path: &Path, kind: &HotKind, env: &dyn HotEnv) -> u64 {
    if !store.is_hot_path(path) {
        return 0;
    }
    let Ok(md) = std::fs::metadata(path) else {
        return 0;
    };
    let held = held_by(&md, kind);
    if std::fs::remove_file(path).is_ok() {
        env.release(kind, md.len());
        held
    } else {
        0
    }
}

/// What a hot file of `kind` takes up: all of the memory it stands for in RAM, on a disk what isn't a
/// hole.
fn held_by(md: &std::fs::Metadata, kind: &HotKind) -> u64 {
    #[cfg(unix)]
    if !kind.takes_ram() {
        return hot::taken(md);
    }
    let _ = kind;
    md.len()
}

/// [`held_by`] of the hot file `h` records; 0 without it.
fn hot_bytes(h: &HotTier) -> u64 {
    std::fs::metadata(&h.path).map_or(0, |md| held_by(&md, &h.kind))
}

/// What comes back once the idle hot file that `h` records goes: 2 MiB pages are reserved for all of it,
/// anywhere else its holes take nothing and, with no server on it, nobody is promised them
/// ([`crate::room::of_holes`]).
pub(crate) fn given_back_by(h: &HotTier) -> u64 {
    #[cfg(unix)]
    if h.kind != HotKind::Hugetlbfs {
        return std::fs::metadata(&h.path).map_or(0, |md| hot::taken(&md));
    }
    hot_bytes(h)
}

/// A hugetlbfs hot tier the daemon may drop at start to make room for an instance
/// ([`make_hot_headroom`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evictable {
    pub id: String,
    /// 2 MiB pages its hot file holds.
    pub pages: u64,
}

/// Why a snapshot's hot tier must stay where it is: neither evicted nor handed to a checkpoint
/// ([`hot_can_leave`], [`rehome_take`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotStays {
    /// Not ready (marked invalid).
    NotReady,
    /// It has values this build doesn't know (`unsupported_snapshot`): left as it is.
    Unsupported,
    /// No hot tier is recorded, or its file is gone or the wrong size.
    NoHotTier,
    /// Its hot tier isn't of the kind asked for.
    OtherKind,
    /// Memory-only: the hot tier is all it has.
    NoDiskTier,
    /// Its disk tier is still being written.
    DiskPending,
    /// Its recorded hot file is outside the hot-tier directories (never moved or removed).
    OutsideHotDirs,
    /// Live instances (but the one allowed) map it.
    InUse(usize),
    /// A restore holds its tier lock (preparing or mapping it).
    Locked,
}

impl std::fmt::Display for HotStays {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HotStays::NotReady => f.write_str("it isn't ready"),
            HotStays::Unsupported => f.write_str("it has values this engine doesn't know"),
            HotStays::NoHotTier => f.write_str("it has no hot tier"),
            HotStays::OtherKind => f.write_str("its hot tier is of another kind"),
            HotStays::NoDiskTier => f.write_str("it has no disk tier to re-warm from"),
            HotStays::DiskPending => f.write_str("its disk tier isn't written yet"),
            HotStays::OutsideHotDirs => f.write_str("its hot file is outside Propel's hot-tier directories"),
            HotStays::InUse(1) => f.write_str("in use by 1 other instance"),
            HotStays::InUse(n) => write!(f, "in use by {n} other instances"),
            HotStays::Locked => f.write_str("a restore is mapping it"),
        }
    }
}

/// Whether snapshot `m`'s hot tier (as `kind`; `None`: either) may leave it without losing anything
/// — evicted, or handed to a checkpoint of `tolerated`, the one live instance allowed to map it
/// (its mapping is what is kept): a ready snapshot with no values this build doesn't know, its
/// hot file present in a hot-tier directory, no live instance of `all` but `tolerated` mapping it
/// ([`crate::instance::hot_users_in`]: one queued for capacity maps nothing yet), and its disk
/// tier ready (a restore re-warms from it, [`ensure_hot`]). The disk tier is judged last, so
/// [`HotStays::DiskPending`] means that writing it is all that is missing. Eviction and a
/// hand-over check exactly this, again under the tier lock ([`drop_hot_record`]).
pub fn hot_can_leave(
    store: &Store,
    m: &Manifest,
    kind: Option<&HotKind>,
    all: &[crate::instance::Listed],
    tolerated: Option<&str>,
) -> std::result::Result<(), HotStays> {
    if m.state != SnapshotState::Ready {
        return Err(HotStays::NotReady);
    }
    if crate::eligibility::has_unsupported_values(m) {
        return Err(HotStays::Unsupported);
    }
    let Some(hot) = &m.artifacts.mem.tiers.hot else {
        return Err(HotStays::NoHotTier);
    };
    if hot_state(m) != HotState::Present {
        return Err(HotStays::NoHotTier);
    }
    if kind.is_some_and(|k| *k != hot.kind) {
        return Err(HotStays::OtherKind);
    }
    // A recorded path outside the hot dirs is never moved or removed: dropping its record frees
    // nothing.
    if !store.is_hot_path(Path::new(&hot.path)) {
        return Err(HotStays::OutsideHotDirs);
    }
    let others = crate::instance::hot_users_in(all, &m.id)
        .filter(|l| Some(l.id.as_str()) != tolerated)
        .count();
    if others > 0 {
        return Err(HotStays::InUse(others));
    }
    if disk_pending(m) {
        return Err(HotStays::DiskPending);
    }
    if !disk_ready(m) {
        return Err(HotStays::NoDiskTier);
    }
    Ok(())
}

/// The hugetlbfs hot tiers that can go ([`hot_can_leave`]: no live instance restores from them),
/// least recently used ([`last_used`]) first.
pub fn evictable_hot(store: &Store) -> Vec<Evictable> {
    evictable_as(store, Some(&HotKind::Hugetlbfs), &hot::PlainDirs)
}

fn evictable_as(store: &Store, kind: Option<&HotKind>, env: &dyn HotEnv) -> Vec<Evictable> {
    idle_hot(store, kind, &Ok(()), env)
}

/// The hot tiers (of `kind`; `None`: either) for which [`hot_can_leave`] says `verdict`, least
/// recently used ([`hot_in_use`]) first. A base's goes with that ([`drop_a_base`]).
fn idle_hot(
    store: &Store,
    kind: Option<&HotKind>,
    verdict: &std::result::Result<(), HotStays>,
    env: &dyn HotEnv,
) -> Vec<Evictable> {
    let instances = crate::instance::list_here(&store.instances());
    let idle = list(store)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|e| e.manifest.ok())
        .filter(|m| !crate::layers::is_base(m))
        .filter(|m| hot_can_leave(store, m, kind, &instances, None) == *verdict);
    by(|m| hot_in_use(store, m), idle)
        .into_iter()
        .map(|m| Evictable {
            pages: crate::hugepool::pages_for_bytes(
                (m.artifacts.mem.tiers.hot.as_ref()).map_or(0, |h| env.given_back_by(h)),
            ),
            id: m.id,
        })
        .collect()
}

/// A hot tier there is now ([`hot_tiers`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotTierNow {
    /// Its snapshot.
    pub id: String,
    /// What its file takes up, in RAM or on the disk.
    pub bytes: u64,
    /// It can go ([`hot_can_leave`]): nothing uses it, and a restore re-warms it.
    pub idle: bool,
    /// Its snapshot's last use ([`last_used`]).
    pub used: Timestamp,
    /// When it was last known to be in use ([`hot_in_use`]).
    pub last_in_use: Timestamp,
}

/// When `m`'s hot tier was last known to be in use: when a server last started from it
/// ([`last_used`]) and, for one on disk, as long as that ran ([`note_in_use`]).
fn hot_in_use(store: &Store, m: &Manifest) -> Timestamp {
    let used = last_used(store, m);
    let hot = m.artifacts.mem.tiers.hot.as_ref();
    hot.filter(|h| !h.kind.takes_ram())
        .and_then(|h| std::fs::symlink_metadata(&h.path).ok()?.modified().ok())
        .and_then(|t| Timestamp::try_from(t).ok())
        .map_or(used, |t| t.max(used))
}

/// Records, in its file's time, that snapshot `id`'s hot tier on disk is in use now.
pub fn note_in_use(store: &Store, id: &str) {
    let p = store.hot_path(&HotKind::Disk, id);
    let noted = std::fs::File::open(&p).and_then(|f| f.set_modified(std::time::SystemTime::now()));
    if let Err(e) = noted {
        crate::logln!("propel-engine serve: {}: {e}", p.display());
    }
}

/// Every hot tier there is, of either kind. Reads only the snapshots that have a hot file, so it
/// costs next to nothing without any.
pub fn hot_tiers(store: &Store) -> Vec<HotTierNow> {
    let hot: Vec<Manifest> = HotKind::ALL
        .iter()
        .flat_map(|k| children(&store.hot_dir(k)))
        .filter_map(|p| {
            let id = p.file_stem()?.to_str()?;
            let m = store::is_snapshot_id(id).then(|| load(store, id).ok())??;
            // The file it records, not a leftover of the other kind.
            let hot = m.artifacts.mem.tiers.hot.as_ref()?;
            (Path::new(&hot.path) == p).then_some(m)
        })
        .collect();
    if hot.is_empty() {
        return Vec::new();
    }
    let instances = crate::instance::list_here(&store.instances());
    hot.into_iter()
        .map(|m| HotTierNow {
            bytes: m.artifacts.mem.tiers.hot.as_ref().map_or(0, hot_bytes),
            idle: hot_can_leave(store, &m, None, &instances, None).is_ok(),
            used: last_used(store, &m),
            last_in_use: hot_in_use(store, &m),
            id: m.id,
        })
        .collect()
}

/// Drops snapshot `id`'s hot tier of either kind if it still can go ([`evict_hot`]), `why` for the
/// log. The caller holds the store lock (shared). The pages that went, `None` when it stays.
pub fn evict_idle(store: &Store, id: &str, why: impl std::fmt::Display, env: &dyn HotEnv) -> Option<u64> {
    match evict_hot_as(store, id, None, env) {
        Ok(pages) => pages.inspect(|pages| {
            crate::logln!(
                "propel-engine serve: evicted the idle hot tier of {id} ({} MiB): {why}; it re-warms from its disk tier",
                pages * crate::backing::HUGEPAGE_MIB
            );
        }),
        Err(e) => {
            crate::logln!("propel-engine serve: {id}: its idle hot tier stays: {e}");
            None
        }
    }
}

/// Drops the hot tiers in RAM that are on another filesystem than `kind`, the one this daemon's servers
/// restore from: an older engine's, or those of another `--memory-backing`. Nothing maps them, and a
/// restore warms them onto `kind` from the disk tier. One whose disk tier isn't written yet stays until
/// it is (call it again then); a memory-only one until a restore moves it there ([`convert_hot`]), as
/// that file is all there is of its memory. The caller holds the store lock (shared).
///
/// Returns the snapshots of those that stay.
pub fn evict_other_kinds(store: &Store, kind: &HotKind, env: &dyn HotEnv) -> BTreeSet<String> {
    evict_other_kinds_of(store, kind, None, env)
}

/// The hot tiers that a daemon finds as it starts and that its servers can't map ([`evict_other_kinds`]): those
/// that go at once, and those that can only later.
#[derive(Debug)]
pub struct Leftovers<E> {
    kind: HotKind,
    env: E,
    /// The snapshots of those that stayed so far. `None`: nobody has looked yet.
    stayed: Option<BTreeSet<String>>,
}

impl<E: HotEnv> Leftovers<E> {
    /// Of a daemon whose servers map hot tiers of `kind`.
    pub fn new(kind: HotKind, env: E) -> Leftovers<E> {
        Leftovers {
            kind,
            env,
            stayed: None,
        }
    }

    /// Drops those that can go now: as the daemon starts, and as each disk tier is written. What is there after
    /// the first time and wasn't before, this daemon put there itself, for servers that
    /// [fall back](crate::backing::BackingDecision::fallback) to it. That stays. The caller holds the store lock
    /// (shared).
    pub fn evict(&mut self, store: &Store) {
        let of = self.stayed.as_ref();
        self.stayed = Some(evict_other_kinds_of(store, &self.kind, of, &self.env));
    }
}

/// [`evict_other_kinds`], of the snapshots `of` alone if they are given.
fn evict_other_kinds_of(
    store: &Store,
    kind: &HotKind,
    of: Option<&BTreeSet<String>>,
    env: &dyn HotEnv,
) -> BTreeSet<String> {
    let mut stay = BTreeSet::new();
    for other in HotKind::ALL.iter().filter(|k| *k != kind && k.takes_ram()) {
        let there = || -> BTreeSet<String> {
            let files = children(&store.hot_dir(other));
            let ids = files.iter().filter(|p| !is_temp(p)).map(|p| hot::id_of(p));
            ids.filter(|id| of.is_none_or(|of| of.contains(id))).collect()
        };
        let ids = there();
        // Without one, no manifest is read.
        if ids.is_empty() {
            continue;
        }
        for t in evictable_as(store, Some(other), env) {
            if ids.contains(&t.id) {
                evict_idle(store, &t.id, format_args!("servers restore from {kind} now"), env);
            }
        }
        stay.extend(there());
    }
    stay
}

/// What becomes of `m`'s hot tier now that a client no longer needs it: `evict` tries to drop it
/// ([`evict_idle`]), and is only asked when it can go ([`hot_can_leave`]). A
/// [`Leaving`](CooledHot::Leaving) one is the caller's to drop later
/// ([`crate::daemon::keeper::unwanted`]).
pub fn cool(store: &Store, m: &Manifest, evict: impl FnOnce() -> bool) -> CooledHot {
    let all = crate::instance::list_here(&store.instances());
    match hot_can_leave(store, m, None, &all, None) {
        Ok(()) if evict() => CooledHot::Gone,
        // Something holds it for a moment: its disk tier's writer, or a restore.
        Ok(()) | Err(HotStays::DiskPending) => CooledHot::Leaving,
        Err(HotStays::NoHotTier) => CooledHot::Gone,
        Err(_) => CooledHot::Stays,
    }
}

/// A running daemon short of room (a spawn, a build, a hibernate or a checkpoint): drops the
/// least recently used ([`last_used`]) idle hot tier of either kind whose disk tier is ready —
/// never one in `except` (what the operation itself restores from), never one a live instance
/// restores from or a restore holds, never a memory-only one. The caller holds the store lock
/// (shared). Returns what went, `None` when nothing can.
pub fn evict_one(store: &Store, except: &[&str], env: &dyn HotEnv) -> Option<Evictable> {
    evict_one_as(store, None, except, env)
}

/// [`evict_one`], of `kind` alone if it is given.
fn evict_one_as(
    store: &Store,
    kind: Option<&HotKind>,
    except: &[&str],
    env: &dyn HotEnv,
) -> Option<Evictable> {
    for c in evictable_as(store, kind, env) {
        if except.contains(&c.id.as_str()) {
            continue;
        }
        if let Some(pages) = evict_idle(store, &c.id, "to make room", env) {
            return Some(Evictable { id: c.id, pages });
        }
    }
    None
}

/// What a capacity refusal is short of.
#[derive(Debug, Clone, Copy)]
struct Short {
    of: Resource,
    /// The kind of hot tier that gives it back, if not either.
    kind: Option<&'static HotKind>,
}

impl From<Resource> for Short {
    fn from(of: Resource) -> Short {
        Short { of, kind: None }
    }
}

/// What refusal `short` is short of: a dump that isn't in RAM goes to the store's disk.
fn short_of(short: &PropelError, env: &dyn HotEnv) -> Short {
    match short {
        PropelError::CapacityExhausted { resource, .. } if resource.starts_with(hot::DUMP_SPACE) => {
            Resource::Disk.into()
        }
        _ => Short {
            of: Resource::Memory,
            kind: kind_for(short, env),
        },
    }
}

/// The kind of hot tier that goes for refusal `short`, if not either: where what the 2 MiB pool can't grow for is in
/// small pages instead ([`HotEnv::falls_back`]), only what gives such pages back. RAM in small pages is what there is
/// enough of, and the other snapshot's next start would have to load its memory again.
fn kind_for(short: &PropelError, env: &dyn HotEnv) -> Option<&'static HotKind> {
    small_pages_do(short, env.falls_back()).then_some(&HotKind::Hugetlbfs)
}

/// Whether small pages do for what `short` refuses 2 MiB ones: the memory is there, but in pieces, and what asked for
/// it `falls_back`.
pub fn small_pages_do(short: &PropelError, falls_back: bool) -> bool {
    falls_back && crate::hugepool::in_pieces(short).is_some()
}

/// How much of `what` snapshot `m`, which nobody uses, takes in bytes.
fn taken_by(store: &Store, m: &Manifest, what: Short) -> u64 {
    let in_ram = m.artifacts.mem.tiers.hot.as_ref().filter(|h| h.kind.takes_ram());
    match what.of {
        Resource::Memory => in_ram
            .filter(|h| what.kind.is_none_or(|k| h.kind == *k))
            .map_or(0, given_back_by),
        Resource::Disk => snapshot_bytes(store, m) - in_ram.map_or(0, hot_bytes),
    }
}

/// The bases that nobody uses and that go ([`crate::layers::surplus`]), in their order, with why and what
/// that frees in bytes: those kept for nothing or, if the host is `short_of` something, all that take some of it. One
/// that a build has restored isn't among them: it can't go, so nobody may count on what it takes.
fn idle_bases(
    store: &Store,
    host: Option<&HostFacts>,
    now: Timestamp,
    short_of: Option<Short>,
) -> Result<Vec<(Manifest, &'static str, u64)>> {
    let all = list(store)?;
    let mut going = surplus_bases(store, &all, host, now, short_of.is_some());
    let instances = crate::instance::list_here(&store.instances());
    let is_free = |id: &str| matches!(crate::fsx::try_lock_file(&tier_lock_path(store, id)), Ok(Some(_)));
    going.retain(|(id, _)| crate::instance::dependents_in(&instances, id).next().is_none() && is_free(id));
    let mut bases: BTreeMap<_, _> = all
        .into_iter()
        .filter_map(Entry::ok)
        .map(|m| (m.id.clone(), m))
        .collect();
    let going = going
        .into_iter()
        .filter_map(|(id, why)| Some((bases.remove(&id)?, why)));
    Ok(going
        .map(|(m, why)| {
            let frees = taken_by(store, &m, short_of.unwrap_or(Resource::Disk.into()));
            (m, why, frees)
        })
        .filter(|(_, _, frees)| short_of.is_none() || *frees > 0)
        .collect())
}

/// Removes the first of the bases that go ([`crate::layers::surplus`]) and that no build, no instance and
/// nobody of `except` uses: one kept for nothing or, if the host is `short_of` something, whichever takes
/// some of it. They are Propel's own, so they go before anything of a user's does. The caller holds the
/// store lock (shared). Answers its id; `None`: there is none.
pub fn drop_a_base(
    store: &Store,
    except: &[&str],
    host: Option<&HostFacts>,
    now: Timestamp,
    short_of: Option<Resource>,
    env: &dyn HotEnv,
) -> Option<String> {
    drop_a_base_for(store, except, host, now, short_of.map(Short::from), env)
}

fn drop_a_base_for(
    store: &Store,
    except: &[&str],
    host: Option<&HostFacts>,
    now: Timestamp,
    short_of: Option<Short>,
    env: &dyn HotEnv,
) -> Option<String> {
    let drop_it = |m: &Manifest, why: &str, frees: u64| -> Result<bool> {
        let id = &m.id;
        // A build holds it while its VM is there.
        let Some(_alone) = crate::fsx::try_lock_file(&tier_lock_path(store, id))? else {
            return Ok(false);
        };
        if !crate::instance::dependents(&store.instances(), id).is_empty() {
            return Ok(false);
        }
        let what = short_of.map_or(Resource::Disk, |s| s.of);
        with_room_back(store, what, frees, || remove(store, id, Some(m), env))?;
        crate::logln!(
            "propel-engine serve: removed the base {id} ({} MiB): {why}",
            frees >> 20
        );
        Ok(true)
    };
    let bases = idle_bases(store, host, now, short_of)
        .inspect_err(|e| crate::logln!("propel-engine serve: bases stay: {e}"))
        .ok()?;
    let mut bases = bases
        .into_iter()
        .filter(|(m, ..)| !except.contains(&m.id.as_str()));
    let gone = bases.find(|(m, why, frees)| {
        drop_it(m, why, *frees).unwrap_or_else(|e| {
            crate::logln!("propel-engine serve: the base {} stays: {e}", m.id);
            false
        })
    });
    gone.map(|(m, ..)| m.id)
}

/// Makes some of the room that refusal `short` names: a base goes ([`drop_a_base`]) or, without one, an idle
/// hot tier ([`evict_one`]). Unless even all of them together couldn't cover it
/// ([`eviction_could_help`]): a request too big for the host leaves them alone. Answers whose went.
pub fn evict_one_for(
    store: &Store,
    except: &[&str],
    env: &dyn HotEnv,
    short: &PropelError,
) -> Option<String> {
    if !eviction_could_help(store, except, env, short) {
        return None;
    }
    let (what, now) = (short_of(short, env), Timestamp::now());
    if let Some(id) = drop_a_base_for(store, except, None, now, Some(what), env) {
        return Some(id);
    }
    let bytes = shortfall_mib(short).unwrap_or(0) << 20;
    let evict = || evict_one_as(store, what.kind, except, env);
    with_room_back(store, what.of, bytes, evict).map(|e| e.id)
}

/// Runs `attempt`, which takes space for a dump on the store's disk, again for as long as that is refused for
/// space and a base goes for it, if there is enough of them. Hot tiers in RAM are no help there. The caller
/// holds the store lock (shared).
pub fn with_space_of_bases<T>(
    store: &Store,
    env: &dyn HotEnv,
    attempt: impl FnMut() -> Result<T>,
) -> Result<T> {
    crate::instance::with_eviction(attempt, |short| {
        let disk = Resource::Disk;
        let is_enough = shortfall_mib(short).is_some_and(|mib| bases_mib(store, &[], disk.into()) >= mib);
        short_of(short, env).of == disk
            && is_enough
            && drop_a_base(store, &[], None, Timestamp::now(), Some(disk), env).is_some()
    })
}

/// `remove`, and then until `bytes` of `what` that frees are there. RAM is at once, if no hot tier is on a disk.
fn with_room_back<T>(store: &Store, what: Resource, bytes: u64, remove: impl FnOnce() -> T) -> T {
    // They are on macOS alone, and their directory is only there.
    let hot = store.hot_dir(&HotKind::Disk);
    let dir = match what {
        Resource::Disk => store.snapshots_dir(),
        Resource::Memory => hot,
    };
    let room = dir.exists().then(|| hot::RoomBack::before(&dir));
    let gone = remove();
    if let Some(room) = room {
        room.wait(bytes);
    }
    gone
}

/// Whether the bases that nobody uses and every idle hot tier but `except`'s could cover the shortfall
/// capacity refusal `short` names (in 2 MiB pages or MiB: either frees RAM, and a hot tier's pages go
/// back to the kernel). One for anything else (slots, instances) never evicts.
pub fn eviction_could_help(store: &Store, except: &[&str], env: &dyn HotEnv, short: &PropelError) -> bool {
    let Some(short_mib) = shortfall_mib(short) else {
        return false;
    };
    let evictable = can_go_mib(store, except, env, short);
    evictable > 0 && evictable >= short_mib
}

/// What of the room that refusal `short` names can be had now, in MiB.
fn can_go_mib(store: &Store, except: &[&str], env: &dyn HotEnv, short: &PropelError) -> u64 {
    let what = short_of(short, env);
    bases_mib(store, except, what) + mib_of(&evictable_as(store, what.kind, env), except)
}

/// How much of `what` the bases take that can go now, in MiB.
fn bases_mib(store: &Store, except: &[&str], what: Short) -> u64 {
    let bases = idle_bases(store, None, Timestamp::now(), Some(what)).unwrap_or_default();
    let taken = bases
        .iter()
        .filter(|(m, ..)| !except.contains(&m.id.as_str()))
        .map(|(_, _, frees)| frees);
    taken.sum::<u64>() >> 20
}

/// The idle hot tiers (but `except`'s) whose disk tier is still to be written, when evicting
/// them once it is — with every idle tier evictable now — could cover refusal `short`: what a
/// request short of room has finished ([`crate::daemon::disk::DiskJobs::rush`]) before it is
/// refused. Empty when they couldn't, or there are none, or where small pages do at once ([`HotEnv::falls_back`]).
pub fn evictable_once_written(
    store: &Store,
    except: &[&str],
    env: &dyn HotEnv,
    short: &PropelError,
) -> Vec<String> {
    let Some(short_mib) = shortfall_mib(short).filter(|_| kind_for(short, env).is_none()) else {
        return Vec::new();
    };
    let pending: Vec<Evictable> = idle_hot(store, None, &Err(HotStays::DiskPending), env)
        .into_iter()
        .filter(|c| !except.contains(&c.id.as_str()))
        .collect();
    let all = mib_of(&pending, except) + can_go_mib(store, except, env, short);
    if pending.is_empty() || all < short_mib {
        return Vec::new();
    }
    pending.into_iter().map(|c| c.id).collect()
}

/// How far short capacity refusal `short` is, in MiB (2 MiB pages or MiB: either is RAM, and a
/// hot tier's pages go back to the kernel); `None` for anything else (slots, instances).
pub(crate) fn shortfall_mib(short: &PropelError) -> Option<u64> {
    let PropelError::CapacityExhausted {
        unit,
        need,
        available,
        ..
    } = short
    else {
        return None;
    };
    match unit.as_str() {
        "pages" => Some(need.saturating_sub(*available) * crate::backing::HUGEPAGE_MIB),
        "MiB" => Some(need.saturating_sub(*available)),
        _ => None,
    }
}

fn mib_of(tiers: &[Evictable], except: &[&str]) -> u64 {
    tiers
        .iter()
        .filter(|c| !except.contains(&c.id.as_str()))
        .map(|c| c.pages * crate::backing::HUGEPAGE_MIB)
        .sum()
}

/// Drops snapshot `id`'s hot tier, if it still can go ([`hot_can_leave`]): its manifest is
/// re-committed without it first (a restore then re-warms it from the disk tier), then the file
/// is removed and its pages handed back. Under the snapshot's tier lock, not waited for: `None`
/// when someone holds it (a restore preparing or mapping it) or the tier can no longer go.
/// Returns the pages freed.
pub fn evict_hot(store: &Store, id: &str, env: &dyn HotEnv) -> Result<Option<u64>> {
    evict_hot_as(store, id, Some(&HotKind::Hugetlbfs), env)
}

fn evict_hot_as(store: &Store, id: &str, kind: Option<&HotKind>, env: &dyn HotEnv) -> Result<Option<u64>> {
    let (hot, _alone) = match drop_hot_record(store, id, kind, None)? {
        Ok(taken) => taken,
        Err(_) => return Ok(None),
    };
    let bytes = remove_hot_file(store, Path::new(&hot.path), &hot.kind, env);
    Ok(Some(crate::hugepool::pages_for_bytes(bytes)))
}

/// What eviction and a checkpoint's hand-over share: under snapshot `id`'s tier lock (taken here,
/// not waited for: a restore preparing or mapping it holds it), `id` is re-read and, if its hot
/// tier may leave ([`hot_can_leave`], `tolerated` the one live instance allowed to map it), its
/// manifest is re-committed without the tier. Returns the tier dropped and the lock, held for
/// what the caller does with the file (remove it, or move it). The file is untouched: a crash
/// from here leaves it unrecorded in a hot-tier directory, an orphan the daemon's start sweeps.
fn drop_hot_record(
    store: &Store,
    id: &str,
    kind: Option<&HotKind>,
    tolerated: Option<&str>,
) -> Result<std::result::Result<(HotTier, crate::fsx::FileLock), HotStays>> {
    let Some(alone) = crate::fsx::try_lock_file(&tier_lock_path(store, id))? else {
        return Ok(Err(HotStays::Locked));
    };
    let mut m = load(store, id)?;
    // A live instance may have started restoring from it since it was listed (one admitted
    // since pins it too, so the lock above was not taken).
    let all = crate::instance::list_here(&store.instances());
    if let Err(why) = hot_can_leave(store, &m, kind, &all, tolerated) {
        return Ok(Err(why));
    }
    let Some(hot) = m.artifacts.mem.tiers.hot.take() else {
        return Ok(Err(HotStays::NoHotTier));
    };
    write_manifest(store, &m)?;
    Ok(Ok((hot, alone)))
}

/// A parent's hot file handed to its checkpoint ([`rehome_take`]): where it is now, and the
/// record its parent had, for [`rehome_give_back`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rehomed {
    /// The parent snapshot.
    pub parent: String,
    /// Its hot tier as its manifest recorded it (the path the file came from).
    pub hot: HotTier,
    /// Where the file is now: the checkpoint's hot path.
    pub path: PathBuf,
}

/// A checkpoint of instance `source` takes over its parent snapshot `parent`'s hugetlbfs hot file
/// as its own new hot tier at `to`, rather than a second copy of the memory: only when the
/// parent's disk tier is ready (it re-warms from it) and `source` is the only live instance
/// mapping it, under the parent's tier lock, not waited for ([`drop_hot_record`], as an eviction).
/// The parent's manifest drops the tier first, then the file moves; the VM's mapping follows the
/// inode, so nothing changes for it. The file is not written here: until the checkpoint writes
/// it, it is the parent's memory byte for byte, and [`rehome_give_back`] returns it.
///
/// Crash order: after the manifest, before the rename, the file is unrecorded at the parent's
/// path; after the rename, unrecorded at `to` (no manifest names it before the checkpoint's
/// commit). Either way an orphan the daemon's start sweeps; the parent keeps its disk tier.
pub fn rehome_take(
    store: &Store,
    parent: &str,
    source: &str,
    to: &Path,
) -> Result<std::result::Result<Rehomed, HotStays>> {
    let (hot, _alone) = match drop_hot_record(store, parent, Some(&HotKind::Hugetlbfs), Some(source))? {
        Ok(taken) => taken,
        Err(why) => return Ok(Err(why)),
    };
    let from = PathBuf::from(&hot.path);
    let r = Rehomed {
        parent: parent.to_owned(),
        hot,
        path: to.to_path_buf(),
    };
    if let Err(e) = std::fs::rename(&from, to) {
        // Still where it was: the record goes back (the lock is still held).
        let mut m = load(store, parent)?;
        m.artifacts.mem.tiers.hot = Some(r.hot);
        write_manifest(store, &m)?;
        return Err(PropelError::io("rename", &from, e));
    }
    Ok(Ok(r))
}

/// What [`rehome_give_back`] did with the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GaveBack {
    /// Back at its parent's path, recorded in its manifest again.
    Returned,
    /// Removed (its pages handed back): the parent has a hot tier again meanwhile (a restore
    /// re-warmed it), or it couldn't be recorded.
    Removed,
}

/// A checkpoint that never wrote the file it took over ([`rehome_take`]) gives it back: under the
/// parent's tier lock (waited for: a re-warm holds it only for that), the file is renamed to its
/// parent's path and the parent's manifest records it again — rename first, so a crash in
/// between leaves an orphan the start sweeps, never a record of a missing file. When the parent
/// has a hot tier again meanwhile, or something is at its path, ours is removed instead, and so
/// it is once `stop` says the daemon is going (nothing is lost: the parent's disk tier stays).
pub fn rehome_give_back(store: &Store, r: &Rehomed, env: &dyn HotEnv, stop: impl Fn() -> bool) -> GaveBack {
    let remove = |p: &Path| {
        remove_hot_file(store, p, &r.hot.kind, env);
        GaveBack::Removed
    };
    let lock = tier_lock_path(store, &r.parent);
    let Ok(Some(_alone)) = crate::fsx::lock_file_polled(&lock, crate::fsx::LockKind::Exclusive, stop) else {
        return remove(&r.path);
    };
    let Ok(mut m) = load(store, &r.parent) else {
        return remove(&r.path);
    };
    let back = Path::new(&r.hot.path);
    if m.artifacts.mem.tiers.hot.is_some() || std::fs::symlink_metadata(back).is_ok() {
        return remove(&r.path);
    }
    if std::fs::rename(&r.path, back).is_err() {
        return remove(&r.path);
    }
    m.artifacts.mem.tiers.hot = Some(r.hot.clone());
    if write_manifest(store, &m).is_err() {
        // Unrecorded at the parent's path: it would only be an orphan.
        return remove(back);
    }
    GaveBack::Returned
}

/// `snapshots push --drop-local`: snapshot `id`'s memory leaves this host once its remote tier
/// is ready — the manifest is re-committed without the hot and disk tiers first (a restore then
/// pages from the store), then the hot file and `mem.chunks` go. `mem.index.json` stays: a lazy
/// restore reads it locally (pinned by the remote tier's `index_sha256`). Waits for the tier
/// lock, then refuses `in_use` while `dependents` (asked under it, so no restore that waited for
/// it is missed) names a live instance restoring from it. Returns the bytes freed.
pub fn drop_local_memory(
    store: &Store,
    id: &str,
    env: &dyn HotEnv,
    dependents: &dyn Fn() -> Vec<String>,
) -> Result<u64> {
    let _l = crate::fsx::lock_file(&tier_lock_path(store, id))?;
    let deps = dependents();
    if !deps.is_empty() {
        return Err(PropelError::InUse {
            kind: "snapshot".into(),
            id: id.into(),
            dependents: deps,
        });
    }
    let mut m = load(store, id)?;
    if crate::eligibility::remote_ready(&m).is_none() {
        return Err(PropelError::InvalidArgument(format!(
            "snapshot {id} has no ready remote tier: push it before dropping its local memory"
        )));
    }
    if disk_pending(&m) {
        return Err(PropelError::InvalidArgument(format!(
            "snapshot {id}: its disk tier is still being written"
        )));
    }
    let hot = m.artifacts.mem.tiers.hot.take();
    let had_disk = m.artifacts.mem.tiers.disk.take().is_some();
    if hot.is_none() && !had_disk {
        return Ok(0);
    }
    write_manifest(store, &m)?;
    let mut freed = 0;
    if let Some(h) = hot {
        freed += remove_hot_file(store, Path::new(&h.path), &h.kind, env);
    }
    let chunks = store.snapshot_dir(id).join(store::MEM_CHUNKS);
    if let Ok(md) = std::fs::metadata(&chunks) {
        remove_any(&chunks)?;
        freed += md.len();
    }
    Ok(freed)
}

/// The daemon's start with less than `want` pages free beyond its hot snapshots (`free`):
/// evicts the least recently used hugetlbfs hot tiers that have a ready disk tier until `want` is free, so
/// Propel's own cache never keeps an instance (or the daemon) from starting. Never a
/// memory-only snapshot, never one a live instance restores from. Takes the store lock
/// (shared, not waited for); returns what was evicted — up to a failure too, which ends it
/// (logged).
pub fn make_hot_headroom(store: &Store, free: u64, want: u64, env: &dyn HotEnv) -> Result<Vec<Evictable>> {
    let _store = store.try_lock_shared()?;
    let mut evicted = Vec::new();
    let mut have = free;
    for c in evictable_hot(store) {
        if have >= want {
            break;
        }
        match evict_hot(store, &c.id, env) {
            Ok(Some(pages)) => {
                have += pages;
                evicted.push(Evictable { id: c.id, pages });
            }
            Ok(None) => {}
            Err(e) => {
                crate::logln!(
                    "propel-engine serve: warning: the hot tier of {} stays ({e})",
                    c.id
                );
                break;
            }
        }
    }
    Ok(evicted)
}

/// Bytes under `p` (no symlinks followed); 0 when it is gone.
pub fn disk_usage(p: &Path) -> u64 {
    let Ok(md) = std::fs::symlink_metadata(p) else {
        return 0;
    };
    if !md.is_dir() {
        return md.len();
    }
    std::fs::read_dir(p)
        .map(|rd| rd.filter_map(|e| e.ok()).map(|e| disk_usage(&e.path())).sum())
        .unwrap_or(0)
}

/// Every hot file that may belong to snapshot `id` (each kind's path, and the recorded one).
fn hot_files(store: &Store, id: &str, m: Option<&Manifest>) -> Vec<(PathBuf, HotKind)> {
    let mut v: Vec<_> = HotKind::ALL.map(|k| (store.hot_path(&k, id), k)).into();
    if let Some(h) = m.and_then(|m| m.artifacts.mem.tiers.hot.as_ref()) {
        let p = PathBuf::from(&h.path);
        if !v.iter().any(|(q, _)| *q == p) {
            v.push((p, h.kind.clone()));
        }
    }
    v
}

/// Removes snapshot `id` (manifest first, so it is invisible at once), its hot file and its dir.
/// Returns the bytes freed.
pub fn remove(store: &Store, id: &str, m: Option<&Manifest>, env: &dyn HotEnv) -> Result<u64> {
    let dir = store.snapshot_dir(id);
    let mut freed = disk_usage(&dir);
    remove_any(&dir.join(store::MANIFEST))?;
    for (p, kind) in hot_files(store, id, m) {
        freed += remove_hot_file(store, &p, &kind, env);
    }
    remove_any(&dir)?;
    Ok(freed)
}

/// `snapshots rm`: refused with `in_use` while a live instance restores from it (`--force`
/// kills those first). The one way to remove what [`prune`] keeps because it can't tell what it is.
pub fn rm(store: &Store, arg: &str, host: Option<&HostFacts>, env: &dyn HotEnv) -> Result<(String, u64)> {
    let (id, m) = find_any(store, arg, host, Timestamp::now())?;
    let deps = crate::instance::dependents(&store.instances(), &id);
    if !deps.is_empty() {
        return Err(PropelError::InUse {
            kind: "snapshot".into(),
            id,
            dependents: deps,
        });
    }
    let freed = remove(store, &id, m.as_ref(), env)?;
    Ok((id, freed))
}

/// Why `prune` removes something.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PruneReason {
    /// An interrupted build or commit (staging dirs, bake scratch, temp files).
    Leftover,
    /// A snapshot dir without a manifest, or with a malformed one.
    Broken,
    /// `state` is `invalid`.
    Invalid,
    /// Memory-only and its hot file is gone: it can never be restored.
    Lost,
    Expired,
    /// Not eligible on this host.
    Stale,
    /// `--verify` found a file whose content isn't the manifest's.
    Corrupt,
    /// Beyond `--keep-last` for its name, or a base that no build is likely to use.
    Superseded,
    /// A hot file no snapshot records.
    OrphanHot,
    /// No remaining snapshot needs it (recipes, images, blobs).
    Unreferenced,
}

impl PruneReason {
    pub fn as_str(self) -> &'static str {
        match self {
            PruneReason::Leftover => "leftover",
            PruneReason::Broken => "broken",
            PruneReason::Invalid => "invalid",
            PruneReason::Lost => "lost",
            PruneReason::Expired => "expired",
            PruneReason::Stale => "stale",
            PruneReason::Corrupt => "corrupt",
            PruneReason::Superseded => "superseded",
            PruneReason::OrphanHot => "orphan_hot",
            PruneReason::Unreferenced => "unreferenced",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pruned {
    /// A snapshot id, or the path relative to the store home (or run dir).
    pub what: String,
    pub reason: PruneReason,
    pub bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// What `prune` did (or, with `dry_run`, would do).
#[derive(Debug, Clone, PartialEq)]
pub struct PruneReport {
    pub dry_run: bool,
    pub removed: Vec<Pruned>,
    pub freed_bytes: u64,
    /// Snapshots that remain.
    pub kept: Vec<String>,
    /// What was left alone and why (a manifest this build can't read blocks collection).
    pub warnings: Vec<String>,
}

impl PruneReport {
    pub fn to_api(&self) -> PruneResponse {
        PruneResponse {
            removed: self.removed.iter().map(|p| p.what.clone()).collect(),
            freed_bytes: self.freed_bytes,
        }
    }
}

/// The `--json` shape: the API response (`removed` ids/paths, `freed_bytes`) plus the details.
impl Serialize for PruneReport {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct View<'a> {
            #[serde(flatten)]
            api: PruneResponse,
            dry_run: bool,
            details: &'a [Pruned],
            kept: &'a [String],
            warnings: &'a [String],
        }
        View {
            api: self.to_api(),
            dry_run: self.dry_run,
            details: &self.removed,
            kept: &self.kept,
            warnings: &self.warnings,
        }
        .serialize(s)
    }
}

/// The `--json` shape back (what the CLI renders from the daemon's answer).
impl<'de> Deserialize<'de> for PruneReport {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct View {
            freed_bytes: u64,
            #[serde(default)]
            dry_run: bool,
            #[serde(default)]
            details: Vec<Pruned>,
            #[serde(default)]
            kept: Vec<String>,
            #[serde(default)]
            warnings: Vec<String>,
        }
        let v = View::deserialize(d)?;
        Ok(PruneReport {
            dry_run: v.dry_run,
            removed: v.details,
            freed_bytes: v.freed_bytes,
            kept: v.kept,
            warnings: v.warnings,
        })
    }
}

fn children(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.path()).collect())
        .unwrap_or_default();
    v.sort();
    v
}

fn file_name(p: &Path) -> String {
    p.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

fn is_temp(p: &Path) -> bool {
    crate::fsx::is_temp_sibling(&file_name(p))
}

/// What prune will remove, and how.
#[derive(Debug)]
enum Action {
    /// A whole snapshot ([`remove`]).
    Snapshot(String, Option<Box<Manifest>>),
    /// A hot file nothing records.
    Hot(PathBuf, HotKind),
    /// Any other path.
    Path(PathBuf),
}

struct Plan<'a> {
    store: &'a Store,
    items: Vec<(Action, Pruned)>,
}

impl Plan<'_> {
    fn rel(&self, p: &Path) -> String {
        p.strip_prefix(&self.store.home)
            .or_else(|_| p.strip_prefix(&self.store.run))
            .unwrap_or(p)
            .to_string_lossy()
            .into_owned()
    }

    fn path(&mut self, p: PathBuf, reason: PruneReason) {
        let pruned = Pruned {
            what: self.rel(&p),
            reason,
            bytes: disk_usage(&p),
            detail: None,
        };
        self.items.push((Action::Path(p), pruned));
    }

    fn snapshot(&mut self, id: String, m: Option<Manifest>, reason: PruneReason, detail: Option<String>) {
        let bytes = match &m {
            Some(m) => snapshot_bytes(self.store, m),
            None => disk_usage(&self.store.snapshot_dir(&id)),
        };
        let pruned = Pruned {
            what: id.clone(),
            reason,
            bytes,
            detail,
        };
        self.items.push((Action::Snapshot(id, m.map(Box::new)), pruned));
    }

    fn doomed_hot(&self) -> HashSet<PathBuf> {
        self.items
            .iter()
            .filter_map(|(a, _)| match a {
                Action::Snapshot(id, m) => Some(hot_files(self.store, id, m.as_deref())),
                _ => None,
            })
            .flatten()
            .map(|(p, _)| p)
            .collect()
    }
}

/// Why a snapshot is stale: every reason it can't restore here but its expiry, which is
/// `keep_expired`'s alone to keep (an expired snapshot is ineligible too).
/// The stale field naming a snapshot of the other backend ([`prune`] keeps those).
const OTHER_BACKEND: &str = "fingerprint.vmm.name";

fn stale_fields(el: &crate::eligibility::Eligibility) -> Vec<&str> {
    el.reasons
        .iter()
        .filter(|r| r.kind != IneligibleKind::Expired)
        .map(|r| r.field.as_str())
        .collect()
}

/// A [`prune`] request it would refuse (`invalid_argument`): checked before anything is
/// stopped for it.
pub fn check_prune(req: &PruneRequest) -> Result<()> {
    if req.keep_last == Some(0) {
        return Err(PropelError::InvalidArgument(
            "keep_last must be at least 1 (a snapshot is removed outright by id: `DELETE /v1/snapshots/{id}`)"
                .into(),
        ));
    }
    if req.remote
        && (req.keep_last.is_some()
            || req.verify
            || req.keep_expired
            || req.keep_stale
            || req.grace_s.is_some())
    {
        return Err(PropelError::InvalidArgument(
            "a remote prune takes only `dry_run`: `keep_last`, `verify`, `keep_*` and `grace_s` judge the local store"
                .into(),
        ));
    }
    match req.contradiction() {
        Some(why) => Err(PropelError::InvalidArgument(why.into())),
        None => Ok(()),
    }
}

/// `snapshots prune`. Always removes leftovers of interrupted operations, snapshot dirs without
/// a manifest or with a malformed one, `invalid` and lost (memory-only, hot file gone)
/// snapshots, orphan hot files and unreferenced recipes, images and blobs (but those changed
/// within `grace_s` of `now`); expired and stale
/// (needs `host`) snapshots unless `keep_expired` / `keep_stale` (never another backend's:
/// `vmm.name` differs). `keep_last` and `verify` remove more. A snapshot this build can't fully judge
/// (a newer schema or unknown values) is never removed. The caller holds the store lock
/// exclusively. `short` as for [`crate::layers::surplus`]: the disk is nearly full.
pub fn prune(
    store: &Store,
    req: &PruneRequest,
    host: Option<&HostFacts>,
    now: Timestamp,
    short: bool,
    env: &dyn HotEnv,
) -> Result<PruneReport> {
    prune_as(store, req, host, now, short, env, None)
}

/// How long the daemon's own cleanup ([`prune_unasked`]) leaves an expired snapshot, since a spawn
/// may still ask to rebuild it from its recorded recipe (`rebuild_stale`), and a file nothing
/// references.
pub const UNASKED_GRACE: std::time::Duration = std::time::Duration::from_secs(3 * 24 * 3600);

/// What the daemon prunes by itself: snapshots that expired more than [`UNASKED_GRACE`] ago, bases that no
/// build is likely to use ([`crate::layers::surplus`]; `short`: the disk is nearly full),
/// leftovers of interrupted operations (hot files no snapshot records among them), and recipes,
/// images, blobs and caches that nothing references and that haven't changed for as long. Never a
/// snapshot for another reason (stale, invalid, lost, its manifest damaged): those may still be
/// rebuilt, or looked into. The caller holds the store lock exclusively; a `dry_run`, whose report
/// is then only a hint, needs none. Ends early, with what it removed, once `stop` is set.
pub fn prune_unasked(
    store: &Store,
    now: Timestamp,
    dry_run: bool,
    short: bool,
    env: &dyn HotEnv,
    stop: &AtomicBool,
) -> Result<PruneReport> {
    let req = PruneRequest {
        dry_run,
        keep_stale: true,
        grace_s: Some(UNASKED_GRACE.as_secs()),
        ..PruneRequest::default()
    };
    prune_as(store, &req, None, now, short, env, Some(stop))
}

/// [`prune`], or with a `stop` [`prune_unasked`].
fn prune_as(
    store: &Store,
    req: &PruneRequest,
    host: Option<&HostFacts>,
    now: Timestamp,
    short: bool,
    env: &dyn HotEnv,
    stop: Option<&AtomicBool>,
) -> Result<PruneReport> {
    check_prune(req)?;
    let mut plan = Plan {
        store,
        items: Vec::new(),
    };
    let unasked = stop.is_some();
    // A snapshot that expired before this goes.
    let expired_by = if unasked {
        let kept = jiff::SignedDuration::try_from(UNASKED_GRACE).map_err(PropelError::internal)?;
        now.checked_sub(kept).map_err(PropelError::internal)?
    } else {
        now
    };
    let mut warnings = Vec::new();
    // Collection of what snapshots reference; off while any snapshot can't be read.
    let mut gc = true;

    // 1. Leftovers of interrupted operations (no build runs while the lock is held).
    for p in children(&store.snapshots_dir().join(store::STAGING)) {
        plan.path(p, PruneReason::Leftover);
    }
    for p in children(&store.shm_staging_dir())
        .into_iter()
        .chain(children(&store.dump_dir()))
    {
        plan.path(p, PruneReason::Leftover);
    }
    for p in children(&store.images_dir()) {
        if Store::is_image_tmp(&file_name(&p)) || is_temp(&p) {
            plan.path(p, PruneReason::Leftover);
        }
    }
    for p in stamp::stale_records(store) {
        plan.path(p, PruneReason::Leftover);
    }
    for p in children(&store.patched_dir())
        .into_iter()
        .chain(children(&store.worlds_dir()))
    {
        // A tree or tar a crash left half-written, or a record's temp sibling.
        if Store::is_image_tmp(&file_name(&p)) || is_temp(&p) {
            plan.path(p, PruneReason::Leftover);
        }
    }
    for dir in [store.blobs_dir(), store.snapshots_dir(), store.home.clone()]
        .into_iter()
        .chain(store.index_dirs())
    {
        for p in children(&dir).into_iter().filter(|p| is_temp(p)) {
            plan.path(p, PruneReason::Leftover);
        }
    }

    // 2. Snapshots. One a live instance restores from is kept whatever else holds (its memory is
    // mapped or served; `reset` restores it again).
    let instances = crate::instance::list_here(&store.instances());
    // A volume's committed hibernate snapshot (and an asleep instance's) is its RAM: kept whatever
    // else holds, as `rm` refuses it (`rm --force` is the way to drop it).
    // An unreadable volume record may name any of them: then every hibernate snapshot is kept.
    let volume_scan = crate::volume::scan(store);
    let volumes = &volume_scan.ok;
    let unsure_volumes = volume_scan.unsure();
    let asleep: Vec<crate::instance::Record> = crate::instance::persisted(store)
        .into_iter()
        .filter(|r| r.instance.state == propel_proto::api::InstanceState::Asleep)
        .collect();
    let in_use = |id: &str| -> Vec<String> {
        let live = crate::instance::dependents_in(&instances, id).map(|l| l.id.clone());
        let vols = volumes
            .iter()
            .filter(|v| v.committed_snapshot.as_deref() == Some(id))
            .map(|v| format!("volume {}", v.label()));
        let sleeping = asleep
            .iter()
            .filter(|r| r.instance.snapshot == id)
            .map(|r| r.instance.id.clone());
        live.chain(vols).chain(sleeping).collect()
    };
    let mut survivors: Vec<Manifest> = Vec::new();
    let mut verifier = Verifier::default();
    let entries = list(store)?;
    // With `keep_stale` a base that nothing here can use is a stale snapshot like any.
    let judge = host.filter(|_| req.removes_stale());
    let mut surplus: BTreeMap<_, _> = surplus_bases(store, &entries, judge, now, short)
        .into_iter()
        .collect();
    for e in entries {
        let m = match e.manifest {
            Ok(m) => m,
            Err((unusable, err))
                if unusable == Unusable::Unknown || (unasked && unusable == Unusable::Malformed) =>
            {
                warnings.push(format!(
                    "kept {0}: {err}; nothing it may reference was collected (`propel-engine snapshots rm {0}` removes it)",
                    e.id
                ));
                gc = false;
                continue;
            }
            Err((_, err)) => {
                let detail = match err {
                    PropelError::NotFound { .. } => "no manifest".to_owned(),
                    other => other.to_string(),
                };
                plan.snapshot(e.id, None, PruneReason::Broken, Some(detail));
                continue;
            }
        };
        let el = eligibility(store, &m, host, now);
        let has = |k: IneligibleKind| el.reasons.iter().any(|r| r.kind == k);
        let unsupported = has(IneligibleKind::Unsupported);
        // No rule for bases takes one that no snapshot goes for.
        let of_this_backend = |_: &_| !stale_fields(&el).contains(&OTHER_BACKEND);
        let verdict: Option<(PruneReason, Option<String>)> = if m.state == SnapshotState::Invalid && !unasked
        {
            Some((PruneReason::Invalid, Some(format!("state {}", m.state))))
        } else if unsupported {
            None
        } else if let Some(why) = surplus.remove(&m.id).filter(of_this_backend) {
            Some((PruneReason::Superseded, Some(format!("a base: {why}"))))
        } else if is_lost(&m) && !unasked {
            Some((
                PruneReason::Lost,
                Some("memory-only and its hot tier is gone".into()),
            ))
        } else if req.removes_expired() && crate::eligibility::is_expired(&m, expired_by) {
            Some((PruneReason::Expired, Some(format!("expired {}", m.expires_at))))
        } else if let Some(fields) = (req.removes_stale() && host.is_some())
            .then(|| stale_fields(&el))
            .filter(|f| !f.is_empty())
        {
            if fields.contains(&OTHER_BACKEND) {
                // Another backend's (a host switched with `setup --backend`): it restores again
                // once the host switches back, so only `snapshots rm` removes it.
                warnings.push(format!(
                    "kept {} (stale): built for the {} backend; removing it by id (`DELETE /v1/snapshots/{{id}}`) drops it",
                    m.id, m.fingerprint.vmm.name
                ));
                None
            } else {
                Some((PruneReason::Stale, Some(fields.join(", "))))
            }
        } else if req.verify {
            let mut problems = verifier.files(store, &m);
            if problems.is_empty()
                && disk_ready(&m)
                && let Err(e) = verify_chunks(store, &m)
            {
                problems.push(e.to_string());
            }
            (!problems.is_empty()).then(|| (PruneReason::Corrupt, Some(problems.join("; "))))
        } else {
            None
        };
        let verdict = verdict.filter(|(reason, _)| {
            let mut deps = in_use(&m.id);
            if m.lifecycle == crate::manifest::Lifecycle::Durable
                && let Some(why) = &unsure_volumes
            {
                deps.push(why.clone());
            }
            if !deps.is_empty() {
                warnings.push(format!(
                    "kept {} ({}): in use by {}",
                    m.id,
                    reason.as_str(),
                    deps.join(", ")
                ));
            }
            deps.is_empty()
        });
        match verdict {
            Some((reason, detail)) => plan.snapshot(m.id.clone(), Some(m), reason, detail),
            None => {
                for p in children(&e.dir).into_iter().filter(|p| is_temp(p)) {
                    plan.path(p, PruneReason::Leftover);
                }
                survivors.push(m);
            }
        }
    }

    // 3. --keep-last N per name (unnamed snapshots group by recipe), and the one that the name means: a build
    // may have found it up to date before the checkpoints made of it since.
    if let Some(n) = req.keep_last {
        let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        // Hibernate snapshots are retired by their volume's generation, never by count, and bases have
        // rules of their own.
        let by_count =
            |m: &Manifest| m.lifecycle != crate::manifest::Lifecycle::Durable && !crate::layers::is_base(m);
        for (i, m) in survivors.iter().enumerate().filter(|(_, m)| by_count(m)) {
            let key = m
                .name
                .clone()
                .unwrap_or_else(|| m.fingerprint.recipe_hash.to_string());
            groups.entry(key).or_default().push(i);
        }
        let mut drop_idx = BTreeSet::new();
        let built = built_or_saved(store, &survivors);
        for (_, mut idx) in groups {
            let named = idx.iter().map(|&i| &survivors[i]).filter(|m| m.name.is_some());
            let meant = meant(store, named, host, now).map(|(m, _)| m.id.clone());
            idx.sort_by(|&a, &b| {
                let by_age = || newest_first(&survivors[a], &survivors[b]);
                built[b].cmp(&built[a]).then_with(by_age)
            });
            drop_idx.extend(
                idx.into_iter()
                    .skip(n as usize)
                    .filter(|&i| meant.as_ref() != Some(&survivors[i].id))
                    .filter(|&i| in_use(&survivors[i].id).is_empty()),
            );
        }
        let mut kept = Vec::new();
        for (i, m) in survivors.into_iter().enumerate() {
            if drop_idx.contains(&i) {
                let detail = m.name.clone().map(|n| format!("name {n:?}"));
                plan.snapshot(m.id.clone(), Some(m), PruneReason::Superseded, detail);
            } else {
                kept.push(m);
            }
        }
        survivors = kept;
    }

    // 4. Hot files nothing records.
    let live_hot: HashSet<PathBuf> = survivors
        .iter()
        .filter_map(|m| m.artifacts.mem.tiers.hot.as_ref())
        .map(|h| PathBuf::from(&h.path))
        .collect();
    let doomed_hot = plan.doomed_hot();
    if gc {
        for kind in HotKind::ALL {
            for p in children(&store.hot_dir(&kind)) {
                if !live_hot.contains(&p) && !doomed_hot.contains(&p) {
                    let pruned = Pruned {
                        what: plan.rel(&p),
                        reason: PruneReason::OrphanHot,
                        bytes: disk_usage(&p),
                        detail: None,
                    };
                    plan.items.push((Action::Hot(p, kind.clone()), pruned));
                }
            }
        }
    }

    // 5. Unreferenced recipes, images and blobs: the blobs a live recipe's artifacts name. One
    // changed within the grace is spared (see the module docs).
    let mut grace = Grace::new(now, req.grace());
    let live_recipes: HashSet<PathBuf> = survivors
        .iter()
        .map(|m| store.recipe_dir(&m.fingerprint.recipe_hash))
        .collect();
    let mut live_blobs: HashSet<Sha256Hex> = HashSet::new();
    // The patched Paperclips and base worlds a surviving recipe's next build would reuse.
    let mut live_caches: HashSet<crate::digest::Digest> = HashSet::new();
    let mut blob_gc = gc;
    for p in children(&store.recipes_dir()) {
        if !live_recipes.contains(&p) {
            if gc {
                if grace.young(&p) {
                    grace.count(&p);
                } else {
                    plan.path(p, PruneReason::Unreferenced);
                }
            }
            continue;
        }
        for f in children(&p).into_iter().filter(|f| is_temp(f)) {
            plan.path(f, PruneReason::Leftover);
        }
        let recipe = p.join(store::RECIPE_JSON);
        match std::fs::read(&recipe)
            .ok()
            .and_then(|b| serde_json::from_slice::<ResolvedRecipe>(&b).ok())
        {
            Some(r) => {
                live_blobs.extend(r.artifacts.iter().map(|a| a.sha256));
                let assets = survivors
                    .iter()
                    .filter(|m| store.recipe_dir(&m.fingerprint.recipe_hash) == p)
                    .map(|m| m.fingerprint.assets_hash);
                live_caches.extend(cache_keys(&r, assets));
            }
            None => {
                warnings.push(format!(
                    "{} is unreadable: no blob was collected",
                    plan.rel(&recipe)
                ));
                blob_gc = false;
            }
        }
    }
    if gc {
        // Every image a surviving snapshot names, whatever its role.
        let live_images: HashSet<String> = survivors
            .iter()
            .flat_map(|m| m.artifacts.images.iter())
            .map(|i| Path::new(&i.path))
            .filter(|p| p.parent() == Some(store.images_dir().as_path()))
            .filter_map(|p| Store::image_key(&file_name(p)))
            .collect();
        let images = children(&store.images_dir());
        sweep_unreferenced(&mut plan, &mut grace, images, Store::image_key, &live_images);
    }
    if blob_gc {
        // A young blob is as live as a referenced one: its index entries stay too.
        let blobs = children(&store.blobs_dir());
        let young = sweep_unreferenced(&mut plan, &mut grace, blobs, |n| n.parse().ok(), &live_blobs);
        live_blobs.extend(young);
        // An index entry goes with the blob it names.
        let digest_entries = children(&store.sha512_index_dir())
            .into_iter()
            .filter(|p| file_name(p).parse::<crate::digest::Sha512Hex>().is_ok())
            .chain(
                children(&store.sha1_index_dir())
                    .into_iter()
                    .filter(|p| crate::assets::download::parse_hex::<20>(&file_name(p)).is_some()),
            );
        for p in digest_entries {
            if Store::index_entry(&p).is_none_or(|sha| !live_blobs.contains(&sha)) {
                plan.path(p, PruneReason::Unreferenced);
            }
        }
        // A recorded server build too (one torn, or of another format, names none).
        let builds = children(&store.servers_index_dir())
            .into_iter()
            .filter(|p| crate::resolve::known::is_key(&file_name(p)));
        for p in builds {
            if crate::resolve::known::entry_blob(&p).is_none_or(|sha| !live_blobs.contains(&sha)) {
                plan.path(p, PruneReason::Unreferenced);
            }
        }
    }

    if blob_gc {
        let caches = children(&store.patched_dir())
            .into_iter()
            .chain(children(&store.worlds_dir()))
            .collect();
        sweep_unreferenced(&mut plan, &mut grace, caches, Store::cache_key, &live_caches);
    }
    if let Some(w) = grace.warning() {
        warnings.push(w);
    }
    // 6. What is remembered of servers that weren't built for long.
    let long = Grace::new(now, crate::layers::RECORD_KEPT);
    for p in children(&store.layers_dir()) {
        if is_temp(&p) {
            plan.path(p, PruneReason::Leftover);
        } else if !long.young(&p) {
            plan.path(p, PruneReason::Unreferenced);
        }
    }

    if !req.dry_run {
        let mut done = 0;
        for (action, _) in &plan.items {
            if stop.is_some_and(|s| s.load(Ordering::SeqCst)) {
                break;
            }
            match action {
                Action::Snapshot(id, m) => drop(remove(store, id, m.as_deref(), env)?),
                Action::Hot(p, kind) => drop(remove_hot_file(store, p, kind, env)),
                Action::Path(p) => remove_any(p)?,
            }
            done += 1;
        }
        plan.items.truncate(done);
    }
    let freed_bytes = plan.items.iter().map(|(_, p)| p.bytes).sum();
    Ok(PruneReport {
        dry_run: req.dry_run,
        removed: plan.items.into_iter().map(|(_, p)| p).collect(),
        freed_bytes,
        kept: survivors.into_iter().map(|m| m.id).collect(),
        warnings,
    })
}

/// [`crate::layers::surplus`] of the snapshots `all`. Without `host` nobody can say which of them are of no
/// use here.
fn surplus_bases(
    store: &Store,
    all: &[Entry],
    host: Option<&HostFacts>,
    now: Timestamp,
    short: bool,
) -> Vec<(String, &'static str)> {
    let all: Vec<Manifest> = all
        .iter()
        .filter_map(|e| e.manifest.as_ref().ok())
        .cloned()
        .collect();
    let usable = |m: &Manifest| {
        m.state == SnapshotState::Ready && (host.is_none() || eligibility(store, m, host, now).is_eligible())
    };
    crate::layers::surplus(store, &all, &usable, now, short)
}

/// Plans the removal of `paths` whose key (of their file name) isn't `live`, but those under a
/// key one of whose paths changed within the grace: a file and its record (an image and its
/// `.json`, a cache and its record) go or stay together. Returns the keys the grace kept.
fn sweep_unreferenced<K: std::hash::Hash + Eq + Clone>(
    plan: &mut Plan,
    grace: &mut Grace,
    paths: Vec<PathBuf>,
    key: impl Fn(&str) -> Option<K>,
    live: &HashSet<K>,
) -> HashSet<K> {
    let dead: Vec<(K, PathBuf)> = paths
        .into_iter()
        .filter_map(|p| key(&file_name(&p)).map(|k| (k, p)))
        .filter(|(k, _)| !live.contains(k))
        .collect();
    let young: HashSet<K> = dead
        .iter()
        .filter(|(_, p)| grace.young(p))
        .map(|(k, _)| k.clone())
        .collect();
    for (k, p) in dead {
        if young.contains(&k) {
            grace.count(&p);
        } else {
            plan.path(p, PruneReason::Unreferenced);
        }
    }
    young
}

/// A prune's grace: what changed after `cutoff` (none when the grace is 0) is kept, counted for
/// the report's warning.
struct Grace {
    cutoff: Option<Timestamp>,
    grace: std::time::Duration,
    kept: u64,
    bytes: u64,
}

impl Grace {
    fn new(now: Timestamp, grace: std::time::Duration) -> Grace {
        let cutoff = (!grace.is_zero()).then(|| {
            jiff::SignedDuration::try_from(grace)
                .ok()
                .and_then(|g| now.checked_sub(g).ok())
                .unwrap_or(Timestamp::MIN)
        });
        Grace {
            cutoff,
            grace,
            kept: 0,
            bytes: 0,
        }
    }

    /// Whether `p` (not followed) changed within the grace.
    fn young(&self, p: &Path) -> bool {
        self.cutoff.is_some_and(|cutoff| {
            std::fs::symlink_metadata(p)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| Timestamp::try_from(t).ok())
                .is_some_and(|t| t > cutoff)
        })
    }

    /// Counts `p` as kept by the grace.
    fn count(&mut self, p: &Path) {
        self.kept += 1;
        self.bytes += disk_usage(p);
    }

    fn warning(&self) -> Option<String> {
        (self.kept > 0).then(|| {
            format!(
                "kept {} unreferenced item(s) ({} bytes, and their index entries) changed in the last {} s (grace_s); a later prune removes them",
                self.kept,
                self.bytes,
                self.grace.as_secs()
            )
        })
    }
}

/// The `patched/` and `worlds/` keys a build of `r` would use: its Paperclip patched against
/// each vanilla jar it seeds, and its base world under each of its snapshots' `assets_hash`.
fn cache_keys(
    r: &ResolvedRecipe,
    assets: impl Iterator<Item = crate::digest::Digest>,
) -> Vec<crate::digest::Digest> {
    let vanillas = r.server.vanilla.into_iter().chain(
        r.artifacts
            .iter()
            .filter(|a| a.role == crate::resolved::ArtifactRole::Seed)
            .map(|a| a.sha256),
    );
    let mut keys: Vec<_> = vanillas
        .map(|v| crate::paperclip::key(&r.server.sha256, &v))
        .collect();
    keys.extend(assets.map(|a| crate::build::world::key(r, &a)));
    keys
}

/// A snapshot's own bytes: its dir plus its hot file.
pub fn snapshot_bytes(store: &Store, m: &Manifest) -> u64 {
    disk_usage(&store.snapshot_dir(&m.id)) + m.artifacts.mem.tiers.hot.as_ref().map_or(0, hot_bytes)
}

/// One `snapshots ls` row.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Row {
    pub id: String,
    pub name: Option<String>,
    /// The manifest's `state`, or `broken` for a dir without a usable manifest.
    pub state: String,
    pub created_at: Timestamp,
    pub expires_at: Timestamp,
    /// When an instance restored from it last came up ([`last_restored`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_restored_at: Option<Timestamp>,
    pub server: String,
    pub memory_mib: u32,
    pub hot: HotState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hot_kind: Option<HotKind>,
    pub disk: Option<DiskTierState>,
    pub disk_bytes: Option<u64>,
    /// Why the disk tier is `failed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_error: Option<String>,
    /// The remote tier's state (`ready`: in an object store).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote: Option<crate::manifest::RemoteTierState>,
    pub eligible: bool,
    /// The fields that make it ineligible here (`host` when this host can't be known).
    pub ineligible: Vec<String>,
    /// Its memory was only in RAM, and isn't any more: it never starts again.
    pub lost: bool,
    /// It is a base.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base: Option<crate::layers::BaseOf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// What `ls` and `inspect` say about a dir without a usable manifest.
pub fn unusable_detail(e: &PropelError) -> String {
    match e {
        PropelError::NotFound { .. } => "no manifest".into(),
        other => other.to_string(),
    }
}

impl Row {
    /// The row of manifest `m`, last restored at `last_restored_at`.
    fn of(
        m: &Manifest,
        last_restored_at: Option<Timestamp>,
        hot: HotState,
        eligible: bool,
        reasons: &[IneligibleReason],
    ) -> Row {
        Row {
            id: m.id.clone(),
            name: m.name.clone(),
            state: m.state.to_string(),
            created_at: m.created_at,
            expires_at: m.expires_at,
            last_restored_at,
            server: format!(
                "{} {} #{}",
                m.guest.server.kind, m.guest.server.version, m.guest.server.build
            ),
            memory_mib: m.fingerprint.memory_mib,
            hot,
            hot_kind: m.artifacts.mem.tiers.hot.as_ref().map(|h| h.kind.clone()),
            disk: m.artifacts.mem.tiers.disk.as_ref().map(|d| d.state.clone()),
            disk_bytes: m.artifacts.mem.tiers.disk.as_ref().map(|d| d.bytes),
            disk_error: m
                .artifacts
                .mem
                .tiers
                .disk
                .as_ref()
                .and_then(DiskTier::failure)
                .map(str::to_owned),
            remote: m.artifacts.mem.tiers.remote.as_ref().map(|r| r.state.clone()),
            eligible,
            ineligible: reasons.iter().map(|r| r.field.clone()).collect(),
            lost: memory_lost(reasons),
            base: crate::layers::BaseOf::read(m),
            error: None,
        }
    }

    /// The row of a snapshot dir without a usable manifest.
    fn broken(id: String, error: String) -> Row {
        Row {
            id,
            name: None,
            state: "broken".into(),
            created_at: Timestamp::UNIX_EPOCH,
            expires_at: Timestamp::UNIX_EPOCH,
            last_restored_at: None,
            server: String::new(),
            memory_mib: 0,
            hot: HotState::None,
            hot_kind: None,
            disk: None,
            disk_bytes: None,
            disk_error: None,
            remote: None,
            eligible: false,
            ineligible: Vec::new(),
            lost: false,
            base: None,
            error: Some(error),
        }
    }

    /// The row of a snapshot as the API serves it (`GET /v1/snapshots`): eligibility and the hot
    /// tier's state are the daemon's. A manifest this build can't read is a broken row.
    pub fn from_api(s: &propel_proto::api::Snapshot) -> Row {
        let field = |k: &str| s.manifest.get(k).and_then(serde_json::Value::as_str);
        let id = field("id").unwrap_or("?").to_owned();
        if field("state") == Some("broken") {
            return Row::broken(id, field("error").unwrap_or("unusable").to_owned());
        }
        match serde_json::from_value::<Manifest>(serde_json::Value::Object(s.manifest.clone())) {
            Ok(m) => {
                let hot = s
                    .hot_state
                    .as_deref()
                    .and_then(|h| serde_json::from_value(serde_json::Value::String(h.to_owned())).ok())
                    .unwrap_or(HotState::None);
                Row::of(
                    &m,
                    s.last_restored_at.as_deref().and_then(|t| t.parse().ok()),
                    hot,
                    s.eligible,
                    &s.ineligible_reasons,
                )
            }
            Err(e) => Row::broken(id, format!("unreadable manifest: {e}")),
        }
    }
}

/// The `snapshots ls` rows, with eligibility here.
pub fn rows(store: &Store, host: Option<&HostFacts>, now: Timestamp) -> Result<Vec<Row>> {
    Ok(list(store)?
        .into_iter()
        .map(|e| match e.manifest {
            Ok(m) => {
                let el = eligibility(store, &m, host, now);
                Row::of(
                    &m,
                    last_restored(store, &m.id),
                    hot_state(&m),
                    el.is_eligible(),
                    &el.reasons,
                )
            }
            Err((_, err)) => Row::broken(e.id, unusable_detail(&err)),
        })
        .collect())
}

#[cfg(test)]
pub(crate) mod tests;
