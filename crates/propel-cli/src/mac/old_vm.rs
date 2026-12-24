//! The Linux VM that earlier versions ran the daemon in on a Mac, with Lima. Nothing uses it any more, but
//! its worlds and snapshots are only in it, and servers may still run there. All that Propel says of it is
//! said here: that it is there, how it is stopped, how a world comes out of it, and how it is deleted.
//!
//! Propel itself never runs `limactl`. What deletes the VM deletes worlds: it is only ever said together
//! with that, never as the remedy of something else.

use propel_core::Result;
use serde::Serialize;
use std::path::{Path, PathBuf};

/// The section of docs/developing.md on it.
pub const DOCS: &str =
    "https://github.com/propelmc/engine/blob/main/docs/developing.md#the-lima-vm-of-earlier-versions";

/// What deletes the VM and what those versions kept beside it, given their Lima directory. As a script of
/// its own it is the same in every shell. What another VM in there needs, stays: Lima's own `_*` go only
/// with the last one. And all of it does if `limactl` can't delete the VM.
const DELETE: &str = r#"cd "$0"; ! command -v limactl >/dev/null || LIMA_HOME=$0 limactl delete --force propel-vm; rm -rf propel-vm propel-vm.yaml .propel-bridge.lock ../bin/propel-linux-aarch64; ls | grep -qv "^_" || rm -rf _*; cd ..; rmdir lima 2>/dev/null || :"#;

/// What stops the VM. Its daemon first, which saves the worlds in its volumes for as long as that takes:
/// told to stop the VM alone, Lima gives the guest a few seconds and then ends it.
const STOP: &str = "limactl shell --workdir / propel-vm sudo systemctl stop propel.socket propel.service; limactl stop propel-vm";

/// What of those versions there is beside the VM, below the home.
const BESIDE: [&str; 3] = [
    "lima/propel-vm.yaml",
    "lima/.propel-bridge.lock",
    "bin/propel-linux-aarch64",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OldVm {
    pub path: PathBuf,
    /// The command that stops it, the worlds in its volumes saved.
    pub stop: String,
    /// The command that deletes it, with every world and snapshot in it.
    pub delete: String,
    /// How to save a world from it.
    pub docs: &'static str,
}

impl OldVm {
    /// The one under `home`, if its directory is there. (Lima may be gone, so it isn't asked.)
    pub fn find(home: &Path) -> Option<OldVm> {
        let lima = home.join("lima");
        let path = lima.join("propel-vm");
        path.is_dir().then(|| OldVm {
            path,
            stop: stop(&word(&lima)),
            delete: delete(&word(&lima)),
            docs: DOCS,
        })
    }

    /// What there is to say about it, a line each.
    pub fn says(&self) -> [String; 4] {
        [
            "not used any more, but its worlds and snapshots are only in it, and servers may still run there"
                .to_owned(),
            format!("to stop it, with the worlds in its volumes saved: {}", self.stop),
            format!("to save a world from it: {}", self.docs),
            format!(
                "to delete it, with every world and snapshot in it: {}",
                self.delete
            ),
        ]
    }
}

/// `lima` as a word of a shell's.
fn stop(lima: &str) -> String {
    format!("LIMA_HOME={lima} sh -ec '{STOP}'")
}

fn delete(lima: &str) -> String {
    format!("sh -ec '{DELETE}' {lima}")
}

fn word(p: &Path) -> String {
    let p = p.display().to_string();
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+@".contains(c);
    if p.chars().all(plain) {
        p
    } else {
        format!("'{}'", p.replace('\'', r"'\''"))
    }
}

/// Removes what is still there of those versions once the VM is gone. What was removed.
pub fn tidy(home: &Path) -> Result<Vec<PathBuf>> {
    let mut removed = Vec::new();
    if OldVm::find(home).is_some() {
        return Ok(removed);
    }
    for p in BESIDE.map(|p| home.join(p)) {
        if p.is_file() {
            propel_core::fsx::remove_any(&p)?;
            removed.push(p);
        }
    }
    // As the command does ([`DELETE`]): Lima's own go with the last VM. (An empty directory alone may be
    // anybody's.)
    let lima = home.join("lima");
    let limas = |e: std::io::Result<std::fs::DirEntry>| {
        e.is_ok_and(|e| e.file_name().as_encoded_bytes().starts_with(b"_"))
    };
    if removed.iter().any(|p| p.starts_with(&lima))
        && std::fs::read_dir(&lima).is_ok_and(|mut d| d.all(limas))
    {
        propel_core::fsx::remove_any(&lima)?;
        removed.retain(|p| !p.starts_with(&lima));
        removed.push(lima);
    }
    Ok(removed)
}

#[cfg(test)]
mod tests;
