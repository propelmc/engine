//! Resolves the build id (`PROPEL_BUILD_ID`, else the short git commit, else `dev`) into
//! `env!("PROPEL_BUILD_ID_RESOLVED")`. It lives in the leaf crate so a new commit recompiles only
//! the CLI.
//!
//! Also embeds the `x86_64-unknown-linux-musl` `propel-engine` that a Windows client installs into
//! its WSL2 distro (`PROPEL_LINUX_X86_64`, set by `cargo xtask dist --target
//! x86_64-pc-windows-msvc`), or a zero-byte stub, with its sha256.

#![allow(
    clippy::disallowed_macros,
    reason = "a build script talks to cargo through `println!`"
)]

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::{env, fs, process::Command};

fn main() {
    linux_payload();
    println!("cargo:rerun-if-env-changed=PROPEL_BUILD_ID");
    let build_id = env::var("PROPEL_BUILD_ID")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            let root = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap()).join("../..");
            git_build_id(&root)
        });
    println!("cargo:rustc-env=PROPEL_BUILD_ID_RESOLVED={build_id}");
}

fn git(root: &Path, args: &[&str]) -> Option<String> {
    Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Short git commit of the workspace, or `dev` outside a checkout.
///
/// Watches what moves HEAD, resolved through git so worktrees (where `.git` is a file) work too:
/// the worktree's `HEAD`, the whole `refs/heads` directory (a loose ref that `git pack-refs`
/// deletes must not become a missing watched path, which would rerun this on every build), and
/// `packed-refs` once it exists.
fn git_build_id(root: &Path) -> String {
    let path = |p: &str| git(root, &["rev-parse", "--path-format=absolute", "--git-path", p]);
    for p in ["HEAD", "refs/heads", "packed-refs"] {
        if let Some(p) = path(p).filter(|p| Path::new(p).exists()) {
            println!("cargo:rerun-if-changed={p}");
        }
    }
    git(root, &["rev-parse", "--short=12", "HEAD"]).unwrap_or_else(|| "dev".to_owned())
}

/// `$OUT_DIR/linux_payload.rs`: `LINUX_X86_64` (the bytes) and `LINUX_X86_64_SHA256`.
fn linux_payload() {
    const VAR: &str = "PROPEL_LINUX_X86_64";
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    println!("cargo:rerun-if-env-changed={VAR}");
    let (path, sha) = match env::var_os(VAR).filter(|v| !v.is_empty()) {
        Some(p) => {
            let p = PathBuf::from(p);
            println!("cargo:rerun-if-changed={}", p.display());
            let bytes = fs::read(&p).unwrap_or_else(|e| panic!("{VAR}={}: {e}", p.display()));
            assert!(
                bytes.starts_with(b"\x7fELF"),
                "{VAR}={} is not an ELF binary",
                p.display()
            );
            // Its `e_machine`: a daemon for another machine would only fail inside the distro.
            let got = bytes.get(18..20).map(|m| u16::from_le_bytes([m[0], m[1]]));
            assert_eq!(
                got,
                Some(0x3E),
                "{VAR}={} is an ELF for another machine (e_machine {got:x?}, want 0x3e)",
                p.display()
            );
            (
                p.canonicalize().unwrap(),
                format!("Some({:?})", hex::encode(Sha256::digest(&bytes))),
            )
        }
        None => {
            let stub = out.join("linux-x86_64.stub");
            fs::write(&stub, b"").unwrap();
            (stub, "None".to_owned())
        }
    };
    let rs = format!(
        "pub const LINUX_X86_64: &[u8] = include_bytes!({:?});\npub const LINUX_X86_64_SHA256: Option<&str> = {sha};\n",
        path.to_str().expect("utf-8 path")
    );
    fs::write(out.join("linux_payload.rs"), rs).unwrap();
}
