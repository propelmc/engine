//! What the end of the daemon leaves time for. A checkpoint's memory is only in RAM until its disk tier is
//! written, and what is in RAM outlives a restart of the daemon, but not one of the machine. So a daemon
//! that is told to stop asks systemd what for: a restart ends at once, as the next daemon goes on with the
//! copies; before anything else it finishes those of checkpoints.
//!
//! It has [`MOST`] for them where systemd is told to wait that long (`EXTEND_TIMEOUT_USEC`, sd_notify(3)),
//! which the unit that `setup` installs allows (`NotifyAccess=main`). Else [`SHORT`]: where nobody can say
//! what comes next (a daemon started by hand, a container), or an older unit that ends it after its
//! `TimeoutStopSec`.

use crate::setup::Runner;
use std::time::Duration;

/// The most time all copies get: 30 GB on a disk that writes 100 MB a second.
pub const MOST: Duration = Duration::from_secs(5 * 60);
/// Their time where nobody waits longer: `docker stop`, for one, gives 10 s in all. What a copy has written by
/// then still goes to the disk, which takes longer on a slow one.
pub const SHORT: Duration = Duration::from_secs(5);
/// What the rest of the stop may take, before and after them.
const REST: Duration = Duration::from_secs(60);
/// The most seconds each of the two questions to systemd takes.
pub const ASK: u64 = 3;

/// What the daemon stops for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// Its service is restarted: the next daemon finds what is in RAM.
    Restart,
    /// Its service stops, or the machine does: a stopped service may stay so until the machine is off.
    Stop,
    Unknown,
}

/// The service this process runs in, from its `/proc/self/cgroup`.
fn service(cgroup: &str) -> Option<&str> {
    cgroup
        .lines()
        .filter_map(|l| l.split('/').rfind(|p| p.ends_with(".service")))
        .next_back()
}

/// What systemd says: `state` is its `SystemState`, `jobs` what it is doing (`JOB UNIT TYPE STATE` lines).
fn judge(state: &str, jobs: &str, service: Option<&str>) -> Why {
    if state.trim() == "stopping" {
        return Why::Stop;
    }
    let job = jobs.lines().find_map(|l| {
        let mut f = l.split_whitespace().skip(1);
        (f.next() == service).then(|| f.next()).flatten()
    });
    match job {
        Some("restart") => Why::Restart,
        Some("stop") => Why::Stop,
        _ => Why::Unknown,
    }
}

/// Asks systemd, with this process's `/proc/self/cgroup`. `Unknown` without one.
pub fn why(run: &dyn Runner, cgroup: &str) -> Why {
    let limit = ASK.to_string();
    let ask = |what: &[&str]| run.output(&[&["timeout", limit.as_str(), "systemctl"], what].concat());
    let Ok(state) = ask(&["show", "--property=SystemState", "--value"]) else {
        return Why::Unknown;
    };
    let service = service(cgroup);
    let jobs = service
        .and_then(|s| ask(&["list-jobs", "--plain", "--no-legend", s]).ok())
        .unwrap_or_default();
    judge(&state, &jobs, service)
}

/// How long the copies may take. `extend` asks systemd to wait for so long from now on; whether it could.
pub fn time_for_copies(why: Why, extend: impl FnOnce(Duration) -> bool) -> Duration {
    match why {
        Why::Restart => Duration::ZERO,
        Why::Stop if extend(MOST + REST) => MOST,
        Why::Stop | Why::Unknown => SHORT,
    }
}

/// Asks the service manager listening on `socket` (`$NOTIFY_SOCKET`) not to end the daemon within `d`.
#[cfg(unix)]
pub fn extend(socket: Option<&std::ffi::OsStr>, d: Duration) -> bool {
    use std::os::unix::net::UnixDatagram;
    let Some(socket) = socket.filter(|s| !s.is_empty()) else {
        return false;
    };
    let word = format!("EXTEND_TIMEOUT_USEC={}", d.as_micros());
    let sent = UnixDatagram::unbound().and_then(|s| s.send_to(word.as_bytes(), std::path::Path::new(socket)));
    if let Err(e) = &sent {
        crate::logln!("propel-engine serve: systemd isn't told to wait: {e}");
    }
    sent.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::RecordingRunner;

    const CGROUP: &str = "0::/system.slice/propel.service\n";

    #[test]
    fn the_service_is_the_innermost_one_of_the_cgroup() {
        assert_eq!(service(CGROUP), Some("propel.service"));
        assert_eq!(
            service("0::/system.slice/propel.service/daemon\n"),
            Some("propel.service")
        );
        assert_eq!(service("0::/user.slice/user-1000.slice/session-3.scope\n"), None);
        assert_eq!(service("0::/\n"), None);
        assert_eq!(service(""), None);
    }

    #[test]
    fn a_restart_a_stop_and_the_end_of_the_machine_are_told_apart() {
        let unit = Some("propel.service");
        // As systemd 259 prints them.
        let restart = "7318 propel.service restart running\n";
        let stop = "7402 propel.service stop running\n";
        assert_eq!(judge("running\n", restart, unit), Why::Restart);
        assert_eq!(judge("degraded\n", stop, unit), Why::Stop);
        assert_eq!(judge("stopping\n", "", None), Why::Stop, "started by hand");
        assert_eq!(judge("stopping\n", restart, unit), Why::Stop);
        // Nobody asked systemd to end it: a signal by hand.
        assert_eq!(judge("running\n", "", unit), Why::Unknown);
        assert_eq!(judge("running\n", "", None), Why::Unknown);
        assert_eq!(
            judge("running\n", "12 other.service restart waiting\n", unit),
            Why::Unknown
        );
    }

    #[test]
    fn systemd_is_asked_about_the_daemons_own_service() {
        let r = RecordingRunner::default();
        assert_eq!(why(&r, CGROUP), Why::Unknown, "it said nothing");
        assert_eq!(
            *r.log.borrow(),
            [
                "timeout 3 systemctl show --property=SystemState --value",
                "timeout 3 systemctl list-jobs --plain --no-legend propel.service"
            ]
        );
        let none = RecordingRunner {
            fail: vec!["systemctl"],
            ..RecordingRunner::default()
        };
        assert_eq!(why(&none, CGROUP), Why::Unknown);
        assert_eq!(none.log.borrow().len(), 1, "no systemd: not asked twice");
    }

    #[test]
    fn copies_get_the_time_that_systemd_grants() {
        assert_eq!(
            time_for_copies(Why::Restart, |_| panic!("asked for more")),
            Duration::ZERO
        );
        let mut asked = Duration::ZERO;
        let long = time_for_copies(Why::Stop, |d| {
            asked = d;
            true
        });
        assert_eq!(long, MOST);
        assert!(asked > MOST, "the rest of the stop has time too");
        assert_eq!(time_for_copies(Why::Stop, |_| false), SHORT);
        assert_eq!(time_for_copies(Why::Unknown, |_| panic!("nobody waits")), SHORT);
    }

    #[cfg(unix)]
    #[test]
    fn systemd_is_told_how_long_to_wait() {
        use std::ffi::OsStr;
        use std::os::unix::net::UnixDatagram;
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("notify");
        let systemd = UnixDatagram::bind(&path).unwrap();
        assert!(extend(Some(path.as_os_str()), Duration::from_secs(330)));
        let mut buf = [0; 64];
        let n = systemd.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"EXTEND_TIMEOUT_USEC=330000000");
        assert!(!extend(None, MOST), "the unit doesn't let it");
        assert!(!extend(Some(OsStr::new("")), MOST));
        assert!(!extend(Some(d.path().join("gone").as_os_str()), MOST));
    }
}
