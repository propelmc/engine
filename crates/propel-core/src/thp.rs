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
//! **When.** Before the guest touches the block: what a guest did on 4 KiB pages it has paid for. A
//! restore's pages all come through the handler of [`crate::uffd`], which collapses a block before it
//! hands it over. A boot has no such moment. Its kernel writes to all of its memory in the first second
//! (`init_on_free=1`), so [`BootMemory`] runs ahead of it, block after block, and what it couldn't get a
//! huge page for it tries again later. The guest never waits for either.
//!
//! **Where it can't.** Before Linux 6.1 there is no such advice, where a huge page isn't 2 MiB (aarch64
//! with pages of 16 KiB: 32 MiB) it isn't asked for, and KVM maps a huge page as one only if the guest's
//! memory begins on a 2 MiB boundary, which it does since Linux 6.7. The guest then runs on 4 KiB pages:
//! correct, and slow where KVM is nested. [`collapses`] and [`aligns`] are what `doctor` says about it.

use crate::uffd::{HUGE, MADV_COLLAPSE};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Blocks in a row that couldn't become huge pages, after which [`Huge::hopeless`].
pub(crate) const MAX_MISSES: u32 = 8;
/// The time all misses together may take.
const MISSES_MAX: Duration = Duration::from_millis(250);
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
    /// Misses since the last block that became one.
    pub(crate) missed: u32,
    /// What all misses so far took.
    lost: Duration,
}

impl Huge {
    /// For the process `pid`, or why there can be none: the kernel, its huge pages' size, the rights
    /// this process has over that one (`CAP_SYS_NICE`).
    pub fn of(pid: u32) -> Result<Huge, String> {
        pmd_is_2m()?;
        // SAFETY: pidfd_open takes a pid and flags, and returns an fd we then own.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) } as RawFd;
        if fd < 0 {
            return Err(format!("pidfd_open: {}", io::Error::last_os_error()));
        }
        let huge = Huge {
            pid,
            // SAFETY: a fresh fd from pidfd_open.
            pidfd: unsafe { OwnedFd::from_raw_fd(fd) },
            missed: 0,
            lost: Duration::ZERO,
        };
        // Advice about nothing: refused as it would be for a block.
        match huge.advise(&[]) {
            Ok(_) => Ok(huge),
            Err(e) => Err(format!("process_madvise(MADV_COLLAPSE): {e}")),
        }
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
    pub fn collapse(&mut self, at: u64) -> bool {
        let t = Instant::now();
        let range = libc::iovec {
            iov_base: at as *mut _,
            iov_len: HUGE as usize,
        };
        let done = self.advise(&[range]).is_ok_and(|n| n == HUGE);
        if done {
            self.missed = 0;
        } else {
            self.missed += 1;
            self.lost += t.elapsed();
        }
        done
    }

    /// Whether to leave it for now: where no huge page is free, each miss first has the kernel look for
    /// one.
    pub fn hopeless(&self) -> bool {
        self.missed >= MAX_MISSES || self.lost >= MISSES_MAX
    }

    /// What its misses so far took.
    pub fn lost(&self) -> Duration {
        self.lost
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
}

/// How often a booting Firecracker is asked whether it has mapped its guest's memory.
const MAPPED_POLL: Duration = Duration::from_millis(1);
/// Until the blocks that missed are tried again: at first, doubled each time, at most.
const RETRY: Duration = Duration::from_millis(100);
const RETRY_MAX: Duration = Duration::from_secs(10);
/// How long they are: as long as a cold boot may take ([`crate::durable::COLD_BOOT_READY`]). A guest
/// that is up has touched its memory.
const RETRY_FOR: Duration = crate::durable::COLD_BOOT_READY;

/// The thread that makes a booting guest's memory huge pages, ahead of the guest. All of it: what a
/// guest may use is reserved for it before it starts. Stopped and joined on drop.
#[derive(Debug)]
pub struct BootMemory {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl BootMemory {
    /// For the VM `id`, whose Firecracker `pid` is about to map `bytes` of guest memory.
    pub fn start(id: &str, pid: u32, bytes: u64) -> BootMemory {
        let stop = Arc::new(AtomicBool::new(false));
        let (id, stopped) = (id.to_owned(), stop.clone());
        let thread = std::thread::Builder::new()
            .name("boot-memory".into())
            .spawn(move || {
                let done = Huge::of(pid).and_then(|huge| {
                    let memory = await_memory(pid, bytes, &stopped)?;
                    run_ahead(&id, huge, blocks(&memory)?, &stopped);
                    Ok(())
                });
                if let Err(why) = done
                    && !stopped.load(Ordering::SeqCst)
                {
                    crate::logln!("{id}: the guest boots on whatever pages the kernel gives it: {why}");
                }
            })
            .ok();
        BootMemory { stop, thread }
    }
}

impl Drop for BootMemory {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            t.thread().unpark();
            let _ = t.join();
        }
    }
}

/// Where `pid` maps its guest's `bytes` of memory, once it does.
fn await_memory(pid: u32, bytes: u64, stop: &AtomicBool) -> Result<Vec<(u64, u64)>, String> {
    let maps = format!("/proc/{pid}/maps");
    loop {
        let now = std::fs::read_to_string(&maps).map_err(|e| format!("{maps}: {e}"))?;
        if let Some(m) = guest_memory(&now, bytes) {
            return Ok(m);
        }
        if stop.load(Ordering::SeqCst) {
            return Err("it was stopped".into());
        }
        std::thread::park_timeout(MAPPED_POLL);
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

/// Makes `left` huge pages, in rounds, until all are, the time is up or `stop`.
fn run_ahead(id: &str, mut huge: Huge, mut left: Vec<u64>, stop: &AtomicBool) {
    let (all, t) = (left.len(), Instant::now());
    let mut pause = RETRY;
    loop {
        left = round(&mut huge, left, stop);
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let first = pause == RETRY;
        if left.is_empty() {
            if !first {
                let s = t.elapsed().as_secs_f64();
                crate::logln!("{id}: all of the guest's memory is in 2 MiB pages after {s:.1} s");
            }
            return;
        }
        let over = t.elapsed() >= RETRY_FOR;
        if first || over {
            crate::logln!(
                "{id}: {} of the guest's {all} blocks of 2 MiB are on 4 KiB pages{}: the host has too little \
                 memory free in one piece",
                left.len(),
                if over { "" } else { " so far" },
            );
        }
        if over {
            return;
        }
        std::thread::park_timeout(pause);
        pause = (pause * 2).min(RETRY_MAX);
    }
}

/// Tries `blocks` in their order until it is [`Huge::hopeless`]; those that are no huge page yet: the
/// ones it didn't come to first, because the guest may not have either.
fn round(huge: &mut Huge, blocks: Vec<u64>, stop: &AtomicBool) -> Vec<u64> {
    (huge.missed, huge.lost) = (0, Duration::ZERO);
    let mut missed = Vec::new();
    let mut left = blocks.into_iter();
    while !stop.load(Ordering::SeqCst)
        && !huge.hopeless()
        && let Some(at) = left.next()
    {
        huge.touch(at);
        if !huge.collapse(at) {
            missed.push(at);
        }
    }
    left.chain(missed).collect()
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
    fn huge_pages_are_given_up_after_misses_in_a_row_or_too_long() {
        assert!(
            Huge::of(0).unwrap_err().contains("pidfd_open") || pmd_is_2m().is_err(),
            "no such process"
        );
        let huge = |missed, lost| Huge {
            pid: 0,
            // No process: every attempt is a miss.
            pidfd: std::fs::File::open("/dev/null").unwrap().into(),
            missed,
            lost,
        };
        assert!(!huge(MAX_MISSES - 1, Duration::ZERO).hopeless());
        assert!(huge(MAX_MISSES, Duration::ZERO).hopeless());
        assert!(
            huge(0, MISSES_MAX).hopeless(),
            "a hit in between brings no time back"
        );
        let mut h = huge(0, Duration::ZERO);
        assert!(!h.collapse(0) && h.missed == 1 && h.lost > Duration::ZERO);

        // A round ends there; the next one begins with what this one didn't come to.
        let on = AtomicBool::new(false);
        let blocks: Vec<u64> = (1..=10).map(|n| n * HUGE).collect();
        let left = round(&mut huge(5, MISSES_MAX), blocks.clone(), &on);
        let want: Vec<u64> = [9, 10, 1, 2, 3, 4, 5, 6, 7, 8].map(|n| n * HUGE).to_vec();
        assert_eq!(left, want);
        let stopped = AtomicBool::new(true);
        assert_eq!(
            round(&mut huge(0, Duration::ZERO), blocks.clone(), &stopped),
            blocks
        );
    }

    /// Untouched memory and memory in use become huge pages from outside, with nothing changed in them.
    #[test]
    fn a_booting_guests_memory_becomes_huge_pages_with_its_contents() {
        let mut huge = match Huge::of(std::process::id()) {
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
        huge.touch(base);
        huge.touch(base + 2 * HUGE);
        assert_eq!((mem[0], mem[4095], mem[2 * HUGE as usize]), (0xAB, 0xCD, 0));

        let all = blocks(&[(base, base + 8 * HUGE)]).unwrap();
        let left = round(&mut huge, all, &AtomicBool::new(false));
        assert!(left.is_empty(), "{left:x?}");
        assert_eq!(crate::testkit::huge_bytes(base), 8 * HUGE);
        assert_eq!(mem[HUGE as usize + 5 * 4096], 0xEF);
        let set = mem.iter().filter(|b| **b != 0).count();
        assert_eq!((mem[0], mem[4095], set), (0xAB, 0xCD, 3));
    }

    #[test]
    fn the_thread_ends_with_its_vm_or_when_told_to() {
        // Its memory is never mapped: only the drop ends the wait.
        let mut child = std::process::Command::new("sleep").arg("60").spawn().unwrap();
        let t = Instant::now();
        let waiting = BootMemory::start("test", child.id(), 1 << 40);
        std::thread::sleep(Duration::from_millis(20));
        drop(waiting);
        child.kill().unwrap();
        child.wait().unwrap();
        // The process is gone.
        let mut gone = BootMemory::start("test", child.id(), 1 << 30);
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
