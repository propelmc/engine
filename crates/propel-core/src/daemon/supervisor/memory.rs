//! What the host has of memory while servers run: once a second, a look at `MemAvailable`
//! ([`crate::room::Watch`]). Servers may take more than they were counted with, so the host can run
//! short with nobody started. The daemon can't prevent that: it says so while there is still time to stop a
//! server, in the log, in `health` and in `ls`. (Not on macOS, which has no such number: it compresses and
//! swaps.)

#[cfg(any(target_os = "linux", test))]
use super::{Stop, guard};
#[cfg(any(target_os = "linux", test))]
use crate::room::{Turn, Watch};
use propel_proto::api::{BackendId, MemoryInfo, RoomPolicy};
#[cfg(any(target_os = "linux", test))]
use std::{sync::Mutex, time::Duration};

/// How often it is looked at: a server's chunks come in at some 100 MiB a second at most.
#[cfg(target_os = "linux")]
pub(super) const LOOK: Duration = Duration::from_secs(1);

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

/// Looks at what `available` reads `every` so often until `stop`, and has `say` what the log should tell.
/// `running`: how many servers and builds there are.
#[cfg(any(target_os = "linux", test))]
pub(super) fn keep_looking(
    watch: &Mutex<Watch>,
    (stop, every): (&Stop, Duration),
    running: impl Fn() -> (usize, usize),
    available: impl Fn() -> Option<u64>,
    say: impl Fn(String),
) {
    while !stop.sleep(every) {
        let (servers, builds) = running();
        // Not said with the lock held: `health` wants it too.
        let told = look(&mut guard(watch), servers, builds, &available);
        if let Some(told) = told {
            say(told);
        }
    }
}

/// `Health.memory` of a daemon with `room` on `backend`: `available` and `promised` (and not taken yet) in bytes.
pub(super) fn info(
    (room, backend): (RoomPolicy, BackendId),
    available: Option<u64>,
    promised: u64,
    short: bool,
    uncounted: Option<String>,
) -> MemoryInfo {
    MemoryInfo {
        room: match backend {
            BackendId::Gvisor => RoomPolicy::Full,
            BackendId::Firecracker | BackendId::Hvf => room,
        },
        available_mib: available.map(|b| b >> 20),
        promised_mib: promised.div_ceil(1 << 20),
        short,
        uncounted,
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

    #[test]
    fn it_goes_on_looking_until_it_is_stopped_and_says_what_changes() {
        let (watch, stop) = (Mutex::new(Watch::default()), Stop::default());
        let reads = std::cell::RefCell::new(vec![600, 200, 200, 600, 200]);
        let said = std::cell::RefCell::new(Vec::new());
        let available = || {
            let now = reads.borrow_mut().pop();
            if reads.borrow().is_empty() {
                stop.stop();
            }
            now.map(|mib| mib << 20)
        };
        let say = |s: String| {
            assert!(watch.try_lock().is_ok(), "health waits for the log");
            said.borrow_mut().push(s);
        };
        keep_looking(&watch, (&stop, Duration::ZERO), || (2, 0), available, say);
        let said = said.into_inner();
        assert_eq!(said.len(), 4, "{said:?}");
        for (s, is) in said
            .iter()
            .zip(["nearly out", "again: 600", "nearly out", "again: 600"])
        {
            assert!(s.contains(is), "{s}");
        }
        assert!(reads.into_inner().is_empty());
    }

    #[test]
    fn health_says_what_is_there_what_is_promised_and_how_servers_are_counted() {
        let of = |room, backend| info((room, backend), Some((300 << 20) + 5), (40 << 20) + 1, true, None);
        let m = of(RoomPolicy::Expected, BackendId::Firecracker);
        assert_eq!((m.available_mib, m.promised_mib, m.short), (Some(300), 41, true));
        assert_eq!((m.room, m.uncounted), (RoomPolicy::Expected, None));
        assert_eq!(
            of(RoomPolicy::Full, BackendId::Firecracker).room,
            RoomPolicy::Full
        );
        // gVisor's servers have no memory of their own that could be less than all of it.
        assert_eq!(of(RoomPolicy::Expected, BackendId::Gvisor).room, RoomPolicy::Full);
        let mac = info(
            (RoomPolicy::Expected, BackendId::Hvf),
            None,
            0,
            false,
            Some("why".into()),
        );
        assert_eq!((mac.available_mib, mac.promised_mib), (None, 0));
        assert_eq!(
            (mac.room, mac.uncounted),
            (RoomPolicy::Expected, Some("why".to_owned()))
        );
    }
}
