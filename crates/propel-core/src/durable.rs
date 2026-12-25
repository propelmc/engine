//! Volume-backed instances (spec §2.2–§2.6): what a hibernate snapshot records and how a wake
//! chooses between restoring it and cold-booting the volume. The instance thread that boots, holds,
//! hibernates and wakes is `daemon::supervisor::durable`.
//!
//! States: `starting`/`waking` → `ready` → `hibernating` → `asleep` (a committed snapshot that
//! matches the volume's generation) or, on any failure before the commit, `stopped` (no eligible
//! snapshot: the next wake cold-boots). A crash or a daemon restart leaves `stopped` too.

use crate::Result;
use crate::assets::installed::InstalledFile;
use crate::eligibility::HostFacts;
use crate::manifest::{
    DiskGeneration, DiskMode, HotKind, ImageRef, ImageRole, Lifecycle, Manifest, SnapshotState, Tiers,
};
use crate::room::Loads;
use crate::store::Store;
use crate::volume::VolumeRecord;
use jiff::{SignedDuration, Timestamp};
use propel_proto::api::{InstanceState, MemoryBacking};
use propel_proto::guest::LaunchEgress;
use serde_json::{Map, json};

/// A hibernate snapshot outlives any ephemeral one: it is the memory of a sleeping world, and
/// the generation rule (not an age) retires it.
pub const HIBERNATE_MAX_AGE_S: u64 = 10 * 365 * 86_400;
/// The longest a volume's cold boot may take to answer an SLP (Paper starting from scratch on a
/// world of any size), whatever the request's own timeout.
pub const COLD_BOOT_READY: std::time::Duration = std::time::Duration::from_secs(300);

/// `stats` keys of a hibernate snapshot.
pub const STAT_INSTANCE: &str = "hibernate_instance";
pub const STAT_VOLUME: &str = "hibernate_volume";

/// The manifest of instance `instance`'s hibernate snapshot of volume `v` at `generation`, its
/// guest serving metadata version `metadata_version`:
/// the volume's template with this host's fingerprint, `lifecycle: durable`,
/// `disk_mode: durable-volume` and the generation; the root filesystem the VM booted as its only
/// image (the volume is no image: the generation rule guards it). Its artifacts are filled in
/// by [`crate::snapshots::commit_hibernate`].
pub fn hibernate_manifest(
    v: &VolumeRecord,
    generation: u64,
    host: &HostFacts,
    rootfs: &InstalledFile,
    instance: &str,
    log_offset: Option<u64>,
    metadata_version: u64,
) -> Manifest {
    let mut m = v.template.clone();
    m.id = crate::store::snapshot_id();
    m.name = None;
    m.state = SnapshotState::Ready;
    m.created_at = Timestamp::now();
    m.max_age_s = HIBERNATE_MAX_AGE_S;
    m.expires_at = m
        .created_at
        .checked_add(SignedDuration::from_secs(HIBERNATE_MAX_AGE_S as i64))
        .unwrap_or(Timestamp::MAX);
    m.lifecycle = Lifecycle::Durable;
    let f = &mut m.fingerprint;
    f.vmm = host.vmm.clone();
    f.host_kernel = host.host_kernel.clone();
    f.cpu_fingerprint = host.cpu_fingerprint;
    f.arch = host.arch.into();
    f.assets_hash = host.assets_hash;
    f.disk_mode = DiskMode::DurableVolume;
    f.disk_generation = Some(DiskGeneration {
        volume_id: v.id.clone(),
        generation,
        extra: Map::new(),
    });
    m.artifacts.images = vec![ImageRef {
        role: ImageRole::Rootfs,
        path: rootfs.path.to_string_lossy().into_owned(),
        sha256: rootfs.sha256,
        bytes: rootfs.bytes,
        extra: Map::new(),
    }];
    m.artifacts.mem.tiers = Tiers {
        hot: None,
        disk: None,
        remote: None,
        extra: Map::new(),
    };
    m.stats.clear();
    m.stats.insert(STAT_INSTANCE.into(), json!(instance));
    m.stats.insert(STAT_VOLUME.into(), json!(v.id));
    if let Some(o) = log_offset {
        m.stats.insert(crate::build::SNAPSHOT_LOG_OFFSET.into(), json!(o));
    }
    m.extra.insert(
        "lineage".into(),
        json!({"kind": "hibernate", "instance": instance, "parent_snapshot": v.template.id,
               "metadata_version": metadata_version}),
    );
    m
}

/// The metadata version a VM of a volume pushes: past both its record's (`record`) and, when it
/// restores a hibernate snapshot, the one that snapshot's guest RAM serves (the instance that
/// hibernated may be gone, and its record with it: a re-attach starts a new one at 0), so a long
/// poll captured in the snapshot always wakes.
pub fn next_metadata_version(record: u64, path: &WakePath) -> u64 {
    let served = match path {
        WakePath::Restore(m, _) => crate::checkpoint::metadata_version(m),
        WakePath::ColdBoot(_) => 0,
    };
    record.max(served) + 1
}

/// How many players a hibernate refuses or kicks: the forwarder's count (`forwarded`), else the
/// server's own from its status (a player behind a network group's proxy never passes the
/// forwarder; `status` is asked only when the forwarder has none). `None`: a status without a count,
/// so nobody can say.
pub fn players_online(
    forwarded: usize,
    status: impl FnOnce() -> Result<serde_json::Value>,
) -> Result<Option<usize>> {
    Ok(match forwarded {
        0 => players_listed(&status()?),
        n => Some(n),
    })
}

/// How many players a server's `status` says are online, if it does.
pub fn players_listed(status: &serde_json::Value) -> Option<usize> {
    crate::checkpoint::online(status).map(|n| usize::try_from(n).unwrap_or(usize::MAX))
}

/// The players a plain hibernate refuses on: `ask` gives the forwarder's count and
/// [`players_online`]'s, asked again every `poll` until `until` while only the server lists any.
/// A player who just left through the forwarder stays on the server's list until it notices the
/// connection closed; one behind a network group's proxy stays, and is counted once `until`
/// passes. Forwarded players, and a status without a count, count at once.
pub fn players_settled(
    mut ask: impl FnMut() -> Result<(usize, Option<usize>)>,
    until: std::time::Instant,
    poll: std::time::Duration,
) -> Result<Option<usize>> {
    loop {
        let (forwarded, n) = ask()?;
        if forwarded > 0 || n.is_none_or(|n| n == 0) || std::time::Instant::now() >= until {
            return Ok(n);
        }
        std::thread::sleep(poll);
    }
}

/// The guest ports a volume's VM exposes, game port first.
pub fn ports(v: &VolumeRecord) -> Vec<u16> {
    v.template.guest.ports.iter().map(|p| p.guest).collect()
}

/// The slot egress of a volume's VM.
pub fn egress(v: &VolumeRecord) -> LaunchEgress {
    match v.template.guest.egress {
        crate::recipe::Egress::Nat => LaunchEgress::Nat,
        _ => LaunchEgress::None,
    }
}

/// What a wake maps its memory on: the hot file its hibernate kept, where hot files are on disk
/// and take no RAM (`hot`; macOS), else pages served from the chunks where the host has
/// userfaultfd. `None`: a wake cold-boots.
pub fn wake_backing(hot: &HotKind, uffd: bool) -> Option<MemoryBacking> {
    if hot.takes_ram() {
        uffd.then_some(MemoryBacking::Uffd4k)
    } else {
        Some(MemoryBacking::File4k)
    }
}

/// How a wake (or a re-attach) brings a volume's VM up.
#[derive(Debug, Clone, PartialEq)]
pub enum WakePath {
    /// Restore the committed hibernate snapshot, from its disk tier or the hot file it kept
    /// ([`wake_backing`]).
    Restore(Box<Manifest>, MemoryBacking),
    /// Boot the volume from scratch, and why.
    ColdBoot(String),
}

impl WakePath {
    /// What a server that wakes this way takes of its memory right away.
    pub fn loads(&self) -> Loads {
        match self {
            WakePath::Restore(m, backing) => Loads::of_restore(*backing, m.artifacts.mem.nonzero_bytes),
            WakePath::ColdBoot(_) => Loads::Whole,
        }
    }
}

/// Decides how instance (in `state`) wakes volume `v`: from its committed snapshot when the
/// instance went to sleep cleanly (`asleep`, or a re-attach of a free volume), that snapshot is
/// still eligible here (the generation rule included) and the host has a `backing` to restore a
/// wake on ([`wake_backing`]); otherwise a cold boot. Never an older snapshot than the committed
/// one.
pub fn wake_path(
    store: &Store,
    v: &VolumeRecord,
    state: InstanceState,
    host: &HostFacts,
    backing: Option<MemoryBacking>,
) -> WakePath {
    if state == InstanceState::Stopped {
        return WakePath::ColdBoot("the instance stopped without a hibernate snapshot".into());
    }
    let Some(id) = v.committed_snapshot.as_deref() else {
        return WakePath::ColdBoot("the volume has no committed hibernate snapshot".into());
    };
    let m = match crate::snapshots::load(store, id) {
        Ok(m) => m,
        Err(e) => return WakePath::ColdBoot(format!("hibernate snapshot {id}: {e}")),
    };
    let el = crate::snapshots::eligibility(store, &m, Some(host), Timestamp::now());
    if !el.is_eligible() {
        let fields: Vec<&str> = el.reasons.iter().map(|r| r.field.as_str()).collect();
        return WakePath::ColdBoot(format!(
            "hibernate snapshot {id} is not eligible ({})",
            fields.join(", ")
        ));
    }
    match backing {
        Some(b) => WakePath::Restore(Box::new(m), b),
        None => WakePath::ColdBoot("userfaultfd is unavailable to serve the snapshot from its chunks".into()),
    }
}

/// The committed hibernate snapshot of volume `v` when the only thing keeping an `asleep`
/// instance from restoring it is a daemon started without an object store (its memory is only
/// in one): its wake is refused, the instance left asleep, rather than cold-booting it and
/// losing the RAM it slept with.
pub fn store_needed(
    store: &Store,
    v: &VolumeRecord,
    state: InstanceState,
    host: &HostFacts,
) -> Option<String> {
    if state != InstanceState::Asleep {
        return None;
    }
    let id = v.committed_snapshot.as_deref()?;
    let m = crate::snapshots::load(store, id).ok()?;
    let el = crate::snapshots::eligibility(store, &m, Some(host), Timestamp::now());
    let only_store = !el.reasons.is_empty()
        && el.reasons.iter().all(|r| {
            r.field == "artifacts.mem.tiers.remote.store"
                && r.host.as_ref().is_some_and(serde_json::Value::is_null)
        });
    only_store.then(|| id.to_owned())
}

#[cfg(test)]
mod tests;
