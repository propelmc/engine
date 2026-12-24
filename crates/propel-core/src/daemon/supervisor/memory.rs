//! What the host has of memory while servers run: once a second, a look at `MemAvailable`
//! ([`crate::room::Watch`]). Servers may take more than they were counted with, so the host can run
//! short with nobody started. The daemon can't prevent that: it says so while there is still time to stop a
//! server, in the log, in `health` and in `ls`. (Not on macOS, which has no such number: it compresses and
//! swaps.)

use super::{Inner, guard};
#[cfg(any(target_os = "linux", test))]
use crate::room::{Turn, Watch};
use propel_proto::api::{BackendId, MemoryInfo, RoomPolicy};
#[cfg(target_os = "linux")]
use std::{sync::Arc, time::Duration};

/// How often it is looked at: a server's chunks come in at some 100 MiB a second at most.
#[cfg(target_os = "linux")]
const LOOK: Duration = Duration::from_secs(1);

/// `MemAvailable`, in bytes (`None` on macOS).
fn available() -> Option<u64> {
    crate::instance::mem_available(&std::fs::read_to_string("/proc/meminfo").ok()?)
}

/// One look by `watch` while `servers` and `builds` run, at what `available` reads; what the log says of it.
/// None with nothing running, unless memory was short.
#[cfg(any(target_os = "linux", test))]
fn look(
    watch: &mut Watch,
    servers: usize,
    builds: usize,
    available: impl Fn() -> Option<u64>,
) -> Option<String> {
    if servers + builds == 0 && !watch.is_short() {
        return None;
    }
    let now = available()?;
    watch.look(now).map(|turn| told(turn, now, servers))
}

/// What the log says of `turn`, with `available` bytes there and `servers` running.
#[cfg(any(target_os = "linux", test))]
fn told(turn: Turn, available: u64, servers: usize) -> String {
    let mib = available >> 20;
    match turn {
        Turn::Short => format!(
            "this machine is nearly out of memory: {mib} MiB available with {servers} server(s) running. \
             Stop one: with nothing left, the kernel ends one"
        ),
        Turn::Over => format!("this machine has memory again: {mib} MiB available"),
    }
}

impl Inner {
    /// Looks at the host's memory while something runs, until the shutdown.
    #[cfg(target_os = "linux")]
    pub(super) fn start_watch(self: &Arc<Self>) {
        let me = self.clone();
        let started = std::thread::Builder::new().name("memory".into()).spawn(move || {
            while !me.keeper_stop.sleep(LOOK) {
                let servers = guard(&me.table).live.len();
                let builds = guard(&me.builds).len();
                if let Some(told) = look(&mut guard(&me.watch), servers, builds, available) {
                    crate::logln!("propel-engine serve: {told}");
                }
            }
        });
        if let Err(e) = started {
            crate::logln!("propel-engine serve: nobody says when this machine runs out of memory ({e})");
        }
    }

    /// `Health.memory`, with `promised` bytes of RAM promised and not taken.
    pub(super) fn memory(&self, promised: u64) -> MemoryInfo {
        MemoryInfo {
            room: match self.cfg.backend {
                BackendId::Gvisor => RoomPolicy::Full,
                BackendId::Firecracker | BackendId::Hvf => self.cfg.room,
            },
            available_mib: available().map(|b| b >> 20),
            promised_mib: promised.div_ceil(1 << 20),
            short: guard(&self.watch).is_short(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_says_what_to_do_and_when_it_is_over() {
        let s = told(Turn::Short, 200 << 20, 7);
        assert!(
            s.contains("200 MiB available with 7 server(s)") && s.contains("Stop one"),
            "{s}"
        );
        assert_eq!(
            told(Turn::Over, 600 << 20, 6),
            "this machine has memory again: 600 MiB available"
        );
    }

    #[test]
    fn it_looks_while_something_runs_and_says_each_turn_once() {
        let mut w = Watch::default();
        let mib = |n: u64| move || Some(n << 20);
        assert_eq!(look(&mut w, 0, 0, || panic!("nothing runs")), None);
        assert_eq!(look(&mut w, 3, 0, mib(300)), None);
        assert_eq!(look(&mut w, 3, 0, || None), None, "not known here");
        let said = look(&mut w, 3, 0, mib(255)).unwrap();
        assert!(said.contains("nearly out of memory") && w.is_short(), "{said}");
        assert_eq!(look(&mut w, 3, 0, mib(100)), None, "once");
        // The last one ended: that it is over is still said.
        assert_eq!(look(&mut w, 0, 0, mib(400)), None);
        let said = look(&mut w, 0, 0, mib(512)).unwrap();
        assert!(said.contains("has memory again") && !w.is_short(), "{said}");
        // A build alone can use it up too.
        assert!(look(&mut w, 0, 1, mib(10)).is_some());
    }
}
