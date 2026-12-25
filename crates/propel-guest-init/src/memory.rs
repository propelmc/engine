//! Whether the server ran out of memory, which the host then gives as the reason of its end.
//!
//! The kernel kills a server that asks for more than there is: PID 1 sees the exit and the kernel's count
//! ([`killed`]). Mostly it doesn't come to that. There is no swap, so what the kernel can still take back
//! are the pages of files, the JVM's own code among them, and it reads those again the moment they are gone.
//! Some megabytes go round like that for minutes, and nothing else happens. [`Watch`] ends such a server.
//!
//! A server may also fill its Java heap, however much memory there is beside it. It says so itself, and may
//! run on or not ([`Watch::heap_filled`]).
//!
//! Both are only for a server that starts, up to its snapshot: one in use is never ended for it.

use crate::logstore::{LogStore, MAX_READ};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// How long nothing but files' pages may go round before the server is given up. A collection or a burst of
/// new classes that just fits takes a second or two.
pub const STARVED_FOR: Duration = Duration::from_secs(10);
/// How often to look.
const EVERY: Duration = Duration::from_secs(1);
/// Memory is short when less than this part of it could be had.
const SHORT: u64 = 50;
/// What the kernel keeps free for itself, in KiB. It takes some 45 MiB where 2 MiB pages may be used, for
/// making more of them. The JVM uses none, and that is a lot of a small guest.
pub const MIN_FREE_KIB: u32 = 8 << 10;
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
}

impl Default for Files {
    fn default() -> Self {
        Files {
            meminfo: "/proc/meminfo".into(),
            vmstat: "/proc/vmstat".into(),
            zoneinfo: "/proc/zoneinfo".into(),
        }
    }
}

/// What the kernel says at one moment. Pages, but for the bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub total: u64,
    pub available: u64,
    /// Of files on a disk, in memory now.
    pub files: u64,
    /// Read again although they were in memory not long ago, since the boot.
    pub refaults: u64,
}

impl Files {
    /// `None` where there are no such numbers (gVisor).
    pub fn sample(&self) -> Option<Sample> {
        let mem = std::fs::read_to_string(&self.meminfo).ok()?;
        let vm = std::fs::read_to_string(&self.vmstat).ok()?;
        let bytes = |key| Some(value(&mem, key)? << 10);
        let files = bytes("Buffers:")? + bytes("Cached:")?;
        Some(Sample {
            total: bytes("MemTotal:")?,
            available: bytes("MemAvailable:")?,
            files: files.saturating_sub(bytes("Shmem:")?) / PAGE,
            refaults: value(&vm, "workingset_refault_file")?,
        })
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

/// Looks after a server that starts.
#[derive(Debug)]
pub struct Watch {
    over: AtomicBool,
    seen: Mutex<Seen>,
    /// How far the server's log was read, until it said that its heap is full.
    log: Mutex<Option<u64>>,
}

#[derive(Debug, Default)]
struct Seen {
    last: Option<(Instant, Sample)>,
    starved_since: Option<Instant>,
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
    /// The server is up: it is in use from here on, or its snapshot is next.
    pub fn end(&self) {
        self.over.store(true, Ordering::SeqCst);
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

    /// Whether the server has starved for [`STARVED_FOR`]. To be asked often; `sample` is taken once each
    /// [`EVERY`], until the [`Watch::end`].
    pub fn starved(&self, now: Instant, sample: impl FnOnce() -> Option<Sample>) -> bool {
        if self.over.load(Ordering::SeqCst) {
            return false;
        }
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        let last = seen.last;
        if last.is_some_and(|(at, _)| now.duration_since(at) < EVERY) {
            return false;
        }
        let Some(s) = sample() else { return false };
        seen.last = Some((now, s));
        let Some((at, before)) = last else { return false };
        if !starves(&before, &s, now.duration_since(at)) {
            seen.starved_since = None;
            return false;
        }
        now.duration_since(*seen.starved_since.get_or_insert(at)) >= STARVED_FOR
    }
}

/// Whether there was no memory to be had `after` this long, and all pages of files were read again each
/// second.
fn starves(before: &Sample, s: &Sample, after: Duration) -> bool {
    let read_again = s.refaults.saturating_sub(before.refaults) as f64;
    s.available < s.total / SHORT && read_again >= s.files.max(1) as f64 * after.as_secs_f64()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;

    fn sample(available: u64, refaults: u64) -> Sample {
        Sample {
            total: 984 * MIB,
            available: available * MIB,
            files: 2000,
            refaults,
        }
    }

    /// Whether [`Watch::starved`] at each second of `samples`.
    fn watch(w: &Watch, samples: &[Sample]) -> Vec<bool> {
        let start = Instant::now();
        let at = |s: usize| start + Duration::from_secs(s as u64);
        let ask = |(i, s): (usize, &Sample)| w.starved(at(i), || Some(*s));
        samples.iter().enumerate().map(ask).collect()
    }

    #[test]
    fn a_server_whose_pages_only_go_round_has_starved_after_a_while() {
        let secs = STARVED_FOR.as_secs();
        let round = |n: u64| (0..n).map(|i| sample(1, i * 50_000));
        let got = watch(&Watch::default(), &round(secs + 2).collect::<Vec<_>>());
        assert_eq!(got.iter().position(|s| *s), Some(secs as usize), "{got:?}");

        // A second in which it got on begins it anew; so does memory that is there after all.
        for better in [sample(1, 5 * 50_000 + 10), sample(100, 6 * 50_000)] {
            let after = better.refaults;
            let mut s: Vec<_> = round(6).collect();
            s.push(better);
            s.extend((1..secs).map(|i| sample(1, after + i * 50_000)));
            assert!(!watch(&Watch::default(), &s).contains(&true));
            s.extend((secs..=secs).map(|i| sample(1, after + i * 50_000)));
            assert_eq!(watch(&Watch::default(), &s).last(), Some(&true));
        }

        // Once it is up nobody looks any more.
        let w = Watch::default();
        w.end();
        assert!(!w.starved(Instant::now(), || panic!("looked")));
    }

    #[test]
    fn it_looks_once_a_second_and_never_without_numbers() {
        let (w, now) = (Watch::default(), Instant::now());
        assert!(!w.starved(now, || Some(sample(1, 0))));
        assert!(!w.starved(now + EVERY / 2, || panic!("too soon")));
        assert!(!w.starved(now + 20 * EVERY, || None));
        // A look that came late counts for all of the time since the last one.
        assert!(!starves(
            &sample(1, 0),
            &sample(1, 30_000),
            Duration::from_secs(20)
        ));
        assert!(starves(
            &sample(1, 0),
            &sample(1, 40_000),
            Duration::from_secs(20)
        ));
        assert!(w.starved(now + 20 * EVERY, || Some(sample(1, 40_000))));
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
        assert!(w.heap_filled(&logs));
        logs.line("java.lang.OutOfMemoryError: Java heap space").unwrap();
        assert!(!w.heap_filled(&logs), "said already");
        up.end();
        assert!(!up.heap_filled(&logs));
        let bare = LogStore::create(&d.path().join("bare"), crate::logstore::ROTATE_AT).unwrap();
        bare.line("Exception: java.lang.OutOfMemoryError thrown from the UncaughtExceptionHandler in thread \"main\"")
            .unwrap();
        assert!(Watch::default().heap_filled(&bare), "too full to say more");
    }

    #[test]
    fn reads_what_the_kernel_says() {
        let d = tempfile::tempdir().unwrap();
        let f = Files {
            meminfo: d.path().join("meminfo"),
            vmstat: d.path().join("vmstat"),
            zoneinfo: d.path().join("zoneinfo"),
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
            &f.vmstat,
            "nr_free_pages 1\nworkingset_refault_file 2685520\noom_kill 0\n",
        )
        .unwrap();
        assert_eq!(
            f.sample(),
            Some(Sample {
                total: 1_007_772 << 10,
                available: 164 << 10,
                files: (40 + 40120 - 36920) / 4,
                refaults: 2_685_520,
            })
        );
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
    }
}
