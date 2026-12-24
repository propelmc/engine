//! `runtime/assets.lock.json` (Firecracker) and `runtime/gvisor.lock.json` (gVisor): what is
//! installed, written last (write-tmp + rename) so its
//! presence means the install completed. A second `propel-engine setup` compares it against the
//! plan and checks every file's size — no hashing, no network — which is what keeps it under 2 s.

use super::{AssetPlan, AssetStore, ProviderKind, RuntimeAssets};
use crate::PropelError;
use crate::digest::{Digest, Sha256Hex};
use crate::manifest::Arch;
use propel_proto::api::BackendId;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

pub const INSTALLED_SCHEMA: &str = "propel.assets-installed/v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledFile {
    pub path: PathBuf,
    pub sha256: Sha256Hex,
    pub bytes: u64,
}

impl InstalledFile {
    /// Records `path` as it is on disk now (hashing it).
    pub fn record(path: &Path) -> crate::Result<InstalledFile> {
        let sha256 = super::download::sha256_file(path).map_err(|e| PropelError::io("read", path, e))?;
        InstalledFile::verified(path, sha256)
    }

    /// Records `path`, already verified to hold `sha256` by whoever just wrote it.
    pub fn verified(path: &Path, sha256: Sha256Hex) -> crate::Result<InstalledFile> {
        let bytes = std::fs::metadata(path)
            .map_err(|e| PropelError::io("read", path, e))?
            .len();
        Ok(InstalledFile {
            path: path.to_path_buf(),
            sha256,
            bytes,
        })
    }

    /// Present with the recorded size.
    pub fn looks_intact(&self) -> bool {
        std::fs::metadata(&self.path).is_ok_and(|m| m.is_file() && m.len() == self.bytes)
    }
}

/// What became of the e2fsprogs a plan pins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledE2fsprogs {
    pub version: String,
    /// The pinned archive's.
    pub sha256: Sha256Hex,
    /// The programs, by the paths they are run by ([`AssetStore::current_e2fsprogs`]); none if they
    /// couldn't be had ([`missing`](Self::missing)).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub programs: Vec<InstalledFile>,
    /// Why others are used in their place, found when these were to be installed. `setup` tries again,
    /// and so does another version of Propel; other commands don't.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledAssets {
    pub schema: String,
    pub provider: ProviderKind,
    pub arch: Arch,
    pub assets_hash: Digest,
    pub propel_version: String,
    /// [`AssetPlan::hash_inputs`]: every input sha256 the hash covers, for humans and audits.
    pub inputs: Value,
    /// Which runtime this is (absent from a v0.1 record: Firecracker).
    #[serde(default)]
    pub backend: BackendId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firecracker: Option<InstalledFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel: Option<InstalledFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runsc: Option<InstalledFile>,
    /// Absent from the record of a build that had none of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub e2fsprogs: Option<InstalledE2fsprogs>,
    pub rootfs: InstalledFile,
}

impl InstalledAssets {
    pub fn new(plan: &AssetPlan, provider: ProviderKind, a: &RuntimeAssets) -> InstalledAssets {
        InstalledAssets {
            schema: INSTALLED_SCHEMA.into(),
            provider,
            arch: plan.arch,
            assets_hash: a.assets_hash,
            propel_version: crate::VERSION.into(),
            inputs: plan.hash_inputs(),
            backend: plan.backend,
            firecracker: a.firecracker.clone(),
            kernel: a.kernel.clone(),
            runsc: a.runsc.clone(),
            e2fsprogs: a.e2fsprogs.clone(),
            rootfs: a.rootfs.clone(),
        }
    }

    pub fn runtime(&self) -> RuntimeAssets {
        RuntimeAssets {
            assets_hash: self.assets_hash,
            firecracker: self.firecracker.clone(),
            kernel: self.kernel.clone(),
            runsc: self.runsc.clone(),
            e2fsprogs: self.e2fsprogs.clone(),
            rootfs: self.rootfs.clone(),
        }
    }

    /// The Firecracker binary (empty on a gVisor install, which never runs one).
    pub fn firecracker_path(&self) -> PathBuf {
        self.firecracker
            .as_ref()
            .map(|f| f.path.clone())
            .unwrap_or_default()
    }

    /// The guest kernel (empty on a gVisor install).
    pub fn kernel_path(&self) -> PathBuf {
        self.kernel.as_ref().map(|f| f.path.clone()).unwrap_or_default()
    }

    /// Reads the Firecracker record; `None` when absent, unreadable or of another schema
    /// (reinstall).
    pub fn read(store: &AssetStore) -> Option<InstalledAssets> {
        InstalledAssets::read_for(store, BackendId::Firecracker)
    }

    /// Reads `backend`'s record (`None` as [`InstalledAssets::read`]).
    pub fn read_for(store: &AssetStore, backend: BackendId) -> Option<InstalledAssets> {
        let bytes = std::fs::read(store.installed_lock_for(backend)).ok()?;
        serde_json::from_slice::<InstalledAssets>(&bytes)
            .ok()
            .filter(|i| i.schema == INSTALLED_SCHEMA && i.backend == backend)
    }

    /// Writes the record atomically and durably: its presence must mean a complete install.
    pub fn write(&self, store: &AssetStore) -> crate::Result<()> {
        let mut text = serde_json::to_vec_pretty(self).map_err(PropelError::internal)?;
        text.push(b'\n');
        crate::fsx::write_atomic(&store.installed_lock_for(self.backend), &text, 0o644)
    }

    /// Whether this build is to install `plan` in its place by itself: it is another build's, whose guest
    /// side speaks another language or which had to do without the e2fsprogs, or files of it are gone. One
    /// this build made to another lock (`setup --assets-lock`) stays as it was asked for.
    pub fn outdated(&self, plan: &AssetPlan) -> bool {
        let guest = |v: &Value| v.get("guest").cloned();
        let another_build = self.propel_version != crate::VERSION;
        let (had, pin) = (self.e2fsprogs.as_ref(), plan.e2fsprogs.as_ref());
        if another_build && pin.is_some() && had.is_some_and(|e| e.missing.is_some()) {
            return true;
        }
        // A record without any is as one whose files are gone.
        let same_e2fsprogs = had.zip(pin).is_none_or(|(e, pin)| e.sha256 == pin.sha256);
        self.mismatch(plan).is_some()
            && (another_build
                || (self.assets_hash == plan.assets_hash() && same_e2fsprogs)
                || guest(&self.inputs) != guest(&plan.hash_inputs()))
    }

    /// Why this record does not satisfy `plan` (`None` = it does: skip the install).
    pub fn mismatch(&self, plan: &AssetPlan) -> Option<String> {
        let want = plan.assets_hash();
        if self.assets_hash != want {
            return Some(format!(
                "installed assets {} differ from this build's {want}",
                self.assets_hash
            ));
        }
        let want_backend = |b: BackendId| (plan.backend == b).then_some(());
        let microvms = want_backend(BackendId::Firecracker).or(want_backend(BackendId::Hvf));
        for (role, f, wanted) in [
            (
                "firecracker",
                self.firecracker.as_ref(),
                want_backend(BackendId::Firecracker),
            ),
            ("kernel", self.kernel.as_ref(), microvms),
            ("runsc", self.runsc.as_ref(), want_backend(BackendId::Gvisor)),
            ("rootfs", Some(&self.rootfs), Some(())),
        ] {
            let Some(f) = f else {
                if wanted.is_some() {
                    return Some(format!("no {role} is recorded"));
                }
                continue;
            };
            if !f.looks_intact() {
                return Some(format!("{role} {} is missing or changed size", f.path.display()));
            }
        }
        let pin = plan.e2fsprogs.as_ref()?;
        let Some(i) = &self.e2fsprogs else {
            return Some("no e2fsprogs are recorded".into());
        };
        if i.sha256 != pin.sha256 {
            return Some(format!(
                "installed e2fsprogs {} differ from this build's {}",
                i.version, pin.version
            ));
        }
        let gone = i.programs.iter().find(|f| !f.looks_intact())?;
        Some(format!("{} is missing or changed size", gone.path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_ignores_absent_corrupt_and_foreign_records() {
        let d = tempfile::tempdir().unwrap();
        let store = AssetStore::new(d.path());
        assert!(InstalledAssets::read(&store).is_none());
        std::fs::create_dir_all(&store.runtime).unwrap();
        std::fs::write(store.installed_lock(), b"{not json").unwrap();
        assert!(InstalledAssets::read(&store).is_none());
    }

    #[test]
    fn record_and_intact_track_size() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("f");
        std::fs::write(&p, b"abc").unwrap();
        let f = InstalledFile::record(&p).unwrap();
        assert_eq!(f.bytes, 3);
        assert_eq!(f.sha256, Sha256Hex::of(b"abc"));
        assert!(f.looks_intact());
        std::fs::write(&p, b"abcd").unwrap();
        assert!(!f.looks_intact());
        std::fs::remove_file(&p).unwrap();
        assert!(!f.looks_intact());
        assert!(InstalledFile::record(&p).is_err());
    }
}
