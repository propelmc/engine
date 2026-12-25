//! What small pages cost a guest that started on them: a line in the log for a start that was slow.
//!
//! Such a guest's CPUs either run it, or are in the host's kernel, which maps its memory page by page. Seconds of
//! the first and minutes of the second mean that it wasn't the server that took so long; many pages moved
//! meanwhile, that the kernel took from it what it had mapped (`tidying`).

use std::time::{Duration, Instant};

/// From this much on in the host's kernel, all CPUs of the guest together, the start was slow: 1 to 4 s where no
/// block is missing, up to 15 s with several hundred, and 35 to 520 s in the starts that took a minute or more.
const SLOW: Duration = Duration::from_secs(30);

/// Says at its end what the start cost, if it was slow.
pub(super) struct Toll<'a> {
    /// What the log calls the guest.
    id: &'a str,
    pid: u32,
    /// How many blocks of 2 MiB it started without.
    missing: usize,
    began: Instant,
    moved: u64,
    last: Spent,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Spent {
    time: Duration,
    guest: Duration,
    host: Duration,
    /// Pages that the host's kernel moved, anybody's.
    moved: u64,
}

impl<'a> Toll<'a> {
    pub(super) fn begins(id: &'a str, pid: u32, missing: usize) -> Toll<'a> {
        Toll {
            id,
            pid,
            missing,
            began: Instant::now(),
            moved: moved(&vmstat()).unwrap_or_default(),
            last: Spent::default(),
        }
    }

    /// Now and then: once the process is gone nobody can tell any more.
    pub(super) fn look(&mut self) {
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", self.pid)).unwrap_or_default();
        if let Some((guest, host)) = cpu(&stat) {
            self.last = Spent {
                time: self.began.elapsed(),
                guest,
                host,
                moved: moved(&vmstat()).unwrap_or_default().saturating_sub(self.moved),
            };
        }
    }
}

impl Drop for Toll<'_> {
    fn drop(&mut self) {
        self.look();
        if let Some(line) = self.last.line(self.missing) {
            crate::logln!("{}: {line}", self.id);
        }
    }
}

impl Spent {
    /// `None`: it wasn't slow.
    fn line(&self, missing: usize) -> Option<String> {
        (self.host >= SLOW).then(|| {
            format!(
                "a slow start, for {missing} blocks of 2 MiB on small pages: in its first {} s its CPUs ran the guest \
                 for {} s and were in this host's kernel for {} s, which moved {} pages meanwhile",
                self.time.as_secs(),
                self.guest.as_secs(),
                self.host.as_secs(),
                self.moved
            )
        })
    }
}

fn vmstat() -> String {
    std::fs::read_to_string("/proc/vmstat").unwrap_or_default()
}

/// How many pages the kernel has moved since it booted, of a `/proc/vmstat`.
fn moved(vmstat: &str) -> Option<u64> {
    let n = vmstat
        .lines()
        .find_map(|l| l.strip_prefix("pgmigrate_success "))?;
    n.trim().parse().ok()
}

/// How long a process ran, a guest's time included, and was in the kernel, of its `/proc/PID/stat`.
fn cpu(stat: &str) -> Option<(Duration, Duration)> {
    // After the name, which may hold anything: the state is field 3, `utime` 14 and `stime` 15.
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace().skip(14 - 3);
    // SAFETY: it takes a number and returns one.
    let per_second = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).ok()?;
    let mut next = || {
        let ticks: u64 = fields.next()?.parse().ok()?;
        Some(Duration::from_millis((ticks * 1000).checked_div(per_second)?))
    };
    Some((next()?, next()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slow_start_is_told_from_a_long_one() {
        let s = Duration::from_secs;
        let slow = Spent {
            time: s(204),
            guest: s(105),
            host: s(524),
            moved: 741_850,
        };
        assert_eq!(
            slow.line(350).unwrap(),
            "a slow start, for 350 blocks of 2 MiB on small pages: in its first 204 s its CPUs ran the guest for \
             105 s and were in this host's kernel for 524 s, which moved 741850 pages meanwhile"
        );
        // A server that has much to do.
        let long = Spent { host: s(15), ..slow };
        assert_eq!(long.line(350), None);
    }

    #[test]
    fn what_the_kernel_says_is_read() {
        let stat = "7 (fc (x) 1) S 1 7 7 0 -1 4194560 9 0 0 0 10500 52400 0 0 20 0 9 0 1 2 3";
        assert_eq!(
            cpu(stat).map(|(g, h)| (g.as_secs(), h.as_secs())),
            Some((105, 524))
        );
        assert_eq!((cpu(""), cpu("7 (fc) S 1")), (None, None));
        assert_eq!(
            moved("nr_free_pages 5\npgmigrate_success 12\npgmigrate_fail 3\n"),
            Some(12)
        );
        assert_eq!(moved(""), None);
    }

    #[test]
    fn a_process_that_is_gone_keeps_what_it_was_seen_with() {
        let mut t = Toll::begins("test", std::process::id(), 1);
        t.look();
        assert!(t.last.time > Duration::ZERO, "{:?}", t.last);
        let seen = t.last;
        // No process has this id.
        t.pid = u32::MAX;
        t.look();
        assert_eq!(t.last, seen);
    }
}
