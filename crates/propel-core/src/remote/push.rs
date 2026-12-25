//! `snapshots push` (spec §3.2): a snapshot's disk tier uploaded to the object store,
//! immutably and manifest last, then recorded locally as `tiers.remote`.
//!
//! The upload order mirrors the local commit rule: `vmstate`, `mem.index.json`, `mem.chunks`,
//! `boot.log`, `mem.first.json`, a layered snapshot's server image ([`super::image_of`]), and only
//! then `manifest.json`, so a remote snapshot without a manifest is an upload in progress (or an
//! interrupted one, which remote GC removes once it is old). Objects are never overwritten: an object
//! already there with the expected size is an earlier, interrupted push of the same snapshot (each PUT
//! is atomic and its payload sha256 signed), so a retried push resumes where it stopped; one there with
//! another size, or a manifest that describes another snapshot, refuses the push for good
//! (`invalid_argument`: no retry can succeed). The [`super::OPTIONAL`] objects don't: one that is
//! missing here isn't sent, and one already there stays, whatever its size. Right before the manifest,
//! every object is checked again (HEAD, its size), so a remote prune that removed an old, interrupted
//! upload meanwhile fails the push instead of publishing a manifest without its objects; the daemon
//! also leases the snapshot while it pushes, which remote GC keeps.

use super::{ObjectStore, RemoteConfig, StoreError, snapshot_prefix};
use crate::assets::download::{sha256_file, sha256_rest};
use crate::digest::Sha256Hex;
use crate::manifest::{Manifest, RemoteTier, RemoteTierState};
use crate::snapshots;
use crate::store::{self, Store};
use crate::{PropelError, Result};
use serde_json::Map;
use std::io::Seek;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// What a push did.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PushReport {
    /// The snapshot's key prefix in the store.
    pub key_prefix: String,
    /// Objects uploaded now (names under the prefix), in order.
    pub uploaded: Vec<String>,
    /// Objects an earlier push already left there.
    pub skipped: Vec<String>,
    /// Bytes uploaded now.
    pub bytes: u64,
    /// The snapshot was already pushed to this store: nothing was sent.
    pub already: bool,
    pub ms: f64,
}

/// The remote tier `m` gets once its disk tier is in `cfg`'s store at `prefix`.
fn remote_tier(
    m: &Manifest,
    cfg: &RemoteConfig,
    prefix: &str,
    chunks_sha256: Sha256Hex,
) -> Result<RemoteTier> {
    let disk = m
        .artifacts
        .mem
        .tiers
        .disk
        .as_ref()
        .filter(|_| snapshots::disk_ready(m))
        .ok_or_else(|| not_pushable(m, "it has no ready disk tier"))?;
    Ok(RemoteTier {
        state: RemoteTierState::Ready,
        store: cfg.store_id(),
        key_prefix: prefix.to_owned(),
        format: disk.format.clone(),
        page_bytes: disk.page_bytes,
        compression: disk.compression.clone(),
        index_sha256: disk.index_sha256,
        chunks_sha256,
        bytes: disk.bytes,
        public: false,
        trusted: false,
        extra: Map::new(),
    })
}

fn not_pushable(m: &Manifest, why: &str) -> PropelError {
    PropelError::InvalidArgument(format!("snapshot {} can't be pushed: {why}", m.id))
}

/// Whether `m` already records a ready remote tier in `cfg`'s store.
pub fn pushed_to(m: &Manifest, cfg: &RemoteConfig) -> bool {
    crate::eligibility::remote_ready(m).is_some_and(|r| !r.public && r.store == cfg.store_id())
}

/// The manifest as the store keeps it: the remote tier only (a host that pulls it has neither
/// this host's hot file nor its disk tier).
pub fn remote_manifest(m: &Manifest, tier: RemoteTier) -> Manifest {
    let mut r = m.clone();
    r.artifacts.mem.tiers.hot = None;
    r.artifacts.mem.tiers.disk = None;
    r.artifacts.mem.tiers.remote = Some(tier);
    r
}

fn store_err(e: StoreError, doing: &str) -> PropelError {
    e.store_failed(doing)
}

/// Pushes snapshot `id`'s disk tier (which must be ready) to `os`, then records its remote tier
/// in the local manifest (under the tier lock, so a hot- or disk-tier change made meanwhile is
/// kept). Stops between objects once `cancel` is set. The store's failures are
/// `remote_store_failed` and leave the local snapshot as it was.
pub fn push(
    store: &Store,
    cfg: &RemoteConfig,
    os: &dyn ObjectStore,
    id: &str,
    cancel: &AtomicBool,
) -> Result<(Manifest, PushReport)> {
    let t = Instant::now();
    let m = snapshots::load(store, id)?;
    let prefix = snapshot_prefix(cfg, &m.fingerprint_hash, id);
    let mut report = PushReport {
        key_prefix: prefix.clone(),
        ..PushReport::default()
    };
    if crate::layers::is_base(&m) {
        return Err(not_pushable(&m, super::IS_A_BASE));
    }
    if pushed_to(&m, cfg) {
        upload_missing_image(os, &m, &prefix, cancel, &mut report)?;
        report.already = report.uploaded.is_empty();
        return Ok((m, report));
    }
    // Pushed, it would lose the mark that keeps it from being restored (and reach other hosts
    // as this store's own): a publisher's VM state nobody trusted stays where it was pulled.
    if m.artifacts
        .mem
        .tiers
        .remote
        .as_ref()
        .is_some_and(|r| r.public && !r.trusted)
    {
        return Err(not_pushable(
            &m,
            "it is a public snapshot whose publisher wasn't trusted: pull it again with \
             --trust-publisher first",
        ));
    }
    if snapshots::disk_pending(&m) {
        return Err(not_pushable(&m, "its disk tier is still being written"));
    }
    let dir = store.snapshot_dir(id);
    let chunks = dir.join(store::MEM_CHUNKS);
    // Checks the disk tier is ready before hashing anything.
    remote_tier(&m, cfg, &prefix, Sha256Hex([0; 32]))?;
    let chunks_sha256 = sha256_file(&chunks).map_err(|e| PropelError::io("read", &chunks, e))?;
    let tier = remote_tier(&m, cfg, &prefix, chunks_sha256)?;
    let remote = remote_manifest(&m, tier.clone());
    let manifest_key = format!("{prefix}/{}", store::MANIFEST);

    match os.head(&manifest_key) {
        Ok(Some(_)) => {
            // Immutable: a manifest there is this snapshot's, pushed before (from this host's
            // copy or another's), or someone else's object we must not overwrite.
            let theirs = os
                .get(&manifest_key)
                .map_err(|e| store_err(e, "reading the remote manifest"))?;
            let theirs = Manifest::from_json(&theirs)?;
            let same = theirs.id == m.id
                && theirs.fingerprint_hash == m.fingerprint_hash
                && theirs.artifacts.vmstate.sha256 == m.artifacts.vmstate.sha256
                && crate::eligibility::remote_ready(&theirs)
                    .is_some_and(|r| r.index_sha256 == tier.index_sha256);
            if !same {
                return Err(not_pushable(
                    &m,
                    &format!(
                        "{manifest_key} exists and describes a different snapshot; remote objects are never overwritten"
                    ),
                ));
            }
            report.skipped.push(store::MANIFEST.into());
            upload_missing_image(os, &m, &prefix, cancel, &mut report)?;
        }
        Ok(None) => {
            let mut sent = Vec::new();
            let mut files: Vec<_> = super::OBJECTS[..super::OBJECTS.len() - 1]
                .iter()
                .map(|name| (*name, dir.join(name)))
                .collect();
            files.extend(super::image_of(&m).map(|i| (super::SERVER_IMAGE, i.path.clone().into())));
            for (name, path) in &files {
                if cancel.load(Ordering::SeqCst) {
                    return Err(cancelled(id));
                }
                let key = format!("{prefix}/{name}");
                if let Some(len) = upload(os, &m, path, &key, name, cancel, &mut report)? {
                    sent.push((key, len));
                }
            }
            // Still all there (a remote prune may have taken an old, interrupted upload's
            // objects meanwhile): the manifest never goes up without them.
            for (key, len) in &sent {
                match os.head(key) {
                    Ok(Some(n)) if n == *len => {}
                    Ok(got) => {
                        return Err(PropelError::RemoteStoreFailed {
                            message: format!(
                                "{key} went away during the push ({got:?} bytes, not {len}); a retry uploads it again"
                            ),
                        });
                    }
                    Err(e) => return Err(store_err(e, &format!("checking {key} again"))),
                }
            }
            let body = remote.to_json_pretty();
            super::put_bytes(os, &manifest_key, &body).map_err(|e| store_err(e, "uploading the manifest"))?;
            report.uploaded.push(store::MANIFEST.into());
            report.bytes += body.len() as u64;
        }
        Err(e) => return Err(store_err(e, "checking the remote manifest")),
    }

    let Some(_l) = crate::fsx::lock_file_unless(&snapshots::tier_lock_path(store, id), cancel)? else {
        return Err(cancelled(id));
    };
    let mut now = snapshots::load(store, id)?;
    now.artifacts.mem.tiers.remote = Some(tier);
    snapshots::write_manifest(store, &now)?;
    report.ms = crate::boot::ms(t.elapsed());
    Ok((now, report))
}

/// Uploads the image that goes with `m` ([`super::image_of`]) if its manifest is there without it: an older
/// Propel knows of none, and nobody can pull the snapshot like that.
fn upload_missing_image(
    os: &dyn ObjectStore,
    m: &Manifest,
    prefix: &str,
    cancel: &AtomicBool,
    report: &mut PushReport,
) -> Result<()> {
    let Some(image) = super::image_of(m) else {
        return Ok(());
    };
    let (name, path) = (super::SERVER_IMAGE, Path::new(&image.path));
    let key = format!("{prefix}/{name}");
    let there = os
        .head(&key)
        .map_err(|e| store_err(e, &format!("checking {key}")))?;
    if there.is_none() {
        upload(os, m, path, &key, name, cancel, report)?;
    }
    Ok(())
}

fn cancelled(id: &str) -> PropelError {
    PropelError::Internal(format!("{id}: the push was cancelled"))
}

/// A file read that fails once `cancel` is set: a cancelled push stops inside an upload (a
/// `mem.chunks` of gigabytes), not only between objects.
struct Cancellable<'a, R> {
    inner: R,
    cancel: &'a AtomicBool,
}

impl<R: std::io::Read> std::io::Read for Cancellable<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.cancel.load(Ordering::SeqCst) {
            // Not `Interrupted`: readers retry that.
            return Err(std::io::Error::other("the push was cancelled"));
        }
        self.inner.read(buf)
    }
}

/// Uploads `path` as `key` unless an object of its size is there already (an optional one's: of any
/// size); the object's size, or `None` for a missing optional file. Every other file must exist.
fn upload(
    os: &dyn ObjectStore,
    m: &Manifest,
    path: &Path,
    key: &str,
    name: &str,
    cancel: &AtomicBool,
    report: &mut PushReport,
) -> Result<Option<u64>> {
    let optional = super::OPTIONAL.iter().any(|(n, _)| *n == name);
    // Opened once: `mem.first.json` may be replaced meanwhile (`snapshots::keep_first`), and what is sent
    // has to be what the sha256 is of.
    let mut f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && optional => return Ok(None),
        Err(e) => return Err(PropelError::io("open", path, e)),
    };
    let failed = |e| PropelError::io("read", path, e);
    let len = f.metadata().map_err(failed)?.len();
    match os.head(key) {
        Ok(Some(n)) if n == len || optional => {
            report.skipped.push(name.to_owned());
            return Ok(Some(n));
        }
        Ok(Some(n)) => {
            return Err(not_pushable(
                m,
                &format!(
                    "{key} exists with {n} bytes, not this snapshot's {len}; remote objects are never overwritten"
                ),
            ));
        }
        Ok(None) => {}
        Err(e) => return Err(store_err(e, &format!("checking {name}"))),
    }
    let sha = sha256_rest(&mut f).map_err(failed)?;
    f.rewind().map_err(failed)?;
    let mut r = Cancellable { inner: f, cancel };
    let put = os.put(key, &mut r, len, &sha);
    if cancel.load(Ordering::SeqCst) {
        return Err(cancelled(&m.id));
    }
    put.map_err(|e| store_err(e, &format!("uploading {name}")))?;
    report.uploaded.push(name.to_owned());
    report.bytes += len;
    Ok(Some(len))
}

#[cfg(test)]
mod tests;
