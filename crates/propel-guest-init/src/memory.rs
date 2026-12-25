//! Whether the server ran out of memory, which the host then gives as the reason of its end.
//!
//! The kernel kills a server that asks for more than there is: PID 1 sees the exit and the kernel's count
//! ([`Files::killed`]). Mostly it doesn't come to that. There is no swap, so what the kernel can still take back
//! are the pages of files, the JVM's own code among them, and it reads those again the moment they are gone.
//! Some megabytes go round like that for minutes, and nothing else happens. [`Watch`] ends such a server.
//! Some come through it all the same, so it waits long for that, and only says early that memory is short.
//!
//! A server may also fill its Java heap, however much memory there is beside it. It says so itself, and may
//! run on or not ([`Watch::heap_filled`], [`Watch::ended_of_heap`]).
//!
//! Both are only for a server that starts, up to its snapshot: one in use is never ended for it. One that a build
//! loads plugins into starts [`Watch::again`].

use crate::logstore::{LogStore, MAX_READ};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// How long a server may starve before it is given up. Of 58 first starts with 1 GiB that got through, the
/// hungriest (Paper 1.21.4 with three plugins) starved for 29 s in a row, and the next for 11 s. So this is
/// three times as long as that.
pub const STARVED_FOR: Duration = Duration::from_secs(90);
/// After how long to say that memory is short, for the case that something else gives up before.
pub const SHORT_FOR: Duration = Duration::from_secs(5);
/// How often to look.
const EVERY: Duration = Duration::from_secs(1);
/// Memory is short when less than this part of it could be had.
const SHORT: u64 = 50;
/// The least that the kernel keeps free for itself, in KiB ([`Files::min_free_kib`]).
const MIN_FREE_KIB: u64 = 8 << 10;
/// Which part of the time everything that could run has to wait for memory in a server that starves: the
/// kernel's `full`. It says what the lack costs. How many pages of files are read again doesn't: with a fast
/// disk a server gets through 200,000 a second, and others are stuck with 100,000. With 1 GiB, `full` is
/// below 0.01 as long as memory is left, and 0.2 to 0.7 in servers that never came up. It isn't near 1, as
/// the pages that were just read are used for a moment.
const STALLED: f64 = 0.2;
const PAGE: u64 = 4096;
/// How the JVM says that there is no room in its heap.
const HEAP_FULL: [&str; 2] = [
    "java.lang.OutOfMemoryError: Java heap space",
    // Not even enough for the error's own report.
    "java.lang.OutOfMemoryError thrown from the UncaughtExceptionHandler",
];

/// Where the kernel says how it is, injectable for tests.
#[derive(Debug, Clone)]
pub struct Files {
    pub meminfo: PathBuf,
    pub vmstat: PathBuf,
    pub zoneinfo: PathBuf,
    pub pressure: PathBuf,
}

impl Default for Files {
    fn default() -> Self {
        Files {
            meminfo: "/proc/meminfo".into(),
            vmstat: "/proc/vmstat".into(),
            zoneinfo: "/proc/zoneinfo".into(),
            pressure: "/proc/pressure/memory".into(),
        }
    }
}

/// What the kernel says at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    /// Bytes.
    pub total: u64,
    pub available: u64,
    /// For how long, since the boot, whatever had something to do waited for memory: for a page to be
    /// taken back from another use, or for one of a file that had just been taken.
    pub stalled: Duration,
}

impl Files {
    /// `None` where there are no such numbers: behind gVisor, and in a VM that isn't small
    /// ([`propel_proto::guest::PRESSURE`]).
    pub fn sample(&self) -> Option<Sample> {
        let mem = std::fs::read_to_string(&self.meminfo).ok()?;
        let pressure = std::fs::read_to_string(&self.pressure).ok()?;
        let bytes = |key| Some(value(&mem, key)? << 10);
        let full = pressure.lines().find(|l| l.starts_with("full "))?;
        let total = full.split_whitespace().find_map(|w| w.strip_prefix("total="))?;
        Some(Sample {
            total: bytes("MemTotal:")?,
            available: bytes("MemAvailable:")?,
            stalled: Duration::from_micros(total.parse().ok()?),
        })
    }

    /// What the kernel should keep free for itself (`min_free_kbytes`), in KiB: what it takes by its own
    /// formula, but no less than 8 MiB. Where 2 MiB pages may be used it raises that to some 45 MiB, for
    /// making more of them. The JVM uses none, and that is a lot of a small guest.
    pub fn min_free_kib(&self) -> u64 {
        let mem = std::fs::read_to_string(&self.meminfo).unwrap_or_default();
        MIN_FREE_KIB.max((16 * value(&mem, "MemTotal:").unwrap_or(0)).isqrt())
    }

    /// Whether the kernel has killed a process for lack of memory.
    pub fn killed(&self) -> bool {
        let vm = std::fs::read_to_string(&self.vmstat).unwrap_or_default();
        value(&vm, "oom_kill").is_some_and(|n| n > 0)
    }

    /// The VM's memory in MiB. (`MemTotal` lacks what the kernel took for itself.)
    pub fn mib(&self) -> u64 {
        let zones = std::fs::read_to_string(&self.zoneinfo).unwrap_or_default();
        let present = zones
            .lines()
            .filter_map(|l| l.trim_start().strip_prefix("present "))
            .filter_map(|n| n.trim().parse::<u64>().ok());
        (present.sum::<u64>() * PAGE).div_ceil(1 << 20)
    }
}

/// The number after `key`, the first word of a line.
fn value(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|l| {
        let mut words = l.split_whitespace();
        (words.next() == Some(key)).then(|| words.next()?.parse().ok())?
    })
}

/// What [`Watch::lacks`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lack {
    /// It has starved for [`SHORT_FOR`] and may still come up. Said once.
    Short,
    /// It has starved for [`STARVED_FOR`].
    Starved,
}

/// Looks after a server that starts.
#[derive(Debug)]
pub struct Watch {
    over: AtomicBool,
    seen: Mutex<Seen>,
    /// How far the server's log was read, until it said that its heap is full (`None`).
    log: Mutex<Option<u64>>,
}

#[derive(Debug, Default)]
struct Seen {
    last: Option<(Instant, Sample)>,
    starved_since: Option<Instant>,
    said: bool,
}

impl Default for Watch {
    fn default() -> Self {
        Watch {
            over: AtomicBool::new(false),
            seen: Mutex::default(),
            log: Mutex::new(Some(0)),
        }
    }
}

impl Watch {
    /// The server is up: it is in use from here on, or its snapshot is next. Whether it wasn't before.
    pub fn end(&self) -> bool {
        !self.over.swap(true, Ordering::SeqCst)
    }

    /// Nobody uses the server yet, and it gets more to start: it is looked after from here on as if it had just
    /// begun to log to `logs`.
    pub fn again(&self, logs: &LogStore) {
        *self.seen.lock().unwrap_or_else(PoisonError::into_inner) = Seen::default();
        *self.log.lock().unwrap_or_else(PoisonError::into_inner) = Some(logs.end());
        self.over.store(false, Ordering::SeqCst);
    }

    /// Whether a server that has ended did so as it started, with its heap full.
    pub fn ended_of_heap(&self) -> bool {
        !self.over.load(Ordering::SeqCst) && self.log.lock().unwrap_or_else(PoisonError::into_inner).is_none()
    }

    /// Whether the server has logged by now that its heap is full. It is said once.
    pub fn heap_filled(&self, logs: &LogStore) -> bool {
        let mut log = self.log.lock().unwrap_or_else(PoisonError::into_inner);
        while !self.over.load(Ordering::SeqCst)
            && let Some(at) = *log
            && let Ok((lines, next)) = logs.read(at, MAX_READ)
            && next > at
        {
            let full = lines.iter().any(|l| HEAP_FULL.iter().any(|f| l.text.contains(f)));
            *log = (!full).then_some(next);
            if full {
                return true;
            }
        }
        false
    }

    /// Whether the server lacks memory. To be asked often; `sample` is taken once each [`EVERY`], until the
    /// [`Watch::end`].
    pub fn lacks(&self, now: Instant, sample: impl FnOnce() -> Option<Sample>) -> Option<Lack> {
        if self.over.load(Ordering::SeqCst) {
            return None;
        }
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        let last = seen.last;
        if last.is_some_and(|(at, _)| now.duration_since(at) < EVERY) {
            return None;
        }
        let s = sample()?;
        seen.last = Some((now, s));
        let (at, before) = last?;
        if !starves(&before, &s, now.duration_since(at)) {
            seen.starved_since = None;
            return None;
        }
        let starved = now.duration_since(*seen.starved_since.get_or_insert(at));
        if starved >= STARVED_FOR {
            return Some(Lack::Starved);
        }
        (starved >= SHORT_FOR && !std::mem::replace(&mut seen.said, true)).then_some(Lack::Short)
    }
}

/// Whether there was no memory to be had `after` this long, and the server stood still for want of it for
/// much of that time.
fn starves(before: &Sample, s: &Sample, after: Duration) -> bool {
    let stalled = s.stalled.saturating_sub(before.stalled);
    s.available < s.total / SHORT && stalled.as_secs_f64() >= STALLED * after.as_secs_f64()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;

    /// Of a guest of 1024 MiB in which `available` MiB could be had, and nothing got on for `stalled` ms so
    /// far.
    fn sample(available: u64, stalled: u64) -> Sample {
        Sample {
            total: 984 * MIB,
            available: available * MIB,
            stalled: Duration::from_millis(stalled),
        }
    }

    /// What a server's guest said each second, as measured: how many MiB could be had, and for how many
    /// hundredths of the second nothing got on.
    fn measured(seconds: &[(u64, u64)]) -> Vec<Sample> {
        let mut stalled = 0;
        let mut one = |&(available, full): &(u64, u64)| {
            stalled += full * 10;
            sample(available, stalled)
        };
        seconds.iter().map(&mut one).collect()
    }

    /// What [`Watch::lacks`] says and when, asked at each second of `samples`.
    fn watch(samples: &[Sample]) -> Vec<(u64, Lack)> {
        let (w, start) = (Watch::default(), Instant::now());
        let ask = |(i, s): (usize, &Sample)| {
            let i = i as u64;
            Some((i, w.lacks(start + Duration::from_secs(i), || Some(*s))?))
        };
        samples.iter().enumerate().filter_map(ask).collect()
    }

    #[test]
    fn a_server_that_only_waits_for_memory_has_starved_after_a_while() {
        let (short, starved) = (SHORT_FOR.as_secs(), STARVED_FOR.as_secs());
        let stands = |n: u64| vec![(1, 45); n as usize];
        let seen = |s: &[(u64, u64)]| watch(&measured(s));
        assert_eq!(
            seen(&stands(starved + 1)),
            [(short, Lack::Short), (starved, Lack::Starved)]
        );

        // A second in which it got on begins it anew; so does memory that is there after all.
        for better in [(1, 10), (100, 45)] {
            let mut s = stands(starved);
            s.push(better);
            s.extend(stands(starved - 1));
            assert_eq!(seen(&s), [(short, Lack::Short)], "said once");
            s.extend(stands(1));
            assert_eq!(seen(&s).last(), Some(&(2 * starved, Lack::Starved)));
        }

        // Once it is up nobody looks any more.
        let w = Watch::default();
        w.end();
        assert_eq!(w.lacks(Instant::now(), || panic!("looked")), None);
    }

    /// Of first starts with 1 GiB and three plugins.
    #[test]
    fn what_was_measured_is_told_apart() {
        // Paper 1.21.11, which never came up: from here on it was the same until the build gave up.
        #[rustfmt::skip]
        let mut stuck = vec![
            (2, 43), (4, 49), (3, 46), (3, 51), (4, 27), (5, 28), (8, 31), (5, 25), (5, 25), (7, 23),
            (4, 25), (4, 25), (1, 29), (2, 33), (3, 41), (1, 43), (1, 44), (3, 46), (3, 44), (3, 39),
            (2, 40), (1, 45), (1, 47), (2, 46), (4, 44), (2, 41), (3, 45), (3, 39), (1, 39), (1, 41),
            (1, 47), (2, 49), (1, 45), (1, 50), (1, 46), (2, 38), (1, 36), (0, 39), (1, 39), (1, 41),
            (1, 40), (1, 42), (1, 43), (0, 47), (0, 49), (0, 52), (1, 53), (0, 54), (0, 67), (0, 66),
            (0, 54), (0, 52), (0, 53), (0, 50), (0, 53),
        ];
        stuck.resize(91, (0, 53));
        assert_eq!(watch(&measured(&stuck)), [(5, Lack::Short), (90, Lack::Starved)]);

        // Paper 1.21.4, which did, on the same kind of machine: the hungriest of all that got through.
        #[rustfmt::skip]
        let through = [
            (11, 1), (4, 19), (16, 18), (5, 24), (3, 27), (13, 18), (6, 3), (5, 21), (10, 14), (3, 9),
            (2, 37), (4, 38), (5, 38), (4, 33), (2, 11), (0, 44), (2, 40), (2, 44), (3, 43), (3, 42),
            (3, 41), (4, 43), (2, 31), (1, 38), (1, 38), (1, 40), (1, 39), (1, 37), (1, 38), (1, 42),
            (1, 41), (2, 41), (2, 35), (1, 38), (2, 43), (3, 35), (2, 42), (2, 47), (1, 47), (2, 47),
            (1, 46), (2, 45), (2, 48), (2, 47),
        ];
        assert_eq!(watch(&measured(&through)), [(19, Lack::Short)]);
    }

    #[test]
    fn it_looks_once_a_second_and_never_without_numbers() {
        let (w, now) = (Watch::default(), Instant::now());
        assert_eq!(w.lacks(now, || Some(sample(1, 0))), None);
        assert_eq!(w.lacks(now + EVERY / 2, || panic!("too soon")), None);
        assert_eq!(w.lacks(now + STARVED_FOR, || None), None);
        // A look that came late counts for all of the time since the last one.
        let late = |stalled| starves(&sample(1, 0), &sample(1, stalled), STARVED_FOR);
        assert!(!late(17_000) && late(18_000));
        assert_eq!(
            w.lacks(now + STARVED_FOR, || Some(sample(1, 18_000))),
            Some(Lack::Starved)
        );
    }

    #[test]
    fn the_kernel_keeps_what_its_formula_says_but_8_mib_at_least() {
        let d = tempfile::tempdir().unwrap();
        let f = Files {
            meminfo: d.path().join("meminfo"),
            ..Files::default()
        };
        assert_eq!(f.min_free_kib(), 8192);
        for (gib, kib) in [(1u64, 8192), (4, 8192), (16, 16384)] {
            std::fs::write(&f.meminfo, format!("MemTotal: {} kB\n", gib << 20)).unwrap();
            assert_eq!(f.min_free_kib(), kib, "{gib} GiB");
        }
    }

    #[test]
    fn a_full_heap_is_noticed_once_and_only_as_the_server_starts() {
        let d = tempfile::tempdir().unwrap();
        let logs = LogStore::create(&d.path().join("log"), crate::logstore::ROTATE_AT).unwrap();
        let (w, up) = (Watch::default(), Watch::default());
        logs.line("[Server thread/INFO]: Preparing level").unwrap();
        assert!(!w.heap_filled(&logs) && !w.heap_filled(&logs));
        logs.line("java.lang.OutOfMemoryError: Metaspace").unwrap();
        logs.line("Caused by: java.lang.OutOfMemoryError: Java heap space")
            .unwrap();
        logs.line("\tat java.base/java.util.Arrays.copyOf(Arrays.java:3537)")
            .unwrap();
        assert!(!w.ended_of_heap());
        assert!(w.heap_filled(&logs) && w.ended_of_heap());
        logs.line("java.lang.OutOfMemoryError: Java heap space").unwrap();
        assert!(!w.heap_filled(&logs), "said already");
        assert!(w.end() && !w.end());
        assert!(!w.ended_of_heap(), "it was up, so its end has another reason");
        up.end();
        assert!(!up.heap_filled(&logs));
        let bare = LogStore::create(&d.path().join("bare"), crate::logstore::ROTATE_AT).unwrap();
        bare.line("Exception: java.lang.OutOfMemoryError thrown from the UncaughtExceptionHandler in thread \"main\"")
            .unwrap();
        assert!(Watch::default().heap_filled(&bare), "too full to say more");
    }

    #[test]
    fn a_server_that_gets_plugins_in_a_build_is_looked_after_as_one_that_starts() {
        let d = tempfile::tempdir().unwrap();
        let logs = LogStore::create(&d.path().join("log"), crate::logstore::ROTATE_AT).unwrap();
        let (w, start) = (Watch::default(), Instant::now());
        let at = |secs| start + Duration::from_secs(secs);
        assert_eq!(w.lacks(start, || Some(sample(1, 0))), None);
        let short = w.lacks(at(5), || Some(sample(1, 5000)));
        assert_eq!(short, Some(Lack::Short));
        logs.line("java.lang.OutOfMemoryError: Java heap space").unwrap();
        assert!(w.heap_filled(&logs));
        w.end();
        assert_eq!(w.lacks(at(6), || panic!("looked")), None);

        w.again(&logs);
        assert!(!w.heap_filled(&logs) && !w.ended_of_heap(), "that was before");
        // Its first look only tells where it begins.
        assert_eq!(w.lacks(at(100), || Some(sample(1, 90_000))), None);
        assert_eq!(w.lacks(at(104), || Some(sample(1, 94_000))), None);
        let short = w.lacks(at(105), || Some(sample(1, 95_000)));
        assert_eq!(short, Some(Lack::Short), "said again");
        logs.line("java.lang.OutOfMemoryError: Java heap space").unwrap();
        assert!(w.heap_filled(&logs) && w.ended_of_heap());
        assert!(w.end());
    }

    #[test]
    fn reads_what_the_kernel_says() {
        let d = tempfile::tempdir().unwrap();
        let f = Files {
            meminfo: d.path().join("meminfo"),
            vmstat: d.path().join("vmstat"),
            zoneinfo: d.path().join("zoneinfo"),
            pressure: d.path().join("pressure"),
        };
        assert_eq!((f.sample(), f.killed(), f.mib()), (None, false, 0));
        // Of a guest of 1024 MiB with a starved server.
        std::fs::write(
            &f.meminfo,
            "MemTotal:        1007772 kB\nMemFree:           51264 kB\nMemAvailable:        164 kB\n\
             Buffers:              40 kB\nCached:            40120 kB\nSwapCached:            0 kB\n\
             Shmem:             36920 kB\n",
        )
        .unwrap();
        assert_eq!(f.sample(), None);
        std::fs::write(
            &f.pressure,
            "some avg10=99.00 avg60=80.12 avg300=30.31 total=41005002\n\
             full avg10=93.10 avg60=71.00 avg300=25.02 total=38200123\n",
        )
        .unwrap();
        assert_eq!(
            f.sample(),
            Some(Sample {
                total: 1_007_772 << 10,
                available: 164 << 10,
                stalled: Duration::from_micros(38_200_123),
            })
        );
        std::fs::write(&f.vmstat, "nr_free_pages 1\noom_kill 0\n").unwrap();
        assert!(!f.killed());
        std::fs::write(&f.vmstat, "oom_kill 1\n").unwrap();
        assert!(f.killed());
        std::fs::write(
            &f.zoneinfo,
            "Node 0, zone      DMA\n  pages free     3840\n        spanned  4095\n        present  3998\n\
             Node 0, zone    DMA32\n        present  258048\n",
        )
        .unwrap();
        assert_eq!(f.mib(), 1024);
        let d = Files::default();
        assert_eq!(d.vmstat, PathBuf::from("/proc/vmstat"));
        assert_ne!((d.meminfo, d.zoneinfo), (f.meminfo, f.zoneinfo));
        assert_eq!(d.pressure, PathBuf::from("/proc/pressure/memory"));
    }
}
