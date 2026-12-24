//! How a guest's memory gets its 2 MiB pages from the kernel (Linux), whatever starts the guest:
//! [`Huge`] turns one block of Firecracker's memory into one huge page, contents and all, with
//! `process_madvise(MADV_COLLAPSE)` through its pidfd.
//!
//! **Why.** Where KVM itself is nested, each first touch of a page is a second-level page-table write
//! that the outer hypervisor may trap (0.02–1 ms each, measured on one such host). A guest of 2 GiB on
//! 4 KiB pages needs 512 times as many of them, and what it does in a second takes it minutes.
//!
//! **Why not leave it to the kernel.** `transparent_hugepage/enabled` is `madvise` on many hosts, and
//! Firecracker gives no such advice. With `always` a page fault takes a huge page only if one is free
//! at that moment; with the host's file cache full there is none, although most memory is free to be
//! had. The collapse asks no setting, and has the kernel make room: it moves and drops pages until 2 MiB
//! are free in one piece.
//!
//! **When.** Before the guest touches the block: what a guest did on 4 KiB pages it has paid for, and
//! pays again when they are taken from it for a huge one (0.2 s for a block, with all vCPUs waiting). A
//! restore's blocks all come through the handler of [`crate::uffd`], which collapses each before it
//! hands it over ([`Handover`]). A boot has no such moment: Firecracker maps the memory and runs the
//! guest in one step, and the guest's kernel writes to all of it in the first second (`init_on_free=1`).
//! So Firecracker is held there until it is done ([`Pages::of_boot`]): 0.1–0.3 s for 2 GiB, most of
//! which the guest then saves, and at most what small pages would cost it at the least ([`hold_max`]).
//!
//! **What misses is tried again** ([`Pages`]), while the guest runs. On a host whose free memory is in
//! small pieces the kernel says no to most blocks at first, a hundred in a row, each in well under a
//! millisecond, and yes to the same ones a moment later, once the attempts between have moved enough
//! out of the way: 2 GiB took 2–4 s there. Giving up after a few misses left a guest on small pages for
//! good.
//!
//! **Where it can't.** Before Linux 6.1 there is no such advice, where a huge page isn't 2 MiB (aarch64
//! with pages of 16 KiB: 32 MiB) it isn't asked for, and KVM maps a huge page as one only if the guest's
//! memory begins on a 2 MiB boundary, which it does since Linux 6.7. The guest then runs on 4 KiB pages:
//! correct, and slow where KVM is nested. [`collapses`] and [`aligns`] are what `doctor` says about it.

use crate::uffd::{HUGE, MADV_COLLAPSE};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// What a huge page is here, in bytes. A kernel without them has no such file.
const PMD_SIZE: &str = "/sys/kernel/mm/transparent_hugepage/hpage_pmd_size";

/// Why there are no 2 MiB pages here, if so.
fn pmd_is_2m() -> Result<(), String> {
    let size = std::fs::read_to_string(PMD_SIZE).map_err(|e| format!("{PMD_SIZE}: {e}"))?;
    if size.trim() != HUGE.to_string() {
        return Err(format!("a huge page is {} bytes here", size.trim()));
    }
    Ok(())
}

/// Makes 2 MiB blocks of another process's memory huge pages.
#[derive(Debug)]
pub struct Huge {
    pid: u32,
    pidfd: OwnedFd,
}

impl Huge {
    /// For the process `pid`, or why there can be none: the kernel, its huge pages' size, the rights
    /// this process has over that one (`CAP_SYS_NICE`).
    pub fn of(pid: u32) -> Result<Huge, String> {
        pmd_is_2m()?;
        if collapses() == Some(false) {
            return Err("the kernel makes none on request (Linux does since 6.1)".into());
        }
        let huge = Huge::open(pid)?;
        // Advice about nothing: refused as it would be for a block.
        match huge.advise(&[]) {
            Ok(_) => Ok(huge),
            Err(e) => Err(format!("process_madvise(MADV_COLLAPSE): {e}")),
        }
    }

    fn open(pid: u32) -> Result<Huge, String> {
        // SAFETY: pidfd_open takes a pid and flags, and returns an fd we then own.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) } as RawFd;
        if fd < 0 {
            return Err(format!("pidfd_open: {}", io::Error::last_os_error()));
        }
        // SAFETY: a fresh fd from pidfd_open.
        let pidfd = unsafe { OwnedFd::from_raw_fd(fd) };
        Ok(Huge { pid, pidfd })
    }

    /// `MADV_COLLAPSE` of `ranges`; how many bytes of them it was done for.
    fn advise(&self, ranges: &[libc::iovec]) -> io::Result<u64> {
        // SAFETY: the advice moves pages of the other process, whose contents stay the same.
        let n = unsafe {
            libc::syscall(
                libc::SYS_process_madvise,
                self.pidfd.as_raw_fd(),
                ranges.as_ptr(),
                ranges.len(),
                MADV_COLLAPSE,
                0u32,
            )
        };
        u64::try_from(n).map_err(|_| io::Error::last_os_error())
    }

    /// Makes the [`HUGE`] bytes at `at` one huge page. In memory registered with userfaultfd every page
    /// of them must be there: the kernel takes no hole, nor its shared zero page, for zeros. Elsewhere
    /// one is enough ([`Huge::touch`]). `false`: they stay on small pages, for want of a free huge one
    /// or because one of theirs is in use elsewhere just now.
    pub fn collapse(&self, at: u64) -> bool {
        let range = libc::iovec {
            iov_base: at as *mut _,
            iov_len: HUGE as usize,
        };
        self.advise(&[range]).is_ok_and(|n| n == HUGE)
    }

    /// Has the kernel put a page at `at` if there is none yet; what is there stays as it is. The write
    /// asked for makes the page present and writable, and then finds nothing to read at address 0.
    fn touch(&self, at: u64) {
        let one = |at: u64| libc::iovec {
            iov_base: at as *mut _,
            iov_len: 1,
        };
        // SAFETY: it reads from an address where nothing is mapped, so it writes nothing.
        unsafe { libc::process_vm_writev(self.pid as libc::pid_t, &one(0), 1, &one(at), 1, 0) };
    }

    fn signal(&self, signal: libc::c_int) {
        let info = std::ptr::null::<libc::siginfo_t>();
        // SAFETY: a signal to the process of our own pidfd.
        unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.pidfd.as_raw_fd(),
                signal,
                info,
                0,
            )
        };
    }

    /// Has the process stand still until what this returns is dropped.
    fn hold(&self) -> Held<'_> {
        self.signal(libc::SIGSTOP);
        Held(self)
    }
}

struct Held<'a>(&'a Huge);

impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.0.signal(libc::SIGCONT);
    }
}

/// How long the attempts that fail may keep a guest waiting for the blocks it is handed, all together.
const MISSES_MAX: Duration = Duration::from_millis(250);

/// Huge pages for a guest that is handed its memory block by block, and waits for each.
#[derive(Debug)]
pub struct Handover {
    huge: Huge,
    /// What all misses so far took.
    lost: Duration,
    later: Pages,
}

impl Handover {
    /// For the process `pid`, or why there can be none. `became` is told of each block that
    /// [`Handover::later`] was right about. The log calls the guest `who`.
    pub fn of(who: &str, pid: u32, became: impl Fn() + Send + 'static) -> Result<Handover, String> {
        let (huge, again) = (Huge::of(pid)?, Huge::of(pid)?);
        let who = who.to_owned();
        Ok(Handover {
            huge,
            lost: Duration::ZERO,
            later: Pages::start(move |more| {
                keep_at_it(
                    &who,
                    &|at| again.collapse(at),
                    Vec::new(),
                    &more,
                    &became,
                    RETRY_FOR,
                );
            }),
        })
    }

    /// Makes the block at `at` a huge page now, unless the guest waited too long for others already.
    pub fn collapse(&mut self, at: u64) -> bool {
        if self.lost >= MISSES_MAX {
            return false;
        }
        let t = Instant::now();
        let done = self.huge.collapse(at);
        if !done {
            self.lost += t.elapsed();
        }
        done
    }

    /// Leaves the block at `at`, all of whose pages are there, to be made one while the guest runs.
    pub fn later(&self, at: u64) {
        self.later.add(at);
    }
}

/// How often a booting Firecracker is asked whether it has mapped its guest's memory.
const MAPPED_POLL: Duration = Duration::from_millis(1);
/// It is then held for at most this for each block, a third of the least that 512 small pages take a
/// guest where they are slow, and let go sooner once no block became a huge page for [`HOLD_STUCK`].
const HOLD_BLOCK: Duration = Duration::from_millis(4);
const HOLD_STUCK: Duration = Duration::from_secs(1);

/// How long a Firecracker that boots a guest of `bytes` may be held: its API answers that much later.
pub fn hold_max(bytes: u64) -> Duration {
    HOLD_BLOCK * u32::try_from(bytes / HUGE).unwrap_or(u32::MAX)
}

/// The pause after a round in which no block became a huge page: at first, doubled each time, at most.
const RETRY: Duration = Duration::from_millis(10);
const RETRY_MAX: Duration = Duration::from_secs(10);
/// How long they are tried: as long as a cold boot may take ([`crate::durable::COLD_BOOT_READY`]).
const RETRY_FOR: Duration = crate::durable::COLD_BOOT_READY;

/// The thread that makes blocks of a running guest's memory huge pages: each it is given, until it is
/// one. The guest never waits for it. Stopped and joined on drop.
#[derive(Debug)]
pub struct Pages {
    more: Option<Sender<u64>>,
    thread: Option<JoinHandle<()>>,
}

impl Pages {
    fn start(run: impl FnOnce(Receiver<u64>) + Send + 'static) -> Pages {
        let (more, blocks) = channel();
        Pages {
            more: Some(more),
            thread: std::thread::Builder::new()
                .name("huge-pages".into())
                .spawn(move || run(blocks))
                .ok(),
        }
    }

    /// All the memory of the VM `id`, whose Firecracker `pid` is about to map `bytes` of it and boot:
    /// what a guest may use is reserved for it before it starts. Firecracker is held until all of it is
    /// in huge pages, or no more of it for now, or [`hold_max`].
    pub fn of_boot(id: &str, pid: u32, bytes: u64) -> Pages {
        let id = id.to_owned();
        Pages::start(move |more| {
            let ready = Huge::of(pid).and_then(|huge| {
                let all = blocks(&await_memory(pid, bytes, &more)?)?;
                let left = while_held(&id, &huge, all, &more, hold_max(bytes)).ok_or("it was stopped")?;
                Ok((huge, left))
            });
            match ready {
                Ok((huge, left)) => keep_at_it(&id, &|at| huge.collapse(at), left, &more, &|| (), RETRY_FOR),
                Err(_) if more.try_recv() == Err(TryRecvError::Disconnected) => {}
                Err(why) => {
                    crate::logln!("{id}: the guest boots on whatever pages the kernel gives it: {why}")
                }
            }
        })
    }

    fn add(&self, at: u64) {
        if let Some(m) = &self.more {
            let _ = m.send(at);
        }
    }
}

impl Drop for Pages {
    fn drop(&mut self) {
        self.more.take();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Has the process of `huge` stand still while its `blocks` become huge pages: until all are, or none
/// did for [`HOLD_STUCK`], or for `max`. The ones left; `None`: `more` was closed. The log calls the
/// guest `id`.
fn while_held(
    id: &str,
    huge: &Huge,
    blocks: Vec<u64>,
    more: &Receiver<u64>,
    max: Duration,
) -> Option<Vec<u64>> {
    let held = huge.hold();
    let t = Instant::now();
    let (until, mut gained, mut left) = (t + max, t, blocks);
    left.iter().for_each(|&at| huge.touch(at));
    while !left.is_empty() && Instant::now() < until && gained.elapsed() < HOLD_STUCK {
        let tried = left.len();
        left = round(&|at| huge.collapse(at), left, more, &|| (), Some(until))?;
        if left.len() < tried {
            gained = Instant::now();
        } else {
            std::thread::sleep(RETRY);
        }
    }
    drop(held);
    if t.elapsed() >= HOLD_STUCK {
        crate::logln!(
            "{id}: the guest was held for {:.1} s: the host had to make room for its memory in 2 MiB pages, \
             {} blocks of which are still to come",
            t.elapsed().as_secs_f64(),
            left.len()
        );
    }
    Some(left)
}

/// Tries to `collapse` each of `blocks` once, until `until`, and calls `became` for those that are huge
/// pages now. The ones left, with what came through `more`; `None`: that was closed.
fn round(
    collapse: &dyn Fn(u64) -> bool,
    blocks: Vec<u64>,
    more: &Receiver<u64>,
    became: &dyn Fn(),
    until: Option<Instant>,
) -> Option<Vec<u64>> {
    let mut left = Vec::new();
    for at in blocks {
        match more.try_recv() {
            Ok(new) => left.push(new),
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => return None,
        }
        if until.is_none_or(|t| Instant::now() < t) && collapse(at) {
            became();
        } else {
            left.push(at);
        }
    }
    Some(left)
}

/// Tries to `collapse` the blocks in `left`, and those that come through `more`, round after round, and
/// calls `became` for each that is a huge page then. None is tried any more `within` after the last one
/// came. Ends when `more` is closed. The log calls the guest `who`.
fn keep_at_it(
    who: &str,
    collapse: &dyn Fn(u64) -> bool,
    mut left: Vec<u64>,
    more: &Receiver<u64>,
    became: &dyn Fn(),
    within: Duration,
) {
    let (mut since, mut pause, mut said) = (Instant::now(), RETRY, false);
    loop {
        let tried = left.len();
        match round(collapse, left, more, became, None) {
            Some(l) => left = l,
            None => return,
        }
        let next = if left.is_empty() {
            if std::mem::take(&mut said) {
                crate::logln!("{who}: all of the guest's memory is in 2 MiB pages now");
            }
            more.recv().map_err(|_| RecvTimeoutError::Disconnected)
        } else if since.elapsed() >= within {
            crate::logln!(
                "{who}: {} blocks of 2 MiB of the guest's memory stay on 4 KiB pages: the host has too little \
                 memory free in one piece",
                left.len()
            );
            (left, said) = (Vec::new(), false);
            continue;
        } else if left.len() < tried {
            pause = RETRY;
            continue;
        } else {
            if pause > Duration::from_secs(1) && !std::mem::replace(&mut said, true) {
                crate::logln!(
                    "{who}: {} blocks of 2 MiB of the guest's memory are on 4 KiB pages so far: the host has too \
                     little memory free in one piece",
                    left.len()
                );
            }
            let next = more.recv_timeout(pause);
            pause = (pause * 2).min(RETRY_MAX);
            next
        };
        match next {
            Ok(new) => {
                left.push(new);
                (since, pause) = (Instant::now(), RETRY);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Where `pid` maps its guest's `bytes` of memory, once it does.
fn await_memory(pid: u32, bytes: u64, more: &Receiver<u64>) -> Result<Vec<(u64, u64)>, String> {
    let maps = format!("/proc/{pid}/maps");
    loop {
        let now = std::fs::read_to_string(&maps).map_err(|e| format!("{maps}: {e}"))?;
        if let Some(m) = guest_memory(&now, bytes) {
            return Ok(m);
        }
        if more.recv_timeout(MAPPED_POLL) == Err(RecvTimeoutError::Disconnected) {
            return Err("it was stopped".into());
        }
    }
}

/// The mappings (start and end) that hold a guest's `bytes` of memory, of a process's `maps`: its
/// largest anonymous, private, writable ones. `None` while they don't add up to that.
fn guest_memory(maps: &str, bytes: u64) -> Option<Vec<(u64, u64)>> {
    let mut found: Vec<(u64, u64)> = maps
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            // Address, permissions, offset, device, inode, and no path.
            let [range, "rw-p", _, _, "0"] = f[..] else {
                return None;
            };
            let (a, b) = range.split_once('-')?;
            Some((u64::from_str_radix(a, 16).ok()?, u64::from_str_radix(b, 16).ok()?))
        })
        .collect();
    found.sort_by_key(|(a, b)| std::cmp::Reverse(b - a));
    let mut sum = 0;
    let n = found.iter().position(|(a, b)| {
        sum += b - a;
        sum >= bytes
    })?;
    found.truncate(n + 1);
    Some(found)
}

/// The whole 2 MiB blocks of a guest's `memory`, or why a huge page there is none for KVM.
fn blocks(memory: &[(u64, u64)]) -> Result<Vec<u64>, String> {
    if let Some((a, _)) = memory.iter().find(|(a, _)| !a.is_multiple_of(HUGE)) {
        return Err(format!(
            "its memory, at {a:#x}, begins on no 2 MiB boundary (it does since Linux 6.7)"
        ));
    }
    Ok(memory
        .iter()
        .flat_map(|&(a, b)| (a..b / HUGE * HUGE).step_by(HUGE as usize))
        .collect())
}

/// Memory of this process's own, to try the kernel with.
struct Mapping {
    at: *mut libc::c_void,
    len: usize,
}

impl Mapping {
    fn new(len: usize) -> Option<Mapping> {
        // SAFETY: a new anonymous mapping.
        let at = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        (at != libc::MAP_FAILED).then_some(Mapping { at, len })
    }

    /// Its first 2 MiB boundary.
    fn boundary(&self) -> u64 {
        (self.at as u64).next_multiple_of(HUGE)
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: unmapping our own mapping.
        unsafe { libc::munmap(self.at, self.len) };
    }
}

/// Whether this kernel makes 2 MiB pages of memory when asked to (Linux 6.1); `None`: can't tell.
pub fn collapses() -> Option<bool> {
    if pmd_is_2m().is_err() {
        return Some(false);
    }
    let m = Mapping::new(2 * HUGE as usize)?;
    let at = m.boundary() as *mut u8;
    // SAFETY: a write and an advice to our own mapping.
    let rc = unsafe {
        at.write_volatile(1);
        libc::madvise(at.cast(), HUGE as usize, MADV_COLLAPSE)
    };
    // Any other error is about this one attempt: no memory free in one piece, a page in use.
    Some(rc == 0 || io::Error::last_os_error().raw_os_error() != Some(libc::EINVAL))
}

/// Whether this kernel puts large mappings, as Firecracker's guest memory is one, on a 2 MiB boundary
/// (Linux 6.7); `None`: can't tell.
pub fn aligns() -> Option<bool> {
    const LEN: usize = 64 << 20;
    // Two with a page between them: chance puts one there, not both.
    let (a, _page, b) = (Mapping::new(LEN)?, Mapping::new(4096)?, Mapping::new(LEN)?);
    Some([a, b].iter().all(|m| (m.at as u64).is_multiple_of(HUGE)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FC_MAPS: &str = "\
559e8a200000-559e8a5d1000 r-xp 00000000 08:01 1835 /opt/propel/bin/firecracker
559e8bd43000-559e8bd85000 rw-p 00000000 00:00 0 [heap]
7f2a00000000-7f2ac0000000 rw-p 00000000 00:00 0
7f2ac1000000-7f2ac1800000 rw-p 00000000 00:00 0
7f2ac1900000-7f2ac1901000 ---p 00000000 00:00 0
7f2ac1901000-7f2ac1b03000 rw-p 00000000 00:00 0
7f2ac1c00000-7f2ac9c00000 rw-s 00000000 00:0e 1044 anon_inode:kvm-vcpu:0
7ffd1c2f0000-7ffd1c311000 rw-p 00000000 00:00 0 [stack]
";

    #[test]
    fn a_guests_memory_is_the_largest_mappings_that_add_up_to_it() {
        const MIB: u64 = 1 << 20;
        let low = (0x7f2a_0000_0000, 0x7f2a_c000_0000);
        let high = (0x7f2a_c100_0000, 0x7f2a_c180_0000);
        assert_eq!(guest_memory(FC_MAPS, 3072 * MIB), Some(vec![low]));
        // Above the 32-bit gap: a second one, which a thread's stack doesn't stand in for.
        assert_eq!(guest_memory(FC_MAPS, 3080 * MIB), Some(vec![low, high]));
        assert_eq!(guest_memory(FC_MAPS, 4096 * MIB), None, "not mapped yet");
        assert_eq!(guest_memory("", 1), None);
    }

    #[test]
    fn only_whole_blocks_on_a_boundary_count() {
        let two = blocks(&[(HUGE, 3 * HUGE), (8 * HUGE, 9 * HUGE + 4096)]).unwrap();
        assert_eq!(two, [HUGE, 2 * HUGE, 8 * HUGE]);
        let e = blocks(&[(HUGE, 2 * HUGE), (4096, HUGE)]).unwrap_err();
        assert!(e.contains("0x1000") && e.contains("Linux 6.7"), "{e}");
    }

    #[test]
    fn a_guest_waits_only_so_long_for_misses() {
        assert!(
            Huge::of(0).unwrap_err().contains("pidfd_open") || pmd_is_2m().is_err(),
            "no such process"
        );
        // Its pidfd is of no process, so nothing becomes a huge page.
        let pidfd = std::fs::File::open("/dev/null").unwrap().into();
        let (tell, later) = channel();
        let mut h = Handover {
            huge: Huge { pid: 0, pidfd },
            lost: Duration::ZERO,
            later: Pages::start(move |more| more.iter().for_each(|at| tell.send(at).unwrap())),
        };
        assert!(!h.collapse(0) && h.lost > Duration::ZERO);
        h.lost = MISSES_MAX;
        assert!(!h.collapse(0) && h.lost == MISSES_MAX, "not tried any more");
        h.later(HUGE);
        assert_eq!(later.recv(), Ok(HUGE));
    }

    /// A thread that keeps at `blocks`, of which `collapse` makes huge pages, and what it says of each.
    fn keeping(
        blocks: Vec<u64>,
        collapse: impl Fn(u64) -> bool + Send + 'static,
        within: Duration,
    ) -> (Pages, Receiver<()>) {
        let (tell, became) = channel();
        let pages = Pages::start(move |more| {
            let tell = || tell.send(()).unwrap();
            keep_at_it("test", &collapse, blocks, &more, &tell, within);
        });
        (pages, became)
    }

    #[test]
    fn what_misses_is_tried_until_it_is_a_huge_page() {
        // The kernel says no a few times, and to one block for longer than to the others.
        let tries = std::sync::atomic::AtomicU64::new(0);
        let collapse = move |at| tries.fetch_add(1, std::sync::atomic::Ordering::Relaxed) > at / HUGE;
        let (p, became) = keeping(vec![HUGE, 9 * HUGE, 2 * HUGE], collapse, RETRY_FOR);
        p.add(3 * HUGE);
        for n in 0..4 {
            let r = became.recv_timeout(Duration::from_secs(60));
            r.unwrap_or_else(|e| panic!("block {n}: {e}"));
        }
        // Nothing is left to do, until there is more.
        p.add(4 * HUGE);
        assert_eq!(became.recv_timeout(Duration::from_secs(60)), Ok(()));
        drop(p);
        assert_eq!(became.recv(), Err(std::sync::mpsc::RecvError));
    }

    #[test]
    fn a_thread_in_the_middle_of_it_stops_when_dropped() {
        let (p, became) = keeping((1..1000).map(|n| n * HUGE).collect(), |_| false, RETRY_FOR);
        std::thread::sleep(5 * RETRY);
        let t = Instant::now();
        drop(p);
        assert_eq!(became.recv(), Err(std::sync::mpsc::RecvError), "none was done");
        assert!(t.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn what_misses_for_too_long_is_left_alone() {
        let (tell, tried) = channel();
        let collapse = move |at| tell.send(at).is_err();
        let (p, _became) = keeping(vec![HUGE], collapse, Duration::from_millis(1500));
        // The pauses double: 10 ms to 1.28 s, after which its time is over.
        let quiet = Duration::from_millis(2500);
        let n = std::iter::from_fn(|| tried.recv_timeout(quiet).ok()).count();
        assert!((2..=10).contains(&n), "{n} tries");
        p.add(2 * HUGE);
        assert_eq!(
            tried.recv_timeout(quiet),
            Ok(2 * HUGE),
            "one that comes later has its own"
        );
    }

    /// Untouched memory and memory in use become huge pages from outside, with nothing changed in them.
    #[test]
    fn a_booting_guests_memory_becomes_huge_pages_with_its_contents() {
        let huge = match Huge::of(std::process::id()) {
            Ok(h) => h,
            Err(why) => return crate::logln!("skipped: {why}"),
        };
        let m = Mapping::new(9 * HUGE as usize).unwrap();
        let base = m.boundary();
        // SAFETY: 8 blocks from the first boundary on are within the mapping.
        let mem = unsafe { std::slice::from_raw_parts_mut(base as *mut u8, 8 * HUGE as usize) };
        // Block 0 has data in its first page, block 1 in another; the rest was never touched.
        mem[0] = 0xAB;
        mem[4095] = 0xCD;
        mem[HUGE as usize + 5 * 4096] = 0xEF;
        let mut all = blocks(&[(base, base + 8 * HUGE)]).unwrap();
        all.iter().for_each(|&at| huge.touch(at));
        assert_eq!((mem[0], mem[4095], mem[2 * HUGE as usize]), (0xAB, 0xCD, 0));

        // The last one comes later.
        let last = all.pop().unwrap();
        let (p, became) = keeping(all, move |at| huge.collapse(at), RETRY_FOR);
        p.add(last);
        for n in 0..8 {
            became
                .recv_timeout(Duration::from_secs(60))
                .unwrap_or_else(|e| panic!("block {n}: {e}"));
        }
        assert_eq!(crate::testkit::huge_bytes(base), 8 * HUGE);
        assert_eq!(mem[HUGE as usize + 5 * 4096], 0xEF);
        let set = mem.iter().filter(|b| **b != 0).count();
        assert_eq!((mem[0], mem[4095], set), (0xAB, 0xCD, 3));
    }

    #[test]
    fn a_process_is_held_until_there_is_no_more_to_gain() {
        let mut child = std::process::Command::new("sleep").arg("60").spawn().unwrap();
        let pid = child.id();
        let becomes = move |stopped: bool| {
            let t = Instant::now();
            // `pid (name) state …`
            while std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .unwrap()
                .contains(") T ")
                != stopped
            {
                assert!(t.elapsed() < Duration::from_secs(10), "stopped: {}", !stopped);
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        // It has nothing mapped where these are, so neither becomes a huge page.
        let missing = vec![HUGE, 2 * HUGE];
        let hold = |more: Receiver<u64>, max: Duration| {
            let blocks = missing.clone();
            std::thread::spawn(move || {
                let huge = Huge::open(pid).unwrap();
                let t = Instant::now();
                (while_held("test", &huge, blocks, &more, max), t.elapsed())
            })
        };

        let (_more, blocks) = channel();
        let held = hold(blocks, hold_max(1 << 40));
        becomes(true);
        let (left, took) = held.join().unwrap();
        assert_eq!(left, Some(missing.clone()));
        assert!(took >= HOLD_STUCK && took < Duration::from_secs(30), "{took:?}");
        becomes(false);

        // Not for longer than it may be.
        let (_more, blocks) = channel();
        let (left, took) = hold(blocks, 3 * RETRY).join().unwrap();
        assert!(left == Some(missing.clone()) && took >= 3 * RETRY, "{took:?}");
        becomes(false);

        // Its VM is on its way out.
        let (more, blocks) = channel();
        let held = hold(blocks, hold_max(1 << 40));
        becomes(true);
        drop(more);
        assert_eq!(held.join().unwrap().0, None);
        becomes(false);
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn a_guests_memory_is_found_once_it_is_mapped() {
        const LEN: usize = 4 << 30;
        let m = Mapping::new(LEN).unwrap();
        let (at, end) = (m.at as u64, m.at as u64 + LEN as u64);
        let (_more, blocks) = channel();
        let found = await_memory(std::process::id(), LEN as u64, &blocks).unwrap();
        // The kernel may have made it one with a neighbour.
        assert!(found.iter().any(|&(a, b)| a <= at && end <= b), "{found:x?}");
        assert_eq!(hold_max(LEN as u64), Duration::from_millis(4 * 2048));
    }

    #[test]
    fn the_thread_ends_with_its_vm_or_when_told_to() {
        // Its memory is never mapped: only the drop ends the wait.
        let mut child = std::process::Command::new("sleep").arg("60").spawn().unwrap();
        let t = Instant::now();
        let waiting = Pages::of_boot("test", child.id(), 1 << 40);
        std::thread::sleep(Duration::from_millis(20));
        drop(waiting);
        child.kill().unwrap();
        child.wait().unwrap();
        // The process is gone.
        let mut gone = Pages::of_boot("test", child.id(), 1 << 30);
        gone.thread.take().unwrap().join().unwrap();
        assert!(t.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn what_the_kernel_can_do_is_the_same_each_time() {
        assert_eq!((collapses(), aligns()), (collapses(), aligns()));
        assert!(collapses().is_some() && aligns().is_some());
        if Huge::of(std::process::id()).is_ok() {
            assert_eq!(collapses(), Some(true));
        }
    }
}
