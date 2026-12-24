//! Artefacts embedded at build time by `build.rs`.
//!
//! - [`AGENT_JAR`]: `guest/propel-guard-agent.jar`; the build fails unless its sha256 equals the
//!   first token of `guest/agent/SHA256`.
//! - [`FLUSH_JAR`]: `guest/propel-flush.jar`, checked the same way against `guest/flush/SHA256`.
//! - [`RENEW_JAR`]: `guest/propel-renew-agent.jar`, against `guest/renew/SHA256`.
//! - [`LOAD_JAR`]: `guest/propel-load-agent.jar`, against `guest/load/SHA256`.
//! - [`GUEST_INIT`]: the static-musl `propel-guest-init` named by `PROPEL_GUEST_INIT` at build
//!   time (`cargo xtask dist`), or zero bytes in a plain `cargo build`.

include!(concat!(env!("OUT_DIR"), "/embedded.rs"));

/// The embedded guest init, or `env_unsupported` for a dev build (spec §1: `propel-engine setup`
/// refuses to build a rootfs from a stub).
pub fn guest_init() -> crate::Result<&'static [u8]> {
    if GUEST_INIT.is_empty() {
        Err(crate::PropelError::dev_build())
    } else {
        Ok(GUEST_INIT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::digest::Sha256Hex;

    #[test]
    fn embedded_jars_match_the_committed_pins() {
        for (dir, jar, sha) in [
            ("agent", AGENT_JAR, AGENT_SHA256),
            ("flush", FLUSH_JAR, FLUSH_SHA256),
            ("renew", RENEW_JAR, RENEW_SHA256),
            ("load", LOAD_JAR, LOAD_SHA256),
        ] {
            let pin = format!("{}/../../guest/{dir}/SHA256", env!("CARGO_MANIFEST_DIR"));
            let pin = std::fs::read_to_string(pin).unwrap();
            // Re-hashed here too, against a stale `OUT_DIR`.
            assert_eq!(Sha256Hex::of(jar).to_string(), sha, "{dir}");
            assert_eq!(Some(sha), pin.split_whitespace().next(), "{dir}");
            // A jar is a zip: local file header magic.
            assert_eq!(&jar[..4], b"PK\x03\x04", "{dir}");
        }
    }

    #[test]
    fn guest_init_stub_is_refused_and_real_init_is_hashed() {
        match GUEST_INIT_SHA256 {
            None => {
                assert!(GUEST_INIT.is_empty());
                let e = guest_init().unwrap_err();
                assert_eq!(e.code(), propel_proto::ErrorCode::EnvUnsupported);
                assert!(e.to_string().contains("dev build without guest init"));
            }
            Some(sha) => {
                assert_eq!(Sha256Hex::of(guest_init().unwrap()).to_string(), sha);
            }
        }
    }
}
