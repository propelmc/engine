//! Runtime assets (spec §2.4): the pinned upstream inputs in `assets/assets.lock.toml`, the
//! `assets_hash` that names their combination, and the [`AssetProvider`]s that install them under
//! `$PROPEL_HOME/runtime/`.
//!
//! - [`AssetLock`]: the embedded (or `--assets-lock`) lock, strict schema.
//! - [`AssetPlan`]: the lock resolved for one arch plus the embedded guest payload; its
//!   [`assets_hash`](AssetPlan::assets_hash) hashes inputs, not output bytes (ext4 output isn't
//!   byte-reproducible), and never URLs or the provider — mirrors and Option 1 keep it unchanged.
//! - [`AssetStore`]: the `runtime/` layout. [`installed`]: the `assets.lock.json` record.
//! - [`LocalBuildProvider`] (v0.1) and [`GitHubReleaseProvider`] (Option 1, stub).

use crate::PropelError;
use crate::digest::{Digest, Sha256Hex};
use crate::manifest::Arch;
use propel_proto::api::BackendId;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub mod download;
pub mod github;
pub mod installed;
pub mod local;
pub mod oci;
pub mod rootfs;

pub use github::GitHubReleaseProvider;
pub use local::LocalBuildProvider;

/// The lock compiled into this build.
pub const EMBEDDED_LOCK: &str = include_str!("../../../assets/assets.lock.toml");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PerArch<T> {
    pub version: String,
    pub x86_64: T,
    pub aarch64: T,
}

impl<T> PerArch<T> {
    pub fn get(&self, arch: Arch) -> &T {
        match arch {
            Arch::X86_64 => &self.x86_64,
            Arch::Aarch64 => &self.aarch64,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FirecrackerAsset {
    pub url: String,
    pub sha256: Sha256Hex,
    /// Path of the binary inside the tarball.
    pub member: String,
    pub binary_sha256: Sha256Hex,
}

/// gVisor's release tarball (`.tar.zstd`): `runsc` and its `gvisor-bin/` sidecars.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GvisorAsset {
    pub url: String,
    pub sha256: Sha256Hex,
    /// `runsc` inside the tarball.
    pub binary_sha256: Sha256Hex,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileAsset {
    pub url: String,
    pub sha256: Sha256Hex,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JdkAsset {
    pub url: String,
    pub sha256: Sha256Hex,
    /// The tarball's top-level directory, replaced by `/opt/jdk`.
    pub strip: String,
}

/// The guest's fonts, the same on every arch: a zip of [`rootfs::FONT_FILES`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FontsAsset {
    pub version: String,
    pub url: String,
    pub sha256: Sha256Hex,
    /// The zip's top-level directory.
    pub strip: String,
}

/// The e2fsprogs for macOS' own VMs, on Apple silicon: a tarball of [`crate::tool::E2FSPROGS`] and
/// their notice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct E2fsprogsAsset {
    pub version: String,
    pub url: String,
    pub sha256: Sha256Hex,
    /// The tarball's top-level directory.
    pub strip: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegistrySource {
    /// `https://HOST` — the API root is `{registry}/v2/`.
    pub registry: String,
    pub repository: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Layer {
    pub digest: Digest,
    pub size: u64,
    pub media_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BaseArch {
    pub manifest_digest: Digest,
    pub layers: Vec<Layer>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BaseImage {
    pub image: String,
    pub index_digest: Digest,
    pub sources: Vec<RegistrySource>,
    pub x86_64: BaseArch,
    pub aarch64: BaseArch,
}

/// Who installs the runtime assets (spec §2.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKind {
    /// Download every input and build the rootfs on this host (v0.1).
    LocalBuild,
    /// Download a prebuilt rootfs (Option 1, stub).
    GithubRelease,
}

impl ProviderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ProviderKind::LocalBuild => "local-build",
            ProviderKind::GithubRelease => "github-release",
        }
    }
}

impl std::fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `assets/assets.lock.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssetLock {
    pub schema: u32,
    pub provider: ProviderKind,
    pub rootfs_build: u32,
    pub firecracker: PerArch<FirecrackerAsset>,
    pub kernel: PerArch<FileAsset>,
    /// The gVisor backend's runtime; a lock without it (`--assets-lock` from v0.1) can only
    /// install Firecracker.
    #[serde(default)]
    pub gvisor: Option<PerArch<GvisorAsset>>,
    /// A lock without them (written before Propel had its own) gets the embedded lock's.
    #[serde(default = "embedded_e2fsprogs")]
    pub e2fsprogs: E2fsprogsAsset,
    pub jdk: PerArch<JdkAsset>,
    /// A lock without them (written before the image had fonts) gets the embedded lock's.
    #[serde(default = "embedded_fonts")]
    pub fonts: FontsAsset,
    pub base: BaseImage,
}

pub const LOCK_SCHEMA: u32 = 1;

fn embedded_fonts() -> FontsAsset {
    AssetLock::embedded().fonts
}

fn embedded_e2fsprogs() -> E2fsprogsAsset {
    AssetLock::embedded().e2fsprogs
}

const GZIP_LAYER: &str = "application/vnd.oci.image.layer.v1.tar+gzip";
const DOCKER_GZIP_LAYER: &str = "application/vnd.docker.image.rootfs.diff.tar.gzip";

impl AssetLock {
    pub fn embedded() -> AssetLock {
        AssetLock::parse(EMBEDDED_LOCK, "embedded assets.lock.toml").expect("the embedded lock is valid")
    }

    /// Parses and validates a lock; `origin` names it in errors.
    pub fn parse(text: &str, origin: &str) -> crate::Result<AssetLock> {
        let invalid = |m: String| PropelError::InvalidArgument(format!("{origin}: {m}"));
        let lock: AssetLock = toml::from_str(text).map_err(|e| invalid(e.message().to_owned()))?;
        if lock.schema != LOCK_SCHEMA {
            return Err(invalid(format!(
                "schema must be {LOCK_SCHEMA}, not {}",
                lock.schema
            )));
        }
        if lock.base.sources.is_empty() {
            return Err(invalid("base.sources must list at least one registry".into()));
        }
        for s in &lock.base.sources {
            if !s.registry.starts_with("https://") || s.registry.ends_with('/') {
                return Err(invalid(format!(
                    "base.sources registry {:?} must be https://HOST with no trailing slash",
                    s.registry
                )));
            }
        }
        for arch in [Arch::X86_64, Arch::Aarch64] {
            let b = lock.base.for_arch(arch);
            if b.layers.is_empty() {
                return Err(invalid(format!("base.{arch} has no layers")));
            }
            if let Some(l) = b
                .layers
                .iter()
                .find(|l| l.media_type != GZIP_LAYER && l.media_type != DOCKER_GZIP_LAYER)
            {
                return Err(invalid(format!(
                    "base.{arch} layer {} has media type {:?}; only gzip tar layers are supported",
                    l.digest, l.media_type
                )));
            }
            let urls = [
                Some(&lock.firecracker.get(arch).url),
                Some(&lock.kernel.get(arch).url),
                lock.gvisor.as_ref().map(|g| &g.get(arch).url),
                Some(&lock.jdk.get(arch).url),
                Some(&lock.fonts.url),
                Some(&lock.e2fsprogs.url),
            ];
            // Each is a part of a path, and `uninstall` knows an e2fsprogs directory by its first digit.
            let versions = [
                Some(&lock.firecracker.version),
                Some(&lock.kernel.version),
                lock.gvisor.as_ref().map(|g| &g.version),
                Some(&lock.e2fsprogs.version),
            ];
            let plain = |v: &str| {
                v.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".+-".contains(&b))
            };
            let bad = versions.into_iter().flatten().find(|v| !plain(v));
            let digit = lock.e2fsprogs.version.starts_with(|c: char| c.is_ascii_digit());
            if let Some(v) = bad.or((!digit).then_some(&lock.e2fsprogs.version)) {
                return Err(invalid(format!("{v:?} is not a version")));
            }
            if let Some(u) = urls.into_iter().flatten().find(|u| !u.starts_with("https://")) {
                return Err(invalid(format!("{u:?} is not an https:// URL")));
            }
        }
        Ok(lock)
    }

    /// Reads `--assets-lock PATH`.
    pub fn from_file(path: &Path) -> crate::Result<AssetLock> {
        let text = std::fs::read_to_string(path).map_err(|e| PropelError::NotFound {
            kind: "assets lock".into(),
            id: format!("{} ({e})", path.display()),
        })?;
        AssetLock::parse(&text, &path.display().to_string())
    }
}

impl BaseImage {
    pub fn for_arch(&self, arch: Arch) -> &BaseArch {
        match arch {
            Arch::X86_64 => &self.x86_64,
            Arch::Aarch64 => &self.aarch64,
        }
    }
}

/// The guest-side files Propel itself puts into every rootfs (spec §2.4 step 3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestPayload {
    pub guest_init: Vec<u8>,
    pub agent_jar: Vec<u8>,
    /// Durable mode's flush plugin (linked into `plugins/` only by a durable boot).
    pub flush_jar: Vec<u8>,
    /// Gives each restored JVM random numbers of its own.
    pub renew_jar: Vec<u8>,
    /// Loads plugins into a server that runs already.
    pub load_jar: Vec<u8>,
}

impl GuestPayload {
    /// This build's payload; `env_unsupported` for a dev build that embeds the stub guest init.
    pub fn embedded() -> crate::Result<GuestPayload> {
        Ok(GuestPayload {
            guest_init: crate::embedded::guest_init()?.to_vec(),
            agent_jar: crate::embedded::AGENT_JAR.to_vec(),
            flush_jar: crate::embedded::FLUSH_JAR.to_vec(),
            renew_jar: crate::embedded::RENEW_JAR.to_vec(),
            load_jar: crate::embedded::LOAD_JAR.to_vec(),
        })
    }
}

/// A lock resolved for one arch, plus the guest payload: everything `assets_hash` covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetPlan {
    /// Which runtime this plan installs: Firecracker + its kernel, or gVisor's `runsc`. Each has
    /// its own `assets_hash` (and so its own rootfs and snapshots).
    pub backend: BackendId,
    pub arch: Arch,
    pub rootfs_build: u32,
    pub firecracker_version: String,
    pub firecracker: FirecrackerAsset,
    pub kernel_version: String,
    pub kernel: FileAsset,
    /// The gVisor release (`backend: gvisor` only).
    pub gvisor: Option<(String, GvisorAsset)>,
    /// The programs that make disks (`backend: hvf` only). No input of `assets_hash`.
    pub e2fsprogs: Option<E2fsprogsAsset>,
    pub jdk_version: String,
    pub jdk: JdkAsset,
    pub fonts: FontsAsset,
    pub base_image: String,
    pub base_index: Digest,
    pub base: BaseArch,
    pub sources: Vec<RegistrySource>,
    pub payload: GuestPayload,
}

impl AssetPlan {
    /// The Firecracker plan.
    pub fn new(lock: &AssetLock, arch: Arch, payload: GuestPayload) -> AssetPlan {
        AssetPlan {
            backend: BackendId::Firecracker,
            gvisor: None,
            e2fsprogs: None,
            arch,
            rootfs_build: lock.rootfs_build,
            firecracker_version: lock.firecracker.version.clone(),
            firecracker: lock.firecracker.get(arch).clone(),
            kernel_version: lock.kernel.version.clone(),
            kernel: lock.kernel.get(arch).clone(),
            jdk_version: lock.jdk.version.clone(),
            jdk: lock.jdk.get(arch).clone(),
            fonts: lock.fonts.clone(),
            base_image: lock.base.image.clone(),
            base_index: lock.base.index_digest,
            base: lock.base.for_arch(arch).clone(),
            sources: lock.base.sources.clone(),
            payload,
        }
    }

    /// The plan for `backend`; gVisor needs the lock's `[gvisor]` (`env_unsupported` without), and
    /// macOS' own VMs take the kernel and e2fsprogs, and no Firecracker.
    pub fn for_backend(
        lock: &AssetLock,
        arch: Arch,
        payload: GuestPayload,
        backend: BackendId,
    ) -> crate::Result<AssetPlan> {
        let mut plan = AssetPlan::new(lock, arch, payload);
        if backend == BackendId::Gvisor {
            let g = lock.gvisor.as_ref().ok_or_else(|| PropelError::EnvUnsupported {
                message: "this assets lock pins no gVisor release ([gvisor])".into(),
                remedy: Some("use the embedded lock, or add [gvisor] to --assets-lock".into()),
            })?;
            plan.gvisor = Some((g.version.clone(), g.get(arch).clone()));
        }
        if backend == BackendId::Hvf {
            plan.e2fsprogs = Some(lock.e2fsprogs.clone());
        }
        plan.backend = backend;
        Ok(plan)
    }

    /// The canonical object `assets_hash` is the JCS digest of. Inputs only: every upstream
    /// sha256, the guest payload digests, the rootfs build version and layout — no URLs, no
    /// provider. Nor e2fsprogs, which decide nothing of what a guest finds: a snapshot outlives a newer
    /// one, as it does on Linux, where they are the system's. A gVisor plan covers `runsc` instead of Firecracker and the kernel, one for macOS
    /// no Firecracker (each a schema of its own, so the hashes never collide).
    pub fn hash_inputs(&self) -> Value {
        if let Some((version, g)) = &self.gvisor {
            return json!({
                "schema": "propel.assets.gvisor/v1",
                "arch": self.arch,
                "rootfs_build": self.rootfs_build,
                "gvisor": { "version": version, "sha256": g.sha256, "binary_sha256": g.binary_sha256 },
                "jdk": { "version": self.jdk_version, "sha256": self.jdk.sha256, "strip": self.jdk.strip },
                "fonts": self.font_inputs(),
                "base": self.base_inputs(),
                "guest": self.guest_inputs(),
                "rootfs": rootfs::layout(),
            });
        }
        if self.backend == BackendId::Hvf {
            return json!({
                "schema": "propel.assets.hvf/v1",
                "arch": self.arch,
                "rootfs_build": self.rootfs_build,
                "kernel": { "version": self.kernel_version, "sha256": self.kernel.sha256 },
                "jdk": { "version": self.jdk_version, "sha256": self.jdk.sha256, "strip": self.jdk.strip },
                "fonts": self.font_inputs(),
                "base": self.base_inputs(),
                "guest": self.guest_inputs(),
                "rootfs": rootfs::layout(),
            });
        }
        json!({
            "schema": "propel.assets/v1",
            "arch": self.arch,
            "rootfs_build": self.rootfs_build,
            "firecracker": {
                "version": self.firecracker_version,
                "sha256": self.firecracker.sha256,
                "binary_sha256": self.firecracker.binary_sha256,
            },
            "kernel": { "version": self.kernel_version, "sha256": self.kernel.sha256 },
            "jdk": { "version": self.jdk_version, "sha256": self.jdk.sha256, "strip": self.jdk.strip },
            "fonts": self.font_inputs(),
            "base": self.base_inputs(),
            "guest": self.guest_inputs(),
            "rootfs": rootfs::layout(),
        })
    }

    fn font_inputs(&self) -> Value {
        json!({ "version": self.fonts.version, "sha256": self.fonts.sha256, "strip": self.fonts.strip })
    }

    fn base_inputs(&self) -> Value {
        json!({
            "image": self.base_image,
            "index_digest": self.base_index,
            "manifest_digest": self.base.manifest_digest,
            "layers": self.base.layers.iter().map(|l| l.digest).collect::<Vec<_>>(),
        })
    }

    fn guest_inputs(&self) -> Value {
        json!({
            "guest_init": Sha256Hex::of(&self.payload.guest_init),
            "guard_agent": Sha256Hex::of(&self.payload.agent_jar),
            "flush_plugin": Sha256Hex::of(&self.payload.flush_jar),
            "renew_agent": Sha256Hex::of(&self.payload.renew_jar),
            "load_agent": Sha256Hex::of(&self.payload.load_jar),
        })
    }

    pub fn assets_hash(&self) -> Digest {
        crate::jcs::digest(&self.hash_inputs()).expect("asset inputs hold no large integers")
    }

    /// One-line human summary of what gets installed.
    pub fn summary(&self) -> String {
        if let Some((version, _)) = &self.gvisor {
            return format!(
                "gVisor {version}, Temurin {}, DejaVu {}, {}",
                self.jdk_version, self.fonts.version, self.base_image
            );
        }
        let vmm = match self.backend {
            BackendId::Hvf => String::new(),
            _ => format!("Firecracker {}, ", self.firecracker_version),
        };
        format!(
            "{vmm}kernel {}, Temurin {}, DejaVu {}, {}",
            self.kernel_version, self.jdk_version, self.fonts.version, self.base_image
        )
    }
}

/// The records of what is installed ([`AssetStore::installed_lock_for`]).
pub(crate) const FIRECRACKER_RECORD: &str = "assets.lock.json";
pub(crate) const GVISOR_RECORD: &str = "gvisor.lock.json";
pub(crate) const HVF_RECORD: &str = "hvf.lock.json";

const CURRENT: &str = "current";

/// Whether `name` is one in `runtime/e2fsprogs/`: a version or [`AssetStore::current_e2fsprogs`].
pub(crate) fn is_e2fsprogs(name: &str) -> bool {
    name == CURRENT || name.starts_with(|c: char| c.is_ascii_digit())
}

/// `$PROPEL_HOME/runtime/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetStore {
    pub runtime: PathBuf,
}

impl AssetStore {
    pub fn new(propel_home: &Path) -> AssetStore {
        AssetStore {
            runtime: propel_home.join("runtime"),
        }
    }

    pub fn dl_dir(&self) -> PathBuf {
        self.runtime.join("dl")
    }

    /// Download cache entry, by content.
    pub fn dl(&self, sha256: &Sha256Hex) -> PathBuf {
        self.dl_dir().join(sha256.to_string())
    }

    pub fn firecracker(&self, version: &str, arch: Arch) -> PathBuf {
        self.runtime
            .join("firecracker")
            .join(format!("v{version}-{arch}"))
            .join("firecracker")
    }

    pub fn kernel(&self, version: &str, arch: Arch) -> PathBuf {
        self.runtime
            .join("kernel")
            .join(format!("vmlinux-{version}-{arch}"))
    }

    /// `rootfs/sha256-<hex>.ext4` (the `images/` naming: no `:` in file names).
    pub fn rootfs(&self, assets_hash: &Digest) -> PathBuf {
        self.runtime
            .join("rootfs")
            .join(format!("{}.ext4", assets_hash.file_stem()))
    }

    /// `gvisor/<version>-<arch>/`: `runsc` and its `gvisor-bin/` sidecars.
    pub fn gvisor_dir(&self, version: &str, arch: Arch) -> PathBuf {
        self.runtime.join("gvisor").join(format!("{version}-{arch}"))
    }

    pub fn runsc(&self, version: &str, arch: Arch) -> PathBuf {
        self.gvisor_dir(version, arch).join("runsc")
    }

    /// `gvisor/rootfs/sha256-<hex>/`: a gVisor rootfs image unpacked (`debugfs rdump`), the
    /// read-only tree every sandbox root is hard-linked from.
    pub fn gvisor_rootfs_dir(&self, assets_hash: &Digest) -> PathBuf {
        self.runtime
            .join("gvisor")
            .join("rootfs")
            .join(assets_hash.file_stem())
    }

    /// `gvisor/roots/`: one sandbox root per server image (the rootfs plus the image's server
    /// dir), content-addressed.
    pub fn gvisor_roots(&self) -> PathBuf {
        self.runtime.join("gvisor").join("roots")
    }

    /// `e2fsprogs/<version>-<of the archive's sha256>/`: the programs, their sums and their notice.
    pub fn e2fsprogs(&self, pin: &E2fsprogsAsset) -> PathBuf {
        let sha256 = pin.sha256.to_string();
        let name = format!("{}-{}", pin.version, &sha256[..12]);
        self.runtime.join("e2fsprogs").join(name)
    }

    /// `e2fsprogs/current`: a link to those in use, by which they are run ([`crate::tool`]). A program
    /// can't tell them from the pin of its own build: `setup --assets-lock` may have named others, which
    /// pack the rootfs before any record of them is written, and where the pinned ones couldn't be had
    /// the ones before them go on.
    pub fn current_e2fsprogs(&self) -> PathBuf {
        self.runtime.join("e2fsprogs").join(CURRENT)
    }

    pub fn build_dir(&self) -> PathBuf {
        self.runtime.join(".build")
    }

    /// The Firecracker install's record.
    pub fn installed_lock(&self) -> PathBuf {
        self.installed_lock_for(BackendId::Firecracker)
    }

    /// The record of `backend`'s install: both may be installed side by side.
    pub fn installed_lock_for(&self, backend: BackendId) -> PathBuf {
        match backend {
            BackendId::Firecracker => self.runtime.join(FIRECRACKER_RECORD),
            BackendId::Gvisor => self.runtime.join(GVISOR_RECORD),
            BackendId::Hvf => self.runtime.join(HVF_RECORD),
        }
    }
}

/// What a provider installed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeAssets {
    pub assets_hash: Digest,
    /// Firecracker and its kernel (the Firecracker backend).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firecracker: Option<installed::InstalledFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel: Option<installed::InstalledFile>,
    /// `runsc` (the gVisor backend); its sidecars sit next to it in `gvisor-bin/`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runsc: Option<installed::InstalledFile>,
    /// The programs that make disks (macOS' own VMs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub e2fsprogs: Option<installed::InstalledE2fsprogs>,
    pub rootfs: installed::InstalledFile,
}

/// Download accounting, for "the second `setup` downloads nothing".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadStats {
    pub downloads: u64,
    pub bytes: u64,
    /// Inputs found already verified in `runtime/dl/`.
    pub cached: u64,
}

/// Progress reporting for long installs. Every method has a no-op default.
pub trait Progress {
    /// A new phase, e.g. "Downloading Temurin 25.0.5.1+2".
    fn step(&self, _msg: &str) {}
}

/// Reports nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoProgress;
impl Progress for NoProgress {}

/// Installs a plan's runtime assets into a store (spec §2.4). Synchronous: callers with an
/// async runtime run it on a blocking task.
///
/// `ensure` also writes the record ([`installed::InstalledAssets`]), before it lets another install in the
/// same store go on.
pub trait AssetProvider: Send + Sync + std::fmt::Debug {
    fn kind(&self) -> ProviderKind;
    fn ensure(
        &self,
        plan: &AssetPlan,
        store: &AssetStore,
        p: &dyn Progress,
    ) -> crate::Result<(RuntimeAssets, DownloadStats)>;
}

/// The provider a lock names.
pub fn provider_for(
    kind: ProviderKind,
    transport: std::sync::Arc<dyn download::Transport>,
) -> Box<dyn AssetProvider> {
    match kind {
        ProviderKind::LocalBuild => Box::new(LocalBuildProvider::new(transport)),
        ProviderKind::GithubRelease => Box::new(GitHubReleaseProvider),
    }
}

#[cfg(test)]
pub(crate) mod tests;
