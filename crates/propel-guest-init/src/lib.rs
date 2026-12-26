//! `propel-guest-init` — PID 1 of every Propel guest (spec §4.2). The library holds every part;
//! the binary is `main`.
//!
//! In order: mount the API filesystems, the server image and the `/run` + `/tmp` tmpfs (plus the
//! overlay in run mode); read `.propel/launch.json`; configure `lo`/`eth0` over raw rtnetlink;
//! start the STEP helper (vsock 53), the control channel (vsock 52) and the metadata service
//! ([`mds`]: HTTP/1.1 on `127.0.0.1:7172`, read-only, holding what the host pushes with control
//! `mds_set`); launch the JVM; then reap children forever (PID 1 must never exit). Control
//! `renew_random` has the agent in the JVM renew its random generators, and `hold_chunks` keep the
//! chunks around the spawn loaded ([`renew`]); `load_plugins` has another load plugins into the server
//! ([`load`]). A server that runs out of memory as it starts is ended, and the console says so ([`memory`]).
//! std, libc, sha2 and the `propel-proto` wire types only: no async runtime.
//!
//! Run as anything but PID 1 it prints its banner and exits, which is how the host checks a
//! build. The modules are portable so their tests run on every platform; only [`pid1`] and the
//! `linux` submodules touch Linux-only syscalls.

pub mod attach;
pub mod control;
pub mod disk;
pub mod flush;
pub mod java;
pub mod load;
pub mod logstore;
pub mod mds;
pub mod memory;
pub mod mounts;
pub mod netlink;
#[cfg(target_os = "linux")]
pub mod pid1;
pub mod reaper;
pub mod renew;
pub mod save;
pub mod step;
#[cfg(any(test, feature = "testkit"))]
pub mod testkit;

use propel_proto::{control as ctl, vsock};
use std::io;

/// `f.sync_all()`: the guest init's one fsync (the host's is `propel_core::fsx::fsync`, which
/// this crate can't depend on).
#[allow(
    clippy::disallowed_methods,
    reason = "the guest init's one sanctioned sync_all"
)]
pub(crate) fn fsync(f: &std::fs::File) -> io::Result<()> {
    f.sync_all()
}

pub fn banner() -> String {
    format!(
        "propel-guest-init {} (control protocol v{} on vsock {}, STEP on vsock {})",
        env!("CARGO_PKG_VERSION"),
        ctl::PROTOCOL,
        vsock::CONTROL_PORT,
        vsock::STEP_PORT
    )
}

/// A libc return value whose negative values mean "see errno".
pub(crate) trait SysRet: Copy {
    fn failed(self) -> bool;
}

impl SysRet for i32 {
    fn failed(self) -> bool {
        self < 0
    }
}

impl SysRet for isize {
    fn failed(self) -> bool {
        self < 0
    }
}

/// `r`, or the errno it signals.
pub(crate) fn cvt<T: SysRet>(r: T) -> io::Result<T> {
    if r.failed() {
        Err(io::Error::last_os_error())
    } else {
        Ok(r)
    }
}

/// A fresh `SOCK_CLOEXEC` socket.
#[cfg(target_os = "linux")]
pub(crate) fn socket(domain: i32, ty: i32, proto: i32) -> io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    // SAFETY: plain socket(2); the descriptor is fresh, so OwnedFd may own it.
    cvt(unsafe { libc::socket(domain, ty | libc::SOCK_CLOEXEC, proto) })
        .map(|fd| unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

#[cfg(test)]
mod tests {
    #[test]
    fn cvt_maps_negative_returns_to_errno() {
        assert_eq!(super::cvt(3i32).unwrap(), 3);
        assert_eq!(super::cvt(0isize).unwrap(), 0);
        // SAFETY: close of an fd that is never open sets EBADF.
        let r = unsafe { libc::close(-1) };
        assert_eq!(super::cvt(r).unwrap_err().raw_os_error(), Some(libc::EBADF));
    }

    #[test]
    fn banner_names_the_wire_ports() {
        let b = super::banner();
        assert!(
            b.contains("vsock 52") && b.contains("vsock 53") && b.contains("protocol v1"),
            "{b}"
        );
    }
}
