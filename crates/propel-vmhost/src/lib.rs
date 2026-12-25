//! The VM host of Propel on macOS: one process per VM, on Apple's Hypervisor.framework, without
//! root, without another VM around it, and with snapshots whose memory every clone shares until it
//! writes to it.
//!
//! It runs the guest that Firecracker runs on Linux: the same kernel, images and guest init. That
//! guest finds what it expects from Firecracker: two disks, a network card at a fixed address, a
//! vsock with Firecracker's own handshake on a Unix socket, random numbers, free page reporting.
//!
//! - `program` ([`run`]) is the process: `propel-engine` starts itself again as one. [`client`] starts
//!   it and talks to it; [`wire`] is what they say.
//! - `machine` is the VM: its CPUs' threads, starting, pausing and snapshots, over the framework's
//!   functions in `hv`. `cpu` is one CPU's registers, `pages` knows which of the memory was ever used,
//!   `board` is what a guest finds where, and `state` a snapshot's format.
//! - [`class`] is how much a thread gets of a busy Mac: a VM may give way to others until somebody waits.
//! - `device` is virtio over MMIO; `blk`, `net`, `vsock`, `rng` and `balloon` are the devices,
//!   `serial` the console.
//! - `mem` and `queue` stand between all of them and the guest, **which is not trusted**: it runs
//!   other people's plugins. No address or length from it is used unchecked, nothing it does makes
//!   the host's memory or its logs grow without a bound, and a driver that breaks the rules loses its
//!   device.
//!
//! Everything but `hv`, `cpu`, `pages`, `machine` and `program` builds and is tested on any Unix. Those
//! need a Mac that runs VMs: `crates/propel-cli/tests/vm_host.rs` drives them through the real program.
#![cfg(unix)]
// Elsewhere nothing puts the devices together: they are built for their tests.
#![cfg_attr(
    not(all(target_os = "macos", target_arch = "aarch64")),
    allow(dead_code, unused_imports)
)]

mod balloon;
mod blk;
mod board;
#[cfg(target_os = "macos")]
pub mod class;
pub mod client;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod cpu;
mod device;
mod fdt;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod hv;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod machine;
mod mem;
mod net;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod pages;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod program;
mod queue;
mod rng;
mod serial;
mod state;
mod vsock;
pub mod wire;

pub use board::{MOST_CPUS, MOST_MEMORY_MIB};
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use hv::supported;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use program::run;
pub use state::{FORMAT as SNAPSHOT_FORMAT, keep_hole, room_wanted, take_room};

use std::io::Write;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// The argument that makes `propel-engine` a VM host. The one after it is the process id of whoever
/// wants the VM: it ends with that one.
pub const COMMAND: &str = "vm-host";
/// What the program must be signed with for macOS to let it run VMs: a list of one, [`ENTITLEMENT`].
pub const ENTITLEMENTS: &str = include_str!("../entitlements.plist");
/// The right to use Apple's Hypervisor.framework.
pub const ENTITLEMENT: &str = "com.apple.security.hypervisor";

/// Writes `line` to standard error, which is this process's log, in one piece.
fn log(line: &str) {
    let _ = std::io::stderr().write_all(format!("{line}\n").as_bytes());
}

/// [`log`] for what a guest can cause as often as it likes: only the first few of a process are written.
fn log_few(line: &str) {
    static LEFT: AtomicU32 = AtomicU32::new(20);
    match LEFT.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1)) {
        Ok(1) => log(&format!("{line} (this VM's last message of the kind)")),
        Ok(_) => log(line),
        Err(_) => {}
    }
}

/// Starts a thread that needs little: a VM's process has several for each connection.
fn small_thread(name: &str, f: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name(name.into())
        .stack_size(64 << 10)
        .spawn(f)
        .map(drop)
}

/// Locks `m`. A thread that panicked with it ends the whole VM, so what it left doesn't matter.
fn lock<T: ?Sized>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Waits for `c`, up to `most`, as long as `on` says so of what `g` guards.
fn wait_while<'a, T>(
    c: &Condvar,
    g: MutexGuard<'a, T>,
    most: Duration,
    on: impl FnMut(&mut T) -> bool,
) -> MutexGuard<'a, T> {
    let r = c.wait_timeout_while(g, most, on);
    r.unwrap_or_else(PoisonError::into_inner).0
}

/// Whether something happens on `fd` that `events` asks for, within `most`.
fn ready(fd: RawFd, events: i16, most: Duration) -> bool {
    let mut p = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    // SAFETY: one live pollfd.
    unsafe { libc::poll(&raw mut p, 1, most.as_millis() as i32) > 0 }
}

/// Lets this process have more files: a player's connection takes two, a server's ports one each, and
/// what a Mac's terminal gives is 256.
pub fn more_files() {
    let mut l = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: a live rlimit, read and then written back with a larger current limit.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut l) == 0 {
            l.rlim_cur = l.rlim_cur.max(l.rlim_max.min(10_240));
            libc::setrlimit(libc::RLIMIT_NOFILE, &raw const l);
        }
    }
}
