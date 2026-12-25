//! The program that runs one VM: Firecracker or gVisor's `runsc` on Linux, the VM host
//! (`propel-engine vm-host`) on macOS. Each platform has one `Vm`: it boots a server image or
//! restores a snapshot, can be paused and written out, and is killed, reaped and cleaned up after
//! when it is dropped. Nothing resumes a paused one.
//!
//! What is around it is the same everywhere: the slot and its forwarder, the admission, and
//! everything that is said to the guest ([`crate::boot::host`], [`crate::instance::host`]).

use crate::boot::{boot_failure, known_failure, stop_message, stop_requested};
use crate::net::slots::Slot;
use crate::{PropelError, Result};
use propel_proto::guest::LaunchEgress;
use std::fs::File;
use std::path::Path;
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "linux")]
use linux as here;
#[cfg(target_os = "macos")]
use mac as here;

pub use here::{Vm, any_left, consumed, end_known, end_of, end_strays, settle};

/// One request to the program, but a snapshot's.
pub const API_TIMEOUT: Duration = Duration::from_secs(10);
/// Loading a snapshot: the memory is mapped, device state is read (tens of ms).
pub const LOAD_TIMEOUT: Duration = Duration::from_secs(30);

/// Which VM it is, where it runs, and what it gets of its host.
#[derive(Debug, Clone, Copy)]
pub struct Place<'a> {
    pub id: &'a str,
    /// The instance directory: its working directory, with its sockets and logs.
    pub dir: &'a Path,
    pub slot: &'a Slot,
    /// The program itself. gVisor's comes with its boot or restore.
    pub program: &'a Path,
    /// In a cgroup of its own, where one can be made (Linux).
    pub cgroup: bool,
    pub egress: LaunchEgress,
    /// The guest ports the host reaches ([`Vm::direct`]), the game port first.
    pub ports: &'a [u16],
}

/// How long the parts of a start took.
#[derive(Debug, Clone, Copy)]
pub struct Started {
    /// Until the program took orders.
    pub spawn: Duration,
    /// Telling it what to run.
    pub configure: Duration,
    /// Starting the guest, or loading its snapshot.
    pub run: Duration,
    /// When that began.
    pub at: Instant,
    /// What it cost that the host's free memory is in small pieces, where that is known.
    pub shortage: Option<Shortage>,
}

impl Started {
    /// Of a program that is started and told all at once, at `at`: its guest runs since now.
    fn at_once(at: Instant) -> Started {
        Started {
            spawn: Duration::ZERO,
            configure: Duration::ZERO,
            run: at.elapsed(),
            at,
            shortage: None,
        }
    }
}

/// What it costs the start of a guest that too little of the host's free memory is in pieces of 2 MiB.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Shortage {
    /// How long the guest waited while the host made room.
    pub held: Duration,
    /// How much longer its start takes for what is still in small pieces.
    pub missing: Duration,
}

impl Shortage {
    /// What nobody notices isn't said.
    const SAID_FROM: Duration = Duration::from_secs(2);

    /// How much longer the start takes in all.
    pub fn longer(&self) -> Duration {
        self.held + self.missing
    }

    /// That it does, for whoever waits for the server. Not how much: one host takes half of [`Shortage::longer`],
    /// another three times as long.
    pub fn line(&self) -> Option<&'static str> {
        (self.longer() >= Shortage::SAID_FROM).then_some(
            "this start takes longer than usual: the host has enough free memory, but only in small pieces, and a \
             server starts slower on those",
        )
    }
}

/// How long a snapshot into a staging dir may take: the answer comes once the whole guest memory
/// is written, so the limit grows with the memory (about 1 s per 2 GiB on tmpfs). A disk gets as
/// long as a slow one needs (17 MB/s): the VM is paused and never resumes, so giving up loses its
/// world. What ends such a dump early is a stop ([`stop_requested`]).
pub fn snapshot_timeout(mem_mib: u32, on_disk: bool) -> Duration {
    let gib = u64::from(mem_mib).div_ceil(1024);
    Duration::from_secs(if on_disk {
        (60 * gib).max(120)
    } else {
        (5 * gib).max(60)
    })
}

/// New, empty logs in `dir`: the program's own and the guest's serial console. Firecracker appends
/// to its log, and a failure report reads both ([`boot_failure`]).
fn fresh_logs(dir: &Path) -> Result<(File, File)> {
    let new = |name: &str| {
        let p = dir.join(name);
        File::create(&p).map_err(|e| PropelError::io("create", &p, e))
    };
    Ok((
        new(crate::fc::config::FC_LOG)?,
        new(crate::fc::config::SERIAL_LOG)?,
    ))
}

/// A boot-style failure (with the logs' tails) relabelled for an instance by `as_kind`;
/// `infra_kvm_entry_failed` and every other code stay as they are.
pub fn relabel(e: PropelError, as_kind: fn(String, Vec<String>) -> PropelError) -> PropelError {
    match e {
        PropelError::BootFailed { message, log_tail } => as_kind(message, log_tail),
        other => other,
    }
}

fn restore_failed(message: String, log_tail: Vec<String>) -> PropelError {
    PropelError::RestoreFailed { message, log_tail }
}

/// The error of a server that ended while it was in use.
pub fn guest_crashed(message: String, log_tail: Vec<String>) -> PropelError {
    PropelError::GuestCrashed { message, log_tail }
}

/// [`boot_failure`] (the logs' tails; `KVM_EXIT_FAIL_ENTRY` in `fc.log` is the retryable
/// `infra_kvm_entry_failed`) as `restore_failed`.
pub fn restore_failure(message: String, dir: &Path) -> PropelError {
    relabel(boot_failure(message, dir, &[]), restore_failed)
}

impl Vm {
    /// Fails the boot once the VM is gone or a stop was requested. `tail`: Paper's log so far.
    pub fn check(&self, what: &str, tail: &[String]) -> Result<()> {
        let ended = (!self.running()).then(|| self.why(format!("{} exited", self.name())));
        check(ended, self.dir(), what, tail)
    }

    /// `why` it ended, unless the kernel ended it for want of memory.
    fn why(&self, why: String) -> String {
        match self.out_of_memory() {
            true => crate::oom::ENDED.into(),
            false => why,
        }
    }

    /// Why a server that was in use ended, `why` as far as its VM shows it: `guest_crashed` with the logs'
    /// tails, unless something else is known to have caused it ([`Vm::cause`]).
    pub fn crashed(&self, why: String) -> PropelError {
        let e = self
            .cause()
            .unwrap_or_else(|| boot_failure(self.why(why), self.dir(), &[]));
        relabel(e, guest_crashed)
    }

    /// Why its memory can't be served any more, if so, and with it the reason for whatever else fails from
    /// then on: the one place that says so of a server in use, be it saved just then or not. While it is
    /// restored that is [`Vm::check_restoring`].
    pub fn memory_failure(&self) -> Option<PropelError> {
        let why = self.failed()?;
        // Nobody reads the memory of a VM that ended, and its logs say why it did.
        Some(self.crashed(match self.running() {
            true => format!("the UFFD handler failed: {why}"),
            false => format!("{} exited", self.name()),
        }))
    }

    /// Fails the restore once its memory can't be served, the VM is gone, or a stop was requested. The
    /// object store's failure comes first, as the VM may end of it. All others come after the VM's end, which
    /// explains memory that nobody reads any more.
    pub fn check_restoring(&self, what: &str) -> Result<()> {
        if let Some(e) = self.cause() {
            return Err(relabel(e, restore_failed));
        }
        self.check(what, &[]).map_err(|e| relabel(e, restore_failed))?;
        match self.failed() {
            Some(why) => Err(restore_failure(
                format!("the UFFD handler failed {what}: {why}"),
                self.dir(),
            )),
            None => Ok(()),
        }
    }
}

/// `ended`: why the VM ended, where it did.
fn check(ended: Option<String>, dir: &Path, what: &str, tail: &[String]) -> Result<()> {
    if let Some(why) = ended {
        return Err(boot_failure(format!("{why} {what}"), dir, tail));
    }
    if stop_requested() {
        return Err(known_failure(stop_message(what), dir, tail));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dead_boot_fails_with_the_reason() {
        let d = tempfile::tempdir().unwrap();
        let ended = || Some("firecracker exited".into());
        let check = |ended| check(ended, d.path(), "during boot", &["a".into()]);
        check(None).unwrap();
        let e = check(ended()).unwrap_err();
        assert!(e.to_string().contains("firecracker exited during boot"), "{e}");
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let e = crate::boot::with_cancel(stop, || check(None)).unwrap_err();
        assert!(e.to_string().contains("stopped (cancelled) during boot"), "{e}");
        let e = relabel(check(ended()).unwrap_err(), restore_failed);
        assert!(
            matches!(&e, PropelError::RestoreFailed { log_tail, .. } if log_tail == &["paper: a"]),
            "{e:?}"
        );
    }

    #[test]
    fn a_failed_restore_shows_the_logs_of_this_start_only() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join(crate::fc::config::SERIAL_LOG), "of the one before").unwrap();
        let (mut own, mut serial) = fresh_logs(d.path()).unwrap();
        std::io::Write::write_all(&mut own, b"no such snapshot\n").unwrap();
        std::io::Write::write_all(&mut serial, b"Kernel panic\n").unwrap();
        match restore_failure("exited".into(), d.path()) {
            PropelError::RestoreFailed { message, log_tail } => {
                assert!(message.contains("exited"), "{message}");
                let tail = log_tail.join("\n");
                assert!(
                    tail.contains("no such snapshot") && tail.contains("Kernel panic"),
                    "{tail}"
                );
                assert!(!tail.contains("of the one before"), "{tail}");
            }
            e => panic!("{e:?}"),
        }
        // Any other failure keeps its own code.
        let e = relabel(PropelError::Internal("x".into()), restore_failed);
        assert!(matches!(e, PropelError::Internal(_)), "{e:?}");
        assert!(fresh_logs(&d.path().join("gone")).is_err());
    }

    #[test]
    fn a_start_says_that_it_is_slower_only_if_somebody_would_notice() {
        let cost = |held, missing| Shortage {
            held: Duration::from_millis(held),
            missing: Duration::from_millis(missing),
        };
        assert_eq!(Shortage::default().line(), None);
        assert_eq!(cost(900, 1050).line(), None);
        let line = cost(1100, 8400).line().unwrap();
        assert!(line.contains("longer than usual"), "{line}");
    }

    #[test]
    fn a_dump_gets_the_time_its_size_and_place_need() {
        assert_eq!(snapshot_timeout(2048, false), Duration::from_secs(60));
        assert_eq!(snapshot_timeout(32 * 1024, false), Duration::from_secs(160));
        assert_eq!(snapshot_timeout(1024, true), Duration::from_secs(120));
        assert_eq!(snapshot_timeout(8 * 1024, true), Duration::from_secs(480));
    }
}
