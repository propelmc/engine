//! Embeds the committed jars of `guest/` (each verified against its `SHA256`) and the guest init
//! binary (`PROPEL_GUEST_INIT`, or a zero-byte stub).

#![allow(
    clippy::disallowed_macros,
    reason = "a build script talks to cargo through `println!`"
)]

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::{env, fs};

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// A committed jar, which must match its pinned digest: its path and that digest.
fn committed_jar(root: &Path, jar: &str, sha_file: &str, xtask: &str) -> (PathBuf, String) {
    let path = root.join(jar);
    let sha_path = root.join(sha_file);
    println!("cargo:rerun-if-changed={}", path.display());
    println!("cargo:rerun-if-changed={}", sha_path.display());
    let bytes = fs::read(&path)
        .unwrap_or_else(|e| panic!("read {}: {e} (run `cargo xtask {xtask}`)", path.display()));
    let pinned = fs::read_to_string(&sha_path).unwrap_or_else(|e| panic!("read {}: {e}", sha_path.display()));
    let pinned = pinned.split_whitespace().next().unwrap_or_default();
    let actual = sha256_hex(&bytes);
    if pinned != actual {
        panic!(
            "{jar} sha256 {actual} does not match {sha_file} {pinned}; rebuild with `cargo xtask {xtask}`"
        );
    }
    (path, actual)
}

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let root = manifest_dir.join("../..").canonicalize().expect("workspace root");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());

    let (agent, agent_sha) = committed_jar(
        &root,
        "guest/propel-guard-agent.jar",
        "guest/agent/SHA256",
        "agent",
    );
    let (flush, flush_sha) = committed_jar(
        &root,
        "guest/propel-flush.jar",
        "guest/flush/SHA256",
        "flush-plugin",
    );
    let (renew, renew_sha) = committed_jar(
        &root,
        "guest/propel-renew-agent.jar",
        "guest/renew/SHA256",
        "renew-agent",
    );
    let (load, load_sha) = committed_jar(
        &root,
        "guest/propel-load-agent.jar",
        "guest/load/SHA256",
        "load-agent",
    );

    // ---- guest init: real binary from `cargo xtask dist`, else a zero-byte stub ----
    println!("cargo:rerun-if-env-changed=PROPEL_GUEST_INIT");
    let (init_path, init_sha) = match env::var_os("PROPEL_GUEST_INIT").filter(|v| !v.is_empty()) {
        Some(p) => {
            let p = PathBuf::from(p);
            println!("cargo:rerun-if-changed={}", p.display());
            let bytes = fs::read(&p).unwrap_or_else(|e| panic!("PROPEL_GUEST_INIT={}: {e}", p.display()));
            assert!(!bytes.is_empty(), "PROPEL_GUEST_INIT={} is empty", p.display());
            (p.canonicalize().unwrap(), Some(sha256_hex(&bytes)))
        }
        None => {
            let stub = out.join("guest-init.stub");
            fs::write(&stub, b"").unwrap();
            (stub, None)
        }
    };

    let lit = |p: &Path| format!("{:?}", p.to_str().expect("utf-8 path"));
    let init_sha_lit = match &init_sha {
        Some(s) => format!("Some({s:?})"),
        None => "None".to_owned(),
    };
    let generated = format!(
        "pub const AGENT_JAR: &[u8] = include_bytes!({agent});\n\
         pub const AGENT_SHA256: &str = {agent_sha:?};\n\
         pub const FLUSH_JAR: &[u8] = include_bytes!({flush});\n\
         pub const FLUSH_SHA256: &str = {flush_sha:?};\n\
         pub const RENEW_JAR: &[u8] = include_bytes!({renew});\n\
         pub const RENEW_SHA256: &str = {renew_sha:?};\n\
         pub const LOAD_JAR: &[u8] = include_bytes!({load});\n\
         pub const LOAD_SHA256: &str = {load_sha:?};\n\
         pub const GUEST_INIT: &[u8] = include_bytes!({init});\n\
         pub const GUEST_INIT_SHA256: Option<&str> = {init_sha_lit};\n",
        agent = lit(&agent),
        flush = lit(&flush),
        renew = lit(&renew),
        load = lit(&load),
        init = lit(&init_path),
    );
    fs::write(out.join("embedded.rs"), generated).unwrap();
}
