//! Whom the kernel ends when the machine is out of memory: a build, then a server, never the daemon.
//!
//! Servers may take more than they were counted with ([`crate::room`]), so it can come to that. The
//! kernel ends the process that uses the most, plus what its `oom_score_adj` says, in thousandths of the
//! machine's memory. A daemon that is ended takes every server with it, so it says -1000: never. What it
//! starts would inherit that, so everything that takes memory says its own.

use crate::PropelError;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// What a process is to Propel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Who {
    /// `propel-engine serve`.
    Daemon,
    /// A server in ordinary memory. It goes before the machine's other programs, up to a fifth of the
    /// memory bigger than itself: it is Propel that counts on what may not be there. No more than that,
    /// or a server that has most of the memory would go before a build.
    Server,
    /// A server in 2 MiB pages: its end gives back next to nothing of what is missing.
    PooledServer,
    /// A build's VM, and the programs that the daemon runs: a build can be started again, and a request
    /// that fails loses nobody's world.
    Helper,
    /// The program that writes a snapshot's memory to the disk: it has next to nothing itself, and until it is
    /// done that memory stays in RAM.
    Writer,
}

impl Who {
    /// Whose VM `id` is.
    pub fn of_vm(id: &str) -> Who {
        match crate::instance::is_instance_id(id) {
            true => Who::Server,
            false => Who::Helper,
        }
    }

    /// Its `oom_score_adj`.
    pub fn adj(self) -> i64 {
        match self {
            Who::Daemon => -1000,
            Who::Server => 200,
            Who::PooledServer | Who::Writer => 0,
            Who::Helper => 1000,
        }
    }
}

/// Says that this process is the daemon. An error where it may not (a container without
/// `CAP_SYS_RESOURCE`): then it can go, and before a server too. What it serves on `uffd-4k` it maps itself,
/// so that the memory of all those servers counts as its own.
#[cfg(target_os = "linux")]
pub fn protect_daemon() -> std::io::Result<()> {
    std::fs::write("/proc/self/oom_score_adj", Who::Daemon.adj().to_string())
}

/// Says who child `pid` is. (Of one that is gone by now nobody needs to know.)
pub fn mark(pid: u32, who: Who) {
    #[cfg(target_os = "linux")]
    let _ = std::fs::write(format!("/proc/{pid}/oom_score_adj"), who.adj().to_string());
    #[cfg(not(target_os = "linux"))]
    let _ = (pid, who);
}

/// What a child calls between `fork` and `exec` to say that it is `who`: async-signal-safe calls alone,
/// and nothing allocated there.
#[cfg(target_os = "linux")]
pub fn marking(who: Who) -> impl Fn() + Send + Sync + 'static {
    let adj = who.adj().to_string();
    // SAFETY: a NUL-terminated path, a descriptor opened here, and a live buffer of that length.
    move || unsafe {
        let fd = libc::open(
            c"/proc/self/oom_score_adj".as_ptr(),
            libc::O_WRONLY | libc::O_CLOEXEC,
        );
        if fd >= 0 {
            libc::write(fd, adj.as_ptr().cast(), adj.len());
            libc::close(fd);
        }
    }
}

/// Why a server ended that the kernel ended for want of memory.
pub const ENDED: &str = "the machine ran out of memory (the kernel ended its VM)";

/// Whether the kernel ended a VM of a build. Noted as the VM goes, whatever the build was doing with it
/// just then: it may only have seen a connection close.
#[derive(Debug, Clone, Default)]
pub struct Noted(Arc<AtomicBool>);

impl Noted {
    pub fn note(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_noted(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    /// `e`, which the build failed with, or why it came to that.
    pub fn explain(&self, e: PropelError) -> PropelError {
        if !self.is_noted() {
            return e;
        }
        let log_tail = match e {
            PropelError::BootFailed { log_tail, .. } | PropelError::GuestCrashed { log_tail, .. } => log_tail,
            _ => Vec::new(),
        };
        PropelError::BootFailed {
            message: ENDED.into(),
            log_tail,
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn adj_of(pid: u32) -> i64 {
        let s = std::fs::read_to_string(format!("/proc/{pid}/oom_score_adj")).unwrap();
        s.trim().parse().unwrap()
    }

    #[test]
    fn a_child_goes_before_the_daemon_a_build_before_a_server() {
        let mut child = std::process::Command::new("sleep").arg("60").spawn().unwrap();
        // From what this test runs with, up only: down may take a capability.
        let own = adj_of(std::process::id());
        for (who, adj) in [
            (Who::PooledServer, 0),
            (Who::Writer, 0),
            (Who::Server, 200),
            (Who::Helper, 1000),
        ] {
            mark(child.id(), who);
            assert_eq!(who.adj(), adj);
            let is = adj_of(child.id());
            assert!((adj..=adj.max(own)).contains(&is), "{who:?}: {is}");
        }
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(Who::Daemon.adj(), -1000);
    }

    #[test]
    fn a_program_says_who_it_is_before_it_starts() {
        use std::os::unix::process::CommandExt;
        let mut c = std::process::Command::new("sleep");
        // SAFETY: what it runs between fork and exec makes async-signal-safe calls alone.
        unsafe {
            let mark = marking(Who::Helper);
            c.arg("60").pre_exec(move || {
                mark();
                Ok(())
            });
        }
        let mut child = c.spawn().unwrap();
        let is = adj_of(child.id());
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(is, 1000);
        // It says it of whoever calls it: up is always allowed, and back to where it was.
        let own = adj_of(std::process::id());
        let back = || std::fs::write("/proc/self/oom_score_adj", own.to_string()).unwrap();
        marking(Who::Helper)();
        assert_eq!(adj_of(std::process::id()), 1000);
        back();
        // The daemon says so, or hears that it may not.
        match protect_daemon() {
            Ok(()) => assert_eq!(adj_of(std::process::id()), -1000),
            Err(e) => {
                assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
                assert_eq!(adj_of(std::process::id()), own);
            }
        }
        back();
    }

    #[test]
    fn a_build_says_that_the_kernel_ended_its_vm_whatever_it_saw_of_that() {
        let closed = || PropelError::Internal("connection closed after 0 bytes".into());
        let noted = Noted::default();
        assert_eq!(noted.explain(closed()), closed());
        noted.clone().note();
        let ended = |log_tail| PropelError::BootFailed {
            message: ENDED.into(),
            log_tail,
        };
        assert_eq!(noted.explain(closed()), ended(vec![]));
        let tail = || vec!["paper: Loading".to_owned()];
        for e in [
            PropelError::GuestCrashed {
                message: "it exited".into(),
                log_tail: tail(),
            },
            PropelError::BootFailed {
                message: "the guest's control channel failed".into(),
                log_tail: tail(),
            },
        ] {
            assert_eq!(noted.explain(e), ended(tail()));
        }
    }

    #[test]
    fn a_vm_is_a_server_or_a_build() {
        assert_eq!(Who::of_vm(&crate::instance::instance_id()), Who::Server);
        assert_eq!(Who::of_vm("bld-01JQ"), Who::Helper);
    }
}
