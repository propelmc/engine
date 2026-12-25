//! Propel domain model.
//!
//! - [`recipe`]: `propel.toml` (strict schema + validation), [`resolved`]: the resolved recipe and
//!   its canonical `recipe_hash`, [`lock`]: `propel.lock`.
//! - [`manifest`]: the `propel.snapshot/v1` manifest, [`eligibility`]: the restore truth table.
//! - [`chunks`]: the `propel.chunks/v1` memory-image codec.
//! - [`error`]: [`PropelError`] with its HTTP status and CLI exit code; [`fsx`]: atomic writes;
//!   [`tool`]: the host tools Propel runs (e2fsprogs, `cp`).
//! - [`embedded`]: build-time artefacts (the jars of `guest/`, guest init).
//! - [`probe`]: host facts and environment classification, [`backing`]: the memory-backing
//!   decision, [`doctor`]: both as `propel-engine doctor` checks, [`macos`] / [`windows`]: what
//!   Propel needs of a Mac or a Windows PC.
//! - [`assets`]: the pinned runtime assets, `assets_hash` and the asset providers;
//!   [`setup`]: `propel-engine setup`'s host integration (group, udev rule, systemd units).
//! - The boot stack: [`boot`] (a cold boot, end to end), [`vmm`] (the program that runs one VM),
//!   [`fc`] (Firecracker's API, config, spawner and cgroups), `thp` (a guest's 2 MiB pages, Linux),
//!   [`net`] (slots and the forwarder), [`vsock`] (host end of the STEP and control channels),
//!   [`late_plugins`] (plugins for a server that runs) and [`layers`] (which of them a build may load so),
//!   [`console`] (ANSI stripping for `--expect`), [`mc`] (the Server List Ping client).

pub mod assets;
pub mod backing;
pub mod behind;
pub mod bell;
pub mod boot;
pub mod build;
pub mod checkpoint;
pub mod chunks;
pub mod console;
pub mod daemon;
pub mod digest;
pub mod doctor;
pub mod durable;
pub mod duration;
pub mod eligibility;
pub mod embedded;
pub mod error;
pub mod fc;
pub mod first;
pub mod fsx;
pub mod gvisor;
pub mod hostfp;
#[cfg(all(test, unix))]
pub mod hostmodel;
pub mod hugepool;
pub mod instance;
pub mod jar;
pub mod jcs;
pub mod late_plugins;
pub mod layers;
pub mod lock;
pub mod log;
pub mod macos;
pub mod manifest;
pub mod mc;
pub mod net;
pub mod oom;
pub mod pagesource;
pub mod paperclip;
pub mod probe;
pub mod recipe;
pub mod remote;
pub mod resolve;
pub mod resolved;
pub mod room;
pub mod scaffold;
pub mod setup;
pub mod snapshots;
pub mod staging;
pub mod store;
#[cfg(target_os = "linux")]
pub mod thp;
pub mod tool;
pub mod uffd;
pub mod velocity;
pub mod vm;
#[cfg(unix)]
pub mod vmm;
pub mod volume;
pub mod vsock;
pub mod windows;

pub use error::{PropelError, Result};
pub use propel_proto::open_enum;

/// The `propel-engine` version (workspace version).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Whether this process runs as root (effective uid 0).
pub fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions.
    #[cfg(unix)]
    return unsafe { libc::geteuid() == 0 };
    // The Windows client never runs anything as root: the daemon runs in WSL2.
    #[cfg(not(unix))]
    false
}

/// `propel-engine version` / `GET /v1/health` build identity; the binary supplies its build id.
pub fn version_info(build_id: &str) -> propel_proto::api::VersionInfo {
    propel_proto::api::VersionInfo {
        version: VERSION.to_owned(),
        build_id: build_id.to_owned(),
        agent_sha256: embedded::AGENT_SHA256.to_owned(),
        guest_init_sha256: embedded::GUEST_INIT_SHA256.map(str::to_owned),
        api: propel_proto::API_VERSION,
        linux_x86_64_sha256: None,
        e2fsprogs: None,
    }
}

#[cfg(test)]
pub(crate) mod testkit;

#[cfg(test)]
mod tests {
    #[test]
    fn version_info_reflects_the_embedded_artefacts() {
        let v = super::version_info("abc");
        assert_eq!(v.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(v.api, 1);
        assert_eq!(v.agent_sha256, super::embedded::AGENT_SHA256);
        assert_eq!(v.guest_init_sha256.as_deref(), super::embedded::GUEST_INIT_SHA256);
        assert_eq!(v.build_id, "abc");
    }
}

#[cfg(test)]
mod invariants {
    /// Spec §3.1: a VM is never resumed in place (pause → snapshot → kill). Firecracker's
    /// in-place resume is `PATCH /vm {"state": "<that word>"}`; the word must not appear
    /// anywhere, quoted or not (a serde variant would serialize to it).
    #[test]
    fn no_in_place_resume_anywhere_in_the_workspace() {
        let needle = concat!("Res", "umed");
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut hits = Vec::new();
        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            for e in std::fs::read_dir(&dir).unwrap().flatten() {
                let p = e.path();
                let name = e.file_name();
                if p.is_dir() {
                    if !matches!(name.to_str(), Some("target" | ".git" | ".xtask")) {
                        stack.push(p);
                    }
                } else if p
                    .extension()
                    .is_some_and(|x| ["rs", "sh", "toml", "yml", "json"].iter().any(|e| x == *e))
                    && std::fs::read_to_string(&p).is_ok_and(|s| s.contains(needle))
                {
                    hits.push(p);
                }
            }
        }
        assert!(hits.is_empty(), "in-place resume found in {hits:?}");
    }
}
