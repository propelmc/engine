//! Restore eligibility (spec §2.2): checked on every spawn, every rule a hard reject. Never
//! silently cold-boot.
//!
//! 1. `state == ready`;
//! 2. `now < expires_at`;
//! 3. the host's `vmm.{name,version,sha256}`, `host_kernel.{release,version}`, `cpu_fingerprint`,
//!    `arch` and `assets_hash` equal the fingerprint's;
//! 4. `lifecycle`, `disk_mode`, `boot_memory` and `disk_generation` are values this build restores
//!    — `ephemeral` with `ephemeral-overlay` and no generation, or `durable` with
//!    `durable-volume` and a generation; `anon-4k` boot memory — and every other enum value
//!    (image roles, memory tiers, server type, egress, ports) is one this build knows;
//!    a durable snapshot restores only onto its volume's exact generation, with no lease held
//!    (`disk_generation`, a mismatch: `snapshot_stale`). Every VM that writes a volume advances
//!    its generation first, so a hibernate snapshot can never be restored twice;
//! 5. every `artifacts.images[*].path` exists with the recorded size, and is where this store
//!    keeps an image of its role ([`image_path_problem`]): a baked server image under
//!    `images/`, the rootfs the snapshot's `assets_hash` installed — never another host path;
//! 6. the memory is somewhere: a ready disk tier, the hot file with the memory's size, or a ready
//!    remote tier this host can read (its store is the daemon's, whose credentials it has, or
//!    it is public); a remote tier on another store is a `mismatch` (`snapshot_stale`);
//! 7. a public snapshot (pulled from a plain URL) restores only when its publisher was trusted
//!    at the pull (`trusted`, `--trust-publisher`): its `vmstate` names the host files
//!    Firecracker opens as root (`unsupported_snapshot` otherwise).
//!
//! `recipe_hash`, `memory_mib` and `vcpus` describe the snapshot itself, not the host, and are not
//! compared here.

use crate::digest::Digest;
use crate::manifest::{
    Arch, BootMemory, DiskMode, DiskTierState, HostKernel, HotKind, ImageRef, ImageRole, Lifecycle, Manifest,
    RemoteTier, RemoteTierState, SnapshotState, Vmm,
};
use crate::recipe::{Egress, ServerType};
use crate::{PropelError, Result};
use jiff::Timestamp;
use propel_proto::api::{IneligibleKind, IneligibleReason};
use propel_proto::api::{PortProto, PortRole};
use serde_json::{Value, json};
use std::path::Path;

/// The current host's side of the fingerprint.
#[derive(Debug, Clone, PartialEq)]
pub struct HostFacts {
    pub vmm: Vmm,
    pub host_kernel: HostKernel,
    pub cpu_fingerprint: Digest,
    pub arch: Arch,
    pub assets_hash: Digest,
}

/// What the generation rule reads of a volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeFacts {
    pub generation: u64,
    /// A writer holds it (`volume.json`'s `lease`).
    pub leased: bool,
}

/// How image presence/size is observed (a real filesystem, or a table in tests).
pub trait ImageProbe {
    /// Size in bytes, or `None` if the path does not exist / is not a regular file.
    fn size(&self, path: &Path) -> Option<u64>;

    /// Volume `id`'s generation and lease; `None` when it doesn't exist (or isn't readable).
    fn volume(&self, _id: &str) -> Option<VolumeFacts> {
        None
    }

    /// Whether this host can page `tier` in: a public one always, another one only through
    /// the daemon's own store (whose credentials it holds).
    fn remote(&self, tier: &RemoteTier) -> bool {
        tier.public
    }

    /// The daemon's store (as tiers record it), for a refusal's message.
    fn remote_store(&self) -> Option<String> {
        None
    }

    /// `$PROPEL_HOME`, when known: every image path must then be one of its own
    /// ([`image_path_problem`]).
    fn home(&self) -> Option<&Path> {
        None
    }
}

/// Why `img` (of a snapshot built on `assets_hash`) is not an image this store holds, if it
/// isn't: a server image must be `images/sha256-<key>.ext4` or a base's
/// ([`Store::base_image`](crate::store::Store::base_image)), a rootfs the installed
/// `runtime/rootfs/sha256-<assets_hash>.ext4`. A manifest is data a publisher (or anyone who
/// edits it) controls, and these paths become drives a VM opens as root — or the source of a
/// volume's copy — so nothing else is ever used.
pub fn image_path_problem(home: &Path, assets_hash: &Digest, img: &ImageRef) -> Option<String> {
    let path = Path::new(&img.path);
    let ok = match &img.role {
        ImageRole::Server => {
            let images = crate::store::Store::new(home, Path::new("")).images_dir();
            path.parent() == Some(images.as_path())
                && path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(crate::store::Store::is_image)
        }
        ImageRole::Rootfs => path == crate::assets::AssetStore::new(home).rootfs(assets_hash),
        _ => false,
    };
    (!ok).then(|| {
        format!(
            "{} image {:?} is not one this store holds (under {})",
            img.role.as_str(),
            img.path,
            home.display()
        )
    })
}

/// The first of `m`'s images that is not this store's ([`image_path_problem`]).
pub fn images_problem(home: &Path, m: &Manifest) -> Option<String> {
    m.artifacts
        .images
        .iter()
        .find_map(|i| image_path_problem(home, &m.fingerprint.assets_hash, i))
}

/// [`ImageProbe`] over the local filesystem.
#[derive(Debug, Clone, Copy, Default)]
pub struct FsProbe;

impl ImageProbe for FsProbe {
    fn size(&self, path: &Path) -> Option<u64> {
        std::fs::metadata(path)
            .ok()
            .filter(|m| m.is_file())
            .map(|m| m.len())
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Eligibility {
    pub reasons: Vec<IneligibleReason>,
}

impl Eligibility {
    pub fn is_eligible(&self) -> bool {
        self.reasons.is_empty()
    }

    /// `Ok` when eligible; otherwise `unsupported_snapshot` if any value is unsupported by this
    /// build (a rebuild on this host is the only fix either way, but the code tells the user why),
    /// else `snapshot_stale`. All failing fields are listed.
    pub fn into_result(self, snapshot_id: &str) -> Result<()> {
        if self.is_eligible() {
            return Ok(());
        }
        let id = snapshot_id.to_owned();
        if self.reasons.iter().any(|r| r.kind == IneligibleKind::Unsupported) {
            Err(PropelError::UnsupportedSnapshot {
                id,
                reasons: self.reasons,
            })
        } else {
            Err(PropelError::SnapshotStale {
                id,
                reasons: self.reasons,
            })
        }
    }
}

fn reason(
    field: impl Into<String>,
    kind: IneligibleKind,
    snapshot: Option<Value>,
    host: Option<Value>,
) -> IneligibleReason {
    IneligibleReason {
        field: field.into(),
        kind,
        snapshot,
        host,
    }
}

/// A ready remote tier, if the snapshot has one.
pub fn remote_ready(m: &Manifest) -> Option<&RemoteTier> {
    m.artifacts
        .mem
        .tiers
        .remote
        .as_ref()
        .filter(|r| r.state == RemoteTierState::Ready)
}

/// Rule 6, which needs no host: `Some` when the memory is nowhere this host can read — a
/// memory-only snapshot's hot file is gone, or its only copy is a remote tier on a store this
/// host has no credentials for (a disk or remote tier in a state this build doesn't know is
/// rule 4's to report, not this one's).
pub fn memory_reason(m: &Manifest, probe: &dyn ImageProbe) -> Option<IneligibleReason> {
    let mem = &m.artifacts.mem;
    if mem
        .tiers
        .disk
        .as_ref()
        .is_some_and(|d| d.state == DiskTierState::Ready || !d.state.is_known())
    {
        return None;
    }
    let hot = mem.tiers.hot.as_ref();
    if hot.is_some_and(|h| probe.size(Path::new(&h.path)) == Some(mem.bytes)) {
        return None;
    }
    if mem.tiers.remote.as_ref().is_some_and(|r| !r.state.is_known()) {
        return None;
    }
    if let Some(r) = remote_ready(m) {
        if probe.remote(r) {
            return None;
        }
        return Some(reason(
            "artifacts.mem.tiers.remote.store",
            IneligibleKind::Mismatch,
            Some(json!(r.store)),
            Some(probe.remote_store().map_or(Value::Null, |s| json!(s))),
        ));
    }
    Some(reason(
        "artifacts.mem.tiers",
        IneligibleKind::MemoryLost,
        hot.map(|h| json!(h.path)),
        None,
    ))
}

/// The generation rule: a durable snapshot restores only onto the generation it recorded, with
/// the volume free. A volume that is gone, has moved on or is held is a `mismatch` (so
/// `snapshot_stale`).
pub fn generation_reason(m: &Manifest, probe: &dyn ImageProbe) -> Option<IneligibleReason> {
    let g = m.fingerprint.disk_generation.as_ref()?;
    if m.lifecycle != Lifecycle::Durable || m.fingerprint.disk_mode != DiskMode::DurableVolume {
        return None; // a malformed layout is rule 4's
    }
    let here = match probe.volume(&g.volume_id) {
        Some(v) if v.generation == g.generation && !v.leased => return None,
        Some(v) => json!({"volume_id": g.volume_id, "generation": v.generation, "leased": v.leased}),
        None => json!({"volume_id": g.volume_id, "missing": true}),
    };
    Some(reason(
        "fingerprint.disk_generation",
        IneligibleKind::Mismatch,
        Some(json!({"volume_id": g.volume_id, "generation": g.generation})),
        Some(here),
    ))
}

/// Rule 7: a public snapshot's `vmstate` is its publisher's, restored as root, so only one
/// pulled with `--trust-publisher` restores.
pub fn trust_reason(m: &Manifest) -> Option<IneligibleReason> {
    let r = m.artifacts.mem.tiers.remote.as_ref()?;
    (r.public && !r.trusted).then(|| {
        reason(
            "artifacts.mem.tiers.remote.trusted",
            IneligibleKind::Unsupported,
            Some(json!(false)),
            Some(json!("pull it again with --trust-publisher")),
        )
    })
}

/// Whether `now` is at or past the snapshot's expiry.
pub fn is_expired(m: &Manifest, now: Timestamp) -> bool {
    now >= m.expires_at
}

/// Evaluates every rule and collects every failure (not just the first).
pub fn check(m: &Manifest, host: &HostFacts, now: Timestamp, probe: &dyn ImageProbe) -> Eligibility {
    check_here(m, Some(host), now, probe)
}

/// [`check`] where the host may be unknown: then never eligible (a `host` reason), with every
/// rule that needs no host still evaluated.
pub fn check_here(
    m: &Manifest,
    host: Option<&HostFacts>,
    now: Timestamp,
    probe: &dyn ImageProbe,
) -> Eligibility {
    let mut r = Vec::new();
    if host.is_none() {
        r.push(reason(
            "host",
            IneligibleKind::HostUnknown,
            None,
            Some(json!("unknown: no Linux host with installed runtime assets")),
        ));
    }
    if m.state != SnapshotState::Ready {
        let kind = if m.state.is_known() {
            IneligibleKind::NotReady
        } else {
            IneligibleKind::Unsupported
        };
        r.push(reason(
            "state",
            kind,
            Some(json!(m.state.as_str())),
            Some(json!("ready")),
        ));
    }
    if is_expired(m, now) {
        r.push(reason(
            "expires_at",
            IneligibleKind::Expired,
            Some(json!(m.expires_at.to_string())),
            Some(json!(now.to_string())),
        ));
    }

    let f = &m.fingerprint;
    if let Some(host) = host {
        compare_host(&mut r, f, host);
    }
    unsupported_values(&mut r, m);
    r.extend(trust_reason(m));
    r.extend(generation_reason(m, probe));
    for (i, img) in m.artifacts.images.iter().enumerate() {
        let field = format!("artifacts.images[{i}].path");
        if let Some(home) = probe.home()
            && image_path_problem(home, &f.assets_hash, img).is_some()
        {
            // Never even stat'ed.
            r.push(reason(
                field,
                IneligibleKind::Unsupported,
                Some(json!(img.path)),
                Some(json!(home.display().to_string())),
            ));
            continue;
        }
        match probe.size(Path::new(&img.path)) {
            None => r.push(reason(
                field,
                IneligibleKind::ImageMissing,
                Some(json!(img.path)),
                None,
            )),
            Some(sz) if sz != img.bytes => {
                r.push(reason(
                    field,
                    IneligibleKind::ImageSizeMismatch,
                    Some(json!(img.bytes)),
                    Some(json!(sz)),
                ));
            }
            Some(_) => {}
        }
    }
    r.extend(memory_reason(m, probe));
    Eligibility { reasons: r }
}

/// Rule 3: the host's side of the fingerprint.
fn compare_host(r: &mut Vec<IneligibleReason>, f: &crate::manifest::Fingerprint, host: &HostFacts) {
    let mut cmp = |field: &str, snap: Value, here: Value| {
        if snap != here {
            r.push(reason(
                format!("fingerprint.{field}"),
                IneligibleKind::Mismatch,
                Some(snap),
                Some(here),
            ));
        }
    };
    cmp("vmm.name", json!(f.vmm.name), json!(host.vmm.name));
    cmp("vmm.version", json!(f.vmm.version), json!(host.vmm.version));
    cmp("vmm.sha256", json!(f.vmm.sha256), json!(host.vmm.sha256));
    cmp(
        "host_kernel.release",
        json!(f.host_kernel.release),
        json!(host.host_kernel.release),
    );
    cmp(
        "host_kernel.version",
        json!(f.host_kernel.version),
        json!(host.host_kernel.version),
    );
    cmp(
        "cpu_fingerprint",
        json!(f.cpu_fingerprint),
        json!(host.cpu_fingerprint),
    );
    cmp("arch", json!(f.arch), json!(host.arch));
    cmp("assets_hash", json!(f.assets_hash), json!(host.assets_hash));
}

/// Whether `m` holds a value this build doesn't restore (rule 4): it is `unsupported_snapshot`
/// whatever the host.
pub fn has_unsupported_values(m: &Manifest) -> bool {
    let mut r = Vec::new();
    unsupported_values(&mut r, m);
    !r.is_empty()
}

/// Rule 4: values this build restores, and every other enum value one it knows.
fn unsupported_values(r: &mut Vec<IneligibleReason>, m: &Manifest) {
    let f = &m.fingerprint;
    let mut unsupported = |field: &str, value: Value, supported: Value| {
        r.push(reason(
            field,
            IneligibleKind::Unsupported,
            Some(value),
            Some(supported),
        ));
    };
    // The two layouts this build restores: an ephemeral overlay, or a durable volume pinned to
    // a generation.
    let layout = match m.lifecycle {
        Lifecycle::Ephemeral => Some(DiskMode::EphemeralOverlay),
        Lifecycle::Durable => Some(DiskMode::DurableVolume),
        _ => None,
    };
    match layout {
        None => unsupported(
            "lifecycle",
            json!(m.lifecycle),
            json!([Lifecycle::Ephemeral, Lifecycle::Durable]),
        ),
        Some(mode) if f.disk_mode != mode => {
            unsupported("fingerprint.disk_mode", json!(f.disk_mode), json!([mode]));
        }
        Some(_) => {}
    }
    if f.boot_memory != BootMemory::Anon4k {
        unsupported(
            "fingerprint.boot_memory",
            json!(f.boot_memory),
            json!([BootMemory::Anon4k]),
        );
    }
    match (&f.disk_generation, m.lifecycle == Lifecycle::Durable) {
        (Some(g), false) => unsupported("fingerprint.disk_generation", json!(g), Value::Null),
        (None, true) => unsupported(
            "fingerprint.disk_generation",
            Value::Null,
            json!("{volume_id, generation}"),
        ),
        _ => {}
    }
    let mut unknown = |field: String, value: &str, known: &[&str]| {
        unsupported(&field, json!(value), json!(known));
    };
    for (i, img) in m.artifacts.images.iter().enumerate() {
        if !img.role.is_known() {
            unknown(
                format!("artifacts.images[{i}].role"),
                img.role.as_str(),
                ImageRole::KNOWN,
            );
        }
    }
    let tiers = &m.artifacts.mem.tiers;
    if let Some(h) = tiers.hot.as_ref().filter(|h| !h.kind.is_known()) {
        unknown(
            "artifacts.mem.tiers.hot.kind".into(),
            h.kind.as_str(),
            HotKind::KNOWN,
        );
    }
    if let Some(d) = tiers.disk.as_ref().filter(|d| !d.state.is_known()) {
        unknown(
            "artifacts.mem.tiers.disk.state".into(),
            d.state.as_str(),
            DiskTierState::KNOWN,
        );
    }
    if let Some(r) = tiers.remote.as_ref().filter(|r| !r.state.is_known()) {
        unknown(
            "artifacts.mem.tiers.remote.state".into(),
            r.state.as_str(),
            RemoteTierState::KNOWN,
        );
    }
    let g = &m.guest;
    if !g.server.kind.is_known() {
        unknown(
            "guest.server.type".into(),
            g.server.kind.as_str(),
            ServerType::KNOWN,
        );
    }
    if !g.egress.is_known() {
        unknown("guest.egress".into(), g.egress.as_str(), Egress::KNOWN);
    }
    for (i, p) in g.ports.iter().enumerate() {
        if !p.proto.is_known() {
            unknown(
                format!("guest.ports[{i}].proto"),
                p.proto.as_str(),
                PortProto::KNOWN,
            );
        }
        if let Some(role) = p.role.as_ref().filter(|r| !r.is_known()) {
            unknown(format!("guest.ports[{i}].role"), role.as_str(), PortRole::KNOWN);
        }
    }
}

#[cfg(test)]
mod tests;
