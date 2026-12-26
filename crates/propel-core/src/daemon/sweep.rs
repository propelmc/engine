//! The filesystem half of the daemon's startup reconcile (spec §3.2 steps 3 and 5): what an
//! interrupted build or a previous daemon left in the store, and checkpoints whose memory went with the
//! machine's RAM. v0.1 instances never survive a
//! restart, so nothing here is in use when it runs (the daemon holds its lock).

use crate::checkpoint::is_checkpoint;
use crate::manifest::{HotKind, Manifest, SnapshotState};
use crate::snapshots::hot::PlainDirs;
use crate::snapshots::{self, Unusable};
use crate::store::{self, Store};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// What the sweep removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Swept {
    /// `shm/staging/*` and `snapshots/.staging/*`.
    pub staging: u32,
    /// `images/.tmp-*` bake scratch, every crashed writer's temp file (images, blobs and
    /// their indexes, snapshot directories) and the pre-warm record older daemons wrote
    /// ([`LEGACY_LAST_USED`]).
    pub scratch: u32,
    /// Hot files no ready manifest records (with its memory's size).
    pub hot_files: u32,
}

/// Where daemons before `last_restored_at` recorded the snapshot they last restored from (its
/// id, at that time): carried over to that snapshot's [`store::RESTORED`] when it has none, then
/// removed.
pub const LEGACY_LAST_USED: &str = "last-used";

/// Carries a [`LEGACY_LAST_USED`] record over to its snapshot (best effort), so the first start
/// after an upgrade pre-warms what was last used.
fn carry_over_last_used(store: &Store, p: &Path) {
    let Ok(id) = std::fs::read_to_string(p) else {
        return;
    };
    let id = id.trim();
    if !store::is_snapshot_id(id)
        || !store.snapshot_dir(id).join(store::MANIFEST).is_file()
        || snapshots::last_restored(store, id).is_some()
    {
        return;
    }
    if let Ok(at) = std::fs::metadata(p).and_then(|m| m.modified()) {
        snapshots::mark_restored_at(store, id, at);
    }
}

fn children(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .map(|rd| rd.flatten().map(|e| e.path()).collect())
        .unwrap_or_default()
}

fn name(p: &Path) -> String {
    p.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

/// Removes a file or a directory tree; whether it went.
fn remove(p: &Path) -> bool {
    let r = match std::fs::symlink_metadata(p) {
        Ok(md) if md.is_dir() => std::fs::remove_dir_all(p),
        Ok(_) => std::fs::remove_file(p),
        Err(_) => return false,
    };
    r.is_ok()
}

fn count(v: impl IntoIterator<Item = PathBuf>) -> u32 {
    u32::try_from(v.into_iter().filter(|p| remove(p)).count()).unwrap_or(u32::MAX)
}

/// The hot files a ready manifest records, at its memory's size: everything else in the
/// hot-tier directories is an orphan. A snapshot this build can't judge (an unknown schema)
/// keeps every hot file that may be its own.
fn kept_hot(store: &Store) -> HashSet<PathBuf> {
    let mut keep = HashSet::new();
    for e in snapshots::list(store).unwrap_or_default() {
        match &e.manifest {
            Ok(m) if m.state == SnapshotState::Ready => {
                if let Some(h) = &m.artifacts.mem.tiers.hot
                    && snapshots::hot_state(m) == snapshots::HotState::Present
                {
                    keep.insert(PathBuf::from(&h.path));
                }
            }
            Ok(_) => {}
            Err((Unusable::Unknown, _)) => {
                keep.extend(HotKind::ALL.map(|k| store.hot_path(&k, &e.id)));
            }
            Err(_) => {}
        }
    }
    keep
}

/// Sweeps what staged its memory in RAM: gigabytes, that a starting daemon needs before all else is swept.
pub fn dumps(store: &Store) -> u32 {
    count(
        [store.shm_staging_dir(), store.dump_dir()]
            .iter()
            .flat_map(|d| children(d)),
    )
}

/// Removes the checkpoints that the end of the machine left without their memory: it was in RAM, and its copy
/// to disk wasn't done ([`super::ending`]). A build in the same state stays, as `rebuild_stale` makes it again.
fn lost_checkpoints(store: &Store) {
    let lost = |m: &Manifest| is_checkpoint(m) && snapshots::disk_pending(m) && snapshots::is_lost(m);
    for m in snapshots::list(store)
        .unwrap_or_default()
        .into_iter()
        .filter_map(snapshots::Entry::ok)
        .filter(lost)
    {
        let name = m.name.as_deref().unwrap_or_default();
        match snapshots::remove(store, &m.id, Some(&m), &PlainDirs) {
            Ok(_) => crate::logln!(
                "propel-engine serve: removed checkpoint {name} ({}): its memory was only in RAM when the machine went off",
                m.id
            ),
            Err(e) => crate::logln!(
                "propel-engine serve: checkpoint {name} ({}) stays, without its memory: {e}",
                m.id
            ),
        }
    }
}

/// Sweeps `store` (see the module docs).
pub fn run(store: &Store) -> Swept {
    lost_checkpoints(store);
    let staging = dumps(store) + count(children(&store.snapshots_dir().join(store::STAGING)));
    let temp = |p: &PathBuf| crate::fsx::is_temp_sibling(&name(p));
    let mut scratch: Vec<PathBuf> = children(&store.images_dir())
        .into_iter()
        .filter(|p| Store::is_image_tmp(&name(p)) || temp(p))
        .collect();
    let legacy = store.home.join(LEGACY_LAST_USED);
    carry_over_last_used(store, &legacy);
    scratch.push(legacy);
    for dir in std::iter::once(store.blobs_dir()).chain(store.index_dirs()) {
        scratch.extend(children(&dir).into_iter().filter(temp));
    }
    for dir in children(&store.snapshots_dir()) {
        if store::is_snapshot_id(&name(&dir)) {
            scratch.extend(children(&dir).into_iter().filter(temp));
        }
    }
    // A Mac's run directory outlives a restart.
    scratch.extend(children(&store.run).into_iter().filter(temp));
    let scratch = count(scratch);
    let keep = kept_hot(store);
    let hot = HotKind::ALL
        .iter()
        .flat_map(|k| children(&store.hot_dir(k)))
        .filter(|p| store::data::is_hot(&name(p)) || temp(p))
        .filter(|p| !keep.contains(p) && p.is_file());
    Swept {
        staging,
        scratch,
        hot_files: count(hot.collect::<Vec<_>>()),
    }
}

#[cfg(test)]
mod tests;
