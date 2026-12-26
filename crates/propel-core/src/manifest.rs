//! The snapshot manifest, `propel.snapshot/v1` (spec §2.2).
//!
//! Forward compatibility: readers ignore unknown fields *semantically* but preserve them — every
//! object, nested ones included, carries an `extra` map — so a re-commit never drops a newer
//! writer's data and `fingerprint_hash` stays verifiable. Every enum-valued field is an open enum:
//! unknown values parse, round-trip, and make the snapshot ineligible (`unsupported_snapshot`, or
//! a mismatch for `arch`) rather than unreadable.

use crate::digest::{Digest, Sha256Hex};
use crate::open_enum;
use crate::recipe::{Egress, ServerType};
use crate::{PropelError, Result};
use jiff::Timestamp;
use propel_proto::api::{PortProto, PortRole};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

pub const SNAPSHOT_SCHEMA: &str = "propel.snapshot/v1";

open_enum!(
    /// `ready` is the only restorable state; staging never has a manifest.
    pub SnapshotState { Ready => "ready", Invalid => "invalid" }
);
open_enum!(
    /// `durable` parses, but this build doesn't restore it.
    pub Lifecycle { Ephemeral => "ephemeral", Durable => "durable" }
);
open_enum!(
    /// v0.1 supports only `ephemeral-overlay`; `durable-volume` is the v0.2 value.
    pub DiskMode { EphemeralOverlay => "ephemeral-overlay", DurableVolume => "durable-volume" }
);
open_enum!(
    /// v0.1 always boots `anon-4k`, restorable by hugetlb-File and Uffd-4k alike (§4.2).
    pub BootMemory { Anon4k => "anon-4k" }
);

/// A host architecture Propel runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Arch {
    X86_64,
    Aarch64,
}

impl Arch {
    pub fn host() -> Option<Self> {
        match std::env::consts::ARCH {
            "x86_64" => Some(Arch::X86_64),
            "aarch64" => Some(Arch::Aarch64),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Arch::X86_64 => "x86_64",
            Arch::Aarch64 => "aarch64",
        }
    }
}

impl std::fmt::Display for Arch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

open_enum!(
    /// The fingerprint's `arch`: open, so a snapshot of an arch this build doesn't know reads as
    /// a mismatch rather than failing to parse.
    pub SnapshotArch { X86_64 => "x86_64", Aarch64 => "aarch64" }
);

impl From<Arch> for SnapshotArch {
    fn from(a: Arch) -> Self {
        SnapshotArch::from(a.as_str())
    }
}

/// Unknown keys of a manifest object, kept for the round trip.
pub type Extra = Map<String, Value>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Vmm {
    pub name: String,
    pub version: String,
    pub sha256: Sha256Hex,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostKernel {
    pub release: String,
    pub version: String,
    #[serde(flatten)]
    pub extra: Extra,
}

/// v0.2: the durable volume generation this snapshot captured.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskGeneration {
    pub volume_id: String,
    pub generation: u64,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Fingerprint {
    pub vmm: Vmm,
    pub host_kernel: HostKernel,
    pub cpu_fingerprint: Digest,
    pub arch: SnapshotArch,
    pub recipe_hash: Digest,
    pub assets_hash: Digest,
    pub memory_mib: u32,
    pub vcpus: u32,
    pub boot_memory: BootMemory,
    pub disk_mode: DiskMode,
    /// Always serialised (as `null` in v0.1) so the hash input shape is fixed.
    pub disk_generation: Option<DiskGeneration>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Fingerprint {
    /// `sha256(JCS(fingerprint))`. Fails only on a value JCS can't represent exactly (an integer
    /// beyond 2^53), which only an unknown field of a corrupt or hostile manifest can carry.
    pub fn hash(&self) -> Result<Digest> {
        crate::jcs::digest(self)
            .map_err(|e| PropelError::internal(format!("fingerprint is not canonicalisable: {e}")))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDigest {
    pub sha256: Sha256Hex,
    pub bytes: u64,
    #[serde(flatten)]
    pub extra: Extra,
}

impl FileDigest {
    /// The file at `path`, as it is now.
    pub fn of(path: &std::path::Path) -> crate::Result<FileDigest> {
        let f = crate::assets::installed::InstalledFile::record(path)?;
        Ok(FileDigest {
            sha256: f.sha256,
            bytes: f.bytes,
            extra: Extra::new(),
        })
    }
}

open_enum!(pub ImageRole { Rootfs => "rootfs", Server => "server" });

/// A drive image the vmstate references by absolute path (§2.1 absolute-path invariant).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageRef {
    pub role: ImageRole,
    pub path: String,
    pub sha256: Sha256Hex,
    /// Checked against the file size on every spawn (full sha256 only on `warm`/`prune --verify`).
    pub bytes: u64,
    #[serde(flatten)]
    pub extra: Extra,
}

open_enum!(
    /// What a hot tier's file is on: 2 MiB pages, RAM, or (macOS) the store's disk, whose page cache
    /// every restore shares.
    pub HotKind { Hugetlbfs => "hugetlbfs", Tmpfs => "tmpfs", Disk => "disk" }
);

impl HotKind {
    /// Every kind there is.
    pub const ALL: [HotKind; 3] = [HotKind::Hugetlbfs, HotKind::Tmpfs, HotKind::Disk];

    /// Whether such a file takes the host's RAM for as long as it is there. A volume's hibernate
    /// keeps its memory as a hot tier only where it doesn't: a sleeping world takes none.
    pub fn takes_ram(&self) -> bool {
        *self != HotKind::Disk
    }

    /// The kind of a hot tier that is a plain file, on this system.
    pub fn file() -> HotKind {
        if cfg!(target_os = "macos") {
            HotKind::Disk
        } else {
            HotKind::Tmpfs
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotTier {
    pub kind: HotKind,
    pub path: String,
    #[serde(flatten)]
    pub extra: Extra,
}

open_enum!(
    /// `failed` is only what a daemon answers of a `pending` one that it couldn't write
    /// ([`crate::daemon::disk`]), with an `error` beside it: a manifest in the store never says so.
    pub DiskTierState { Pending => "pending", Failed => "failed", Ready => "ready" }
);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskTier {
    pub state: DiskTierState,
    pub format: String,
    pub page_bytes: u64,
    pub compression: String,
    pub bytes: u64,
    pub index_sha256: Sha256Hex,
    #[serde(flatten)]
    pub extra: Extra,
}

impl DiskTier {
    /// Why it is `failed`, as the daemon says.
    pub fn failure(&self) -> Option<&str> {
        (self.state == DiskTierState::Failed)
            .then(|| self.extra.get("error").and_then(serde_json::Value::as_str))?
    }
}

open_enum!(
    /// `pending` while an upload runs (never committed remotely before it is `ready`).
    pub RemoteTierState { Pending => "pending", Ready => "ready" }
);

/// v0.2: the memory in an object store (`propel.chunks/v1`, the disk tier's format), paged in by
/// Range GETs. Where it is, never how to authenticate: credentials stay with the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteTier {
    pub state: RemoteTierState,
    /// The store's identity: its endpoint and bucket (`https://host/bucket`), or the base URL a
    /// public snapshot was pulled from.
    pub store: String,
    /// The snapshot's key prefix in the store (`<prefix>/snapshots/<fingerprint_hash>/<id>`).
    pub key_prefix: String,
    pub format: String,
    pub page_bytes: u64,
    pub compression: String,
    /// `mem.index.json`'s sha256 (the index pins every chunk's).
    pub index_sha256: Sha256Hex,
    /// `mem.chunks`' sha256, checked by a whole download.
    pub chunks_sha256: Sha256Hex,
    /// `mem.chunks` bytes.
    pub bytes: u64,
    /// Read without credentials (a plain `http(s)://` URL): any host can page it in.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub public: bool,
    /// A public snapshot whose publisher this host's operator vouched for when pulling it
    /// (`--trust-publisher`): its `vmstate` (which names the host files Firecracker opens, as
    /// root) is restored. A public tier without it is never restored. Set by the local pull
    /// alone, whatever the publisher's manifest says.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub trusted: bool,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tiers {
    pub hot: Option<HotTier>,
    pub disk: Option<DiskTier>,
    /// v0.2: absent unless the snapshot was pushed to (or pulled from) an object store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<RemoteTier>,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemArtifact {
    pub bytes: u64,
    pub nonzero_bytes: u64,
    pub tiers: Tiers,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artifacts {
    pub vmstate: FileDigest,
    pub images: Vec<ImageRef>,
    pub mem: MemArtifact,
    #[serde(flatten)]
    pub extra: Extra,
}

/// `artifacts.pages_meta`: a gVisor checkpoint's `pages_meta.img`, kept beside its vmstate
/// (an extra field: a reader that doesn't know it preserves it).
pub const PAGES_META: &str = "pages_meta";

impl Artifacts {
    /// The server directory's image, which a guest has as its second drive.
    pub fn server_image(&self) -> Option<&ImageRef> {
        self.images.iter().find(|i| i.role == ImageRole::Server)
    }

    /// The gVisor `pages_meta.img` digest, when the snapshot has one.
    pub fn pages_meta(&self) -> Option<FileDigest> {
        serde_json::from_value(self.extra.get(PAGES_META)?.clone()).ok()
    }

    pub fn set_pages_meta(&mut self, d: &FileDigest) {
        self.extra.insert(
            PAGES_META.to_owned(),
            serde_json::to_value(d).expect("a digest serialises"),
        );
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestPort {
    pub guest: u16,
    pub proto: PortProto,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<PortRole>,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerInfo {
    #[serde(rename = "type")]
    pub kind: ServerType,
    pub version: String,
    pub build: u32,
    pub protocol: u32,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestInfo {
    pub ports: Vec<GuestPort>,
    pub server: ServerInfo,
    pub java_args: Vec<String>,
    pub egress: Egress,
    pub debug_exec: bool,
    /// The server answers no status pings (`enable-status = false`): the build had none, and went by this line
    /// of its log, a regex (the recipe's `ready`). Nothing waits for an answer of one then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub up_by_line: Option<String>,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub schema: String,
    pub id: String,
    pub name: Option<String>,
    pub state: SnapshotState,
    pub created_at: Timestamp,
    pub max_age_s: u64,
    pub expires_at: Timestamp,
    pub lifecycle: Lifecycle,
    pub fingerprint: Fingerprint,
    pub fingerprint_hash: Digest,
    pub artifacts: Artifacts,
    pub guest: GuestInfo,
    /// Informational timings (`bake_ms`, `boot_to_ready_ms`, …); any JSON value, since a newer
    /// writer may record other kinds.
    #[serde(default)]
    pub stats: BTreeMap<String, Value>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Manifest {
    /// Parses `manifest.json`: the schema id must match exactly and `fingerprint_hash` must equal
    /// the recomputed hash (a mismatch means corruption or tampering).
    pub fn from_json(bytes: &[u8]) -> Result<Self> {
        let v: Value = serde_json::from_slice(bytes)
            .map_err(|e| PropelError::internal(format!("manifest is not JSON: {e}")))?;
        match v.get("schema").and_then(Value::as_str) {
            Some(SNAPSHOT_SCHEMA) => {}
            other => {
                return Err(PropelError::UnsupportedSnapshot {
                    id: v.get("id").and_then(Value::as_str).unwrap_or("?").to_owned(),
                    reasons: vec![propel_proto::api::IneligibleReason {
                        field: "schema".into(),
                        kind: propel_proto::api::IneligibleKind::Unsupported,
                        snapshot: other.map(|s| Value::String(s.to_owned())),
                        host: Some(Value::String(SNAPSHOT_SCHEMA.into())),
                    }],
                });
            }
        }
        let m: Manifest = serde_json::from_value(v)
            .map_err(|e| PropelError::internal(format!("manifest is malformed: {e}")))?;
        let actual = m.fingerprint.hash()?;
        if actual != m.fingerprint_hash {
            return Err(PropelError::internal(format!(
                "manifest {}: fingerprint_hash {} does not match fingerprint ({actual})",
                m.id, m.fingerprint_hash
            )));
        }
        Ok(m)
    }

    /// Pretty JSON as committed to disk (written last via tmp + fsync + rename).
    pub fn to_json_pretty(&self) -> Vec<u8> {
        let mut out = serde_json::to_vec_pretty(self).expect("manifests always serialise");
        out.push(b'\n');
        out
    }

    /// Re-derives `fingerprint_hash` after the fingerprint was built or changed.
    pub fn seal(&mut self) -> Result<()> {
        self.fingerprint_hash = self.fingerprint.hash()?;
        Ok(())
    }

    /// The API view (`GET /v1/snapshots/{id}`).
    pub fn to_api(
        &self,
        eligibility: &crate::eligibility::Eligibility,
    ) -> propel_proto::api::Snapshot<Manifest> {
        propel_proto::api::Snapshot::new(
            self.clone(),
            eligibility.is_eligible(),
            eligibility.reasons.clone(),
        )
    }
}

#[cfg(test)]
pub(crate) mod tests;
