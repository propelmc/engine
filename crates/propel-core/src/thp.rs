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
//! which the guest then saves, and at most [`hold_max`].
//!
//! **What misses is tried again** ([`Pages`]), while the guest runs. On a host whose free memory is in
//! small pieces the kernel says no to most blocks at first, a hundred in a row, each in well under a
//! millisecond, and yes to the same ones a moment later, once the attempts between have moved enough
//! out of the way: 2 GiB took 2–4 s there. Giving up after a few misses left a guest on small pages for
//! good. The guest may wait for each such attempt, so they take a fifth of the time at most ([`REST`]),
//! and end before its memory is written down.
//!
//! **Where it can't.** Before Linux 6.1 there is no such advice, where a huge page isn't 2 MiB (aarch64
//! with pages of 16 KiB: 32 MiB) it isn't asked for, and KVM maps a huge page as one only if the guest's
//! memory begins on a 2 MiB boundary, which it does since Linux 6.7. The guest then runs on 4 KiB pages:
//! correct, and slow where KVM is nested. [`collapses`], [`aligns`] and [`size`] are what `doctor` says
//! about it.

use crate::uffd::{HUGE, MADV_COLLAPSE};
use std::collections::VecDeque;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// What a huge page is here, in bytes. A kernel without them has no such file.
const PMD_SIZE: &str = "/sys/kernel/mm/transparent_hugepage/hpage_pmd_size";

/// What a huge page is here, in bytes; `None`: the kernel has none, or doesn't say.
pub fn size() -> Option<u64> {
    std::fs::read_to_string(PMD_SIZE).ok()?.trim().parse().ok()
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
        if let Some(size) = size().filter(|&s| s != HUGE) {
            return Err(format!("a huge page is {size} bytes here"));
        }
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

/// What the attempts that fail may take for the blocks a guest is handed, all together and on all the
/// threads that hand them to it: it waits for each, or for the one after it.
const MISSES_MAX: Duration = Duration::from_millis(250);

/// Huge pages for a guest that is handed its memory block by block, and waits for each.
#[derive(Debug)]
pub struct Handover {
    huge: Arc<Huge>,
    /// What all misses so far took, in microseconds.
    lost: AtomicU64,
    later: Pages,
}

impl Handover {
    /// For the process `pid`, or why there can be none. `became` is told of each block that
    /// [`Handover::later`] was right about. No block is tried any more once `over` is set. The log calls
    /// the guest `who`.
    pub fn of(
        who: &str,
        pid: u32,
        over: Arc<AtomicBool>,
        became: impl Fn() + Send + 'static,
    ) -> Result<Handover, String> {
        let huge = Arc::new(Huge::of(pid)?);
        let (who, again) = (who.to_owned(), huge.clone());
        Ok(Handover {
            huge,
            lost: AtomicU64::new(0),
            later: Pages::start(over, move |orders| {
                keep_at_it(
                    &who,
                    &|at| again.collapse(at),
                    Vec::new(),
                    &orders,
                    &became,
                    RETRY_FOR,
                );
            }),
        })
    }

    /// Makes the block at `at` a huge page now, unless too much time went into others already.
    pub fn collapse(&self, at: u64) -> bool {
        let max = MISSES_MAX.as_micros() as u64;
        if self.lost.load(Ordering::Relaxed) >= max || self.later.over.load(Ordering::Relaxed) {
            return false;
        }
        let t = Instant::now();
        let done = self.huge.collapse(at);
        if !done {
            self.lost
                .fetch_add(crate::uffd::micros(t.elapsed()).max(1), Ordering::Relaxed);
        }
        done
    }

    /// Leaves the block at `at`, all of whose pages are there, to be made one while the guest runs.
    pub fn later(&self, at: u64) {
        self.later.add(at);
    }
}

/// How often a booting Firecracker is asked whether it has mapped its guest's memory, and for how long:
/// it does so before anything else.
const MAPPED_POLL: Duration = Duration::from_millis(1);
const MAPPED_WITHIN: Duration = crate::vmm::API_TIMEOUT;
/// It is then held for at most this for each block: where small pages are slow
/// ([`crate::backing::small_pages_slow`]), a third of the least that 512 of them take a guest; elsewhere
/// they cost it next to nothing.
const HOLD_BLOCK_SLOW: Duration = Duration::from_millis(4);
const HOLD_BLOCK: Duration = Duration::from_millis(1);
/// And let go once no block became a huge page for this long.
const HOLD_STUCK: Duration = Duration::from_secs(1);

/// How long a Firecracker that boots a guest of `bytes` may be held, where small pages are slow or not:
/// its API answers that much later.
pub fn hold_max(bytes: u64, slow: bool) -> Duration {
    let block = if slow { HOLD_BLOCK_SLOW } else { HOLD_BLOCK };
    block * u32::try_from(bytes / HUGE).unwrap_or(u32::MAX)
}

/// The pause after a round in which no block became a huge page: at first, doubled each time, at most.
const RETRY: Duration = Duration::from_millis(10);
const RETRY_MAX: Duration = Duration::from_secs(10);
/// After each attempt the guest is left alone for this many times as long as it took.
const REST: u32 = 4;
/// How long a block is tried: as long as a cold boot may take ([`crate::durable::COLD_BOOT_READY`]).
const RETRY_FOR: Duration = crate::durable::COLD_BOOT_READY;

/// The thread that makes blocks of a running guest's memory huge pages: each it is given, until it is
/// one. Stopped and joined on drop.
#[derive(Debug)]
pub struct Pages {
    more: Option<Sender<u64>>,
    over: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Pages {
    fn start(over: Arc<AtomicBool>, run: impl FnOnce(Orders) + Send + 'static) -> Pages {
        let (more, blocks) = channel();
        let orders = Orders {
            more: blocks,
            over: over.clone(),
        };
        Pages {
            more: Some(more),
            over,
            thread: std::thread::Builder::new()
                .name("huge-pages".into())
                .spawn(move || run(orders))
                .ok(),
        }
    }

    /// All the memory of the VM `id`, whose Firecracker `pid` is about to map `bytes` of it and boot:
    /// what a guest may use is reserved for it before it starts. Firecracker is held until all of it is
    /// in huge pages, or no more of it for now, or for `max`.
    pub fn of_boot(id: &str, pid: u32, bytes: u64, max: Duration) -> Pages {
        // Asked here: the guest is about to boot.
        let huge = Huge::of(pid);
        let id = id.to_owned();
        Pages::start(Arc::default(), move |orders| {
            let ready = huge.and_then(|huge| {
                let all = blocks(&await_memory(pid, bytes, &orders, MAPPED_WITHIN)?)?;
                let left = while_held(&id, &huge, all, &orders, max).ok_or("it was stopped")?;
                Ok((huge, left))
            });
            match ready {
                Ok((huge, left)) => {
                    keep_at_it(&id, &|at| huge.collapse(at), left, &orders, &|| (), RETRY_FOR);
                }
                Err(_) if orders.over() => {}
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

    /// No block is tried any more, but for one it is at: the guest's memory is about to be written down.
    pub fn end(&self) {
        self.over.store(true, Ordering::Relaxed);
    }
}

impl Drop for Pages {
    fn drop(&mut self) {
        self.end();
        self.more.take();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// What a [`Pages`]' thread hears from it: more blocks, and that it is over.
struct Orders {
    more: Receiver<u64>,
    over: Arc<AtomicBool>,
}

impl Orders {
    fn over(&self) -> bool {
        self.over.load(Ordering::Relaxed)
    }

    /// Lets `rest` go by, and then up to `pause` (`None`: any time), which the next block to come cuts
    /// short. Each that comes goes to `add`. `false`: it is over.
    fn wait(&self, rest: Duration, pause: Option<Duration>, mut add: impl FnMut(u64)) -> bool {
        let rest = Instant::now() + rest;
        let mut until = pause.map(|p| rest + p);
        loop {
            let next = match until {
                Some(t) => self
                    .more
                    .recv_timeout(t.saturating_duration_since(Instant::now())),
                None => self.more.recv().map_err(RecvTimeoutError::from),
            };
            match next {
                _ if self.over() => return false,
                Ok(at) => {
                    add(at);
                    until = Some(rest);
                }
                Err(RecvTimeoutError::Timeout) => return true,
                Err(RecvTimeoutError::Disconnected) => return false,
            }
        }
    }
}

/// Has the process of `huge` stand still while its `blocks` become huge pages: until all are, or none
/// did for [`HOLD_STUCK`], or for `max`. The ones left; `None`: it is over. The log calls the guest `id`.
fn while_held(id: &str, huge: &Huge, blocks: Vec<u64>, orders: &Orders, max: Duration) -> Option<Vec<u64>> {
    let held = huge.hold();
    let t = Instant::now();
    let (mut gained, mut left, mut missed) = (t, VecDeque::from(blocks), 0);
    while let Some(&at) = left.front()
        && t.elapsed() < max
        && gained.elapsed() < HOLD_STUCK
    {
        if orders.over() {
            return None;
        }
        huge.touch(at);
        left.pop_front();
        if huge.collapse(at) {
            (gained, missed) = (Instant::now(), 0);
            continue;
        }
        left.push_back(at);
        missed += 1;
        if missed >= left.len() {
            missed = 0;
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
    Some(left.into())
}

/// Tries to `collapse` the `blocks`, and those that come through `orders`, one after the other, and calls
/// `became` for each that is a huge page then. Each is tried again and again for `within`. Ends when it
/// is over. The log calls the guest `who`.
fn keep_at_it(
    who: &str,
    collapse: &dyn Fn(u64) -> bool,
    blocks: Vec<u64>,
    orders: &Orders,
    became: &dyn Fn(),
    within: Duration,
) {
    let until = Instant::now() + within;
    let mut left: VecDeque<(u64, Instant)> = blocks.into_iter().map(|at| (at, until)).collect();
    // The misses since a block last became one or came, and the pause once all have missed.
    let (mut missed, mut pause) = (0, RETRY);
    let (mut said, mut given_up) = (false, 0);
    loop {
        let (rest, wait) = match left.pop_front() {
            None => {
                if given_up > 0 {
                    crate::logln!(
                        "{who}: {given_up} blocks of 2 MiB of the guest's memory stay on 4 KiB pages: the host \
                         has too little memory free in one piece"
                    );
                } else if said {
                    crate::logln!("{who}: all of the guest's memory is in 2 MiB pages now");
                }
                (said, given_up) = (false, 0);
                (Duration::ZERO, None)
            }
            Some((at, until)) => {
                let t = Instant::now();
                let done = collapse(at);
                let rest = t.elapsed() * REST;
                if done {
                    became();
                    (missed, pause) = (0, RETRY);
                } else if t < until {
                    left.push_back((at, until));
                    missed += 1;
                } else {
                    given_up += 1;
                }
                if missed == 0 || missed < left.len() {
                    (rest, Some(Duration::ZERO))
                } else {
                    if pause > Duration::from_secs(1) && !std::mem::replace(&mut said, true) {
                        crate::logln!(
                            "{who}: {} blocks of 2 MiB of the guest's memory are on 4 KiB pages so far: the \
                             host has too little memory free in one piece",
                            left.len()
                        );
                    }
                    let wait = pause;
                    (missed, pause) = (0, (pause * 2).min(RETRY_MAX));
                    (rest, Some(wait))
                }
            }
        };
        let go_on = orders.wait(rest, wait, |at| {
            left.push_front((at, Instant::now() + within));
            (missed, pause) = (0, RETRY);
        });
        if !go_on {
            return;
        }
    }
}

/// Where `pid` maps its guest's `bytes` of memory, once it does `within` this time.
fn await_memory(pid: u32, bytes: u64, orders: &Orders, within: Duration) -> Result<Vec<(u64, u64)>, String> {
    let maps = format!("/proc/{pid}/maps");
    let until = Instant::now() + within;
    loop {
        let now = std::fs::read_to_string(&maps).map_err(|e| format!("{maps}: {e}"))?;
        if let Some(m) = guest_memory(&now, bytes) {
            return Ok(m);
        }
        if !orders.wait(Duration::ZERO, Some(MAPPED_POLL), |_| ()) {
            return Err("it was stopped".into());
        }
        if Instant::now() >= until {
            return Err(format!(
                "no memory of {} MiB was mapped for it within {} s",
                bytes >> 20,
                within.as_secs()
            ));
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

/// The whole 2 MiB blocks of a guest's `memory`, or why a huge page there is none for KVM. Its largest
/// mapping says so for all: next to it, a guest of just over 3 GiB has one smaller than a thread's stack,
/// which is then taken for it and begins anywhere.
fn blocks(memory: &[(u64, u64)]) -> Result<Vec<u64>, String> {
    let aligned = |&&(a, _): &&(u64, u64)| a.is_multiple_of(HUGE);
    if let Some((a, _)) = memory.first().filter(|m| !aligned(m)) {
        return Err(format!(
            "its memory, at {a:#x}, begins on no 2 MiB boundary (it does since Linux 6.7)"
        ));
    }
    Ok(memory
        .iter()
        .filter(aligned)
        .flat_map(|&(a, b)| (a..b / HUGE * HUGE).step_by(HUGE as usize))
        .collect())
}

/// Address space of this process's own: to try the kernel with, or to map a file in.
pub(crate) struct Mapping {
    at: *mut libc::c_void,
    len: usize,
}

/// Memory to read and to write.
const RW: libc::c_int = libc::PROT_READ | libc::PROT_WRITE;

impl Mapping {
    pub(crate) fn new(len: usize, prot: libc::c_int) -> io::Result<Mapping> {
        // SAFETY: a new anonymous mapping.
        let at = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                prot,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        match at {
            libc::MAP_FAILED => Err(io::Error::last_os_error()),
            at => Ok(Mapping { at, len }),
        }
    }

    /// Its first 2 MiB boundary.
    pub(crate) fn boundary(&self) -> *mut u8 {
        let at = self.at.cast::<u8>();
        at.wrapping_add((at as usize).next_multiple_of(HUGE as usize) - at as usize)
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: unmapping our own mapping, and what was mapped over it.
        unsafe { libc::munmap(self.at, self.len) };
    }
}

/// Whether this kernel makes 2 MiB pages of memory when asked to (Linux 6.1); `None`: can't tell. Tried
/// once.
pub fn collapses() -> Option<bool> {
    static KNOWN: OnceLock<Option<bool>> = OnceLock::new();
    *KNOWN.get_or_init(try_collapse)
}

fn try_collapse() -> Option<bool> {
    if size() != Some(HUGE) {
        return Some(false);
    }
    let m = Mapping::new(2 * HUGE as usize, RW).ok()?;
    let at = m.boundary();
    // SAFETY: a write to our own mapping.
    unsafe { at.write_volatile(1) };
    Some(collapse_here(at).is_ok())
}

/// Asks for the 2 MiB block at `at`, in this process's own memory or in a file it maps there, as one huge
/// page. `false`: there is none free, or something uses a page of the block just now. An error: it never
/// will be one.
pub(crate) fn collapse_here(at: *mut u8) -> io::Result<bool> {
    // SAFETY: this advice leaves what the memory holds as it is, and for an address with none it is refused.
    if unsafe { libc::madvise(at.cast(), HUGE as usize, MADV_COLLAPSE) } == 0 {
        return Ok(true);
    }
    match io::Error::last_os_error() {
        e if e.raw_os_error() == Some(libc::EINVAL) => Err(e),
        _ => Ok(false),
    }
}

/// Whether this kernel puts large mappings, as Firecracker's guest memory is one, on a 2 MiB boundary
/// (Linux 6.7); `None`: can't tell, or a huge page isn't 2 MiB.
pub fn aligns() -> Option<bool> {
    const LEN: usize = 64 << 20;
    if size() != Some(HUGE) {
        return None;
    }
    // Two with a page between them: chance puts one there, not both.
    let new = |len| Mapping::new(len, RW).ok();
    let (a, _page, b) = (new(LEN)?, new(4096)?, new(LEN)?);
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
        let e = blocks(&[(4096, 9 * HUGE), (HUGE, 2 * HUGE)]).unwrap_err();
        assert!(e.contains("0x1000") && e.contains("Linux 6.7"), "{e}");
    }

    /// 3 GiB and 2 MiB: the 2 MiB above the 32-bit gap are smaller than a thread's stack.
    #[test]
    fn a_threads_stack_taken_for_the_guests_memory_spoils_nothing() {
        const MIB: u64 = 1 << 20;
        let maps = "\
7f2a00000000-7f2ac0000000 rw-p 00000000 00:00 0
7f2ac1000000-7f2ac1200000 rw-p 00000000 00:00 0
7f2ac1901000-7f2ac1b03000 rw-p 00000000 00:00 0
";
        let found = guest_memory(maps, 3074 * MIB).unwrap();
        assert_eq!(found[1], (0x7f2a_c190_1000, 0x7f2a_c1b0_3000));
        assert_eq!(blocks(&found).unwrap().len(), 1536);
    }

    #[test]
    fn a_guest_waits_only_so_long_for_misses() {
        assert!(
            Huge::of(0).unwrap_err().contains("pidfd_open") || collapses() == Some(false),
            "no such process"
        );
        // Its pidfd is of no process, so nothing becomes a huge page.
        let pidfd = std::fs::File::open("/dev/null").unwrap().into();
        let (tell, later) = channel();
        let h = Handover {
            huge: Arc::new(Huge { pid: 0, pidfd }),
            lost: AtomicU64::new(0),
            later: Pages::start(Arc::default(), move |o| {
                o.more.iter().for_each(|at| tell.send(at).unwrap());
            }),
        };
        let lost = || h.lost.load(Ordering::Relaxed);
        assert!(!h.collapse(0) && lost() > 0);
        h.later.end();
        let before = lost();
        assert!(!h.collapse(0) && lost() == before, "its memory is being saved");
        h.later.over.store(false, Ordering::Relaxed);
        let max = MISSES_MAX.as_micros() as u64;
        h.lost.store(max, Ordering::Relaxed);
        assert!(!h.collapse(0) && lost() == max, "not tried any more");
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
        let pages = Pages::start(Arc::default(), move |orders| {
            let tell = || tell.send(()).unwrap();
            keep_at_it("test", &collapse, blocks, &orders, &tell, within);
        });
        (pages, became)
    }

    #[test]
    fn what_misses_is_tried_until_it_is_a_huge_page() {
        // The kernel says no a few times, and to one block for longer than to the others.
        let tries = AtomicU64::new(0);
        let collapse = move |at| tries.fetch_add(1, Ordering::Relaxed) > at / HUGE;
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

    #[test]
    fn a_block_that_comes_during_a_pause_ends_it() {
        // The first one never becomes a huge page, and its pauses have grown to seconds.
        let (tell, tried) = channel();
        let collapse = move |at| tell.send(at).is_ok() && at == 2 * HUGE;
        let (p, became) = keeping(vec![HUGE], collapse, RETRY_FOR);
        while tried.recv_timeout(Duration::from_millis(1900)).is_ok() {}
        let t = Instant::now();
        p.add(2 * HUGE);
        assert_eq!(became.recv_timeout(Duration::from_secs(60)), Ok(()));
        assert!(t.elapsed() < Duration::from_millis(500), "{:?}", t.elapsed());
        // And no more once the guest's memory is saved.
        p.end();
        p.add(2 * HUGE);
        assert_eq!(became.recv(), Err(std::sync::mpsc::RecvError));
    }

    #[test]
    fn the_guest_is_left_alone_between_two_blocks() {
        let slow = Duration::from_millis(20);
        let collapse = move |_| {
            std::thread::sleep(slow);
            true
        };
        let t = Instant::now();
        let (_p, became) = keeping((1..=5).map(|n| n * HUGE).collect(), collapse, RETRY_FOR);
        for _ in 0..5 {
            became.recv_timeout(Duration::from_secs(60)).unwrap();
        }
        assert!(t.elapsed() >= slow * (5 + 4 * REST), "{:?}", t.elapsed());
    }

    /// Untouched memory and memory in use become huge pages from outside, with nothing changed in them.
    #[test]
    fn a_booting_guests_memory_becomes_huge_pages_with_its_contents() {
        let huge = match Huge::of(std::process::id()) {
            Ok(h) => h,
            Err(why) => return crate::logln!("skipped: {why}"),
        };
        let m = Mapping::new(9 * HUGE as usize, RW).unwrap();
        let base = m.boundary() as u64;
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
        let hold = |max: Duration| {
            let blocks = missing.clone();
            let over = Arc::new(AtomicBool::new(false));
            let orders = Orders {
                more: channel().1,
                over: over.clone(),
            };
            let held = std::thread::spawn(move || {
                let huge = Huge::open(pid).unwrap();
                let t = Instant::now();
                (while_held("test", &huge, blocks, &orders, max), t.elapsed())
            });
            (held, over)
        };

        let (held, _over) = hold(hold_max(1 << 40, true));
        becomes(true);
        let (left, took) = held.join().unwrap();
        assert_eq!(left.map(|l| l.len()), Some(2));
        assert!(took >= HOLD_STUCK && took < Duration::from_secs(30), "{took:?}");
        becomes(false);

        // Not for longer than it may be.
        let (left, took) = hold(3 * RETRY).0.join().unwrap();
        assert!(
            left.is_some() && took >= 3 * RETRY && took < HOLD_STUCK,
            "{took:?}"
        );
        becomes(false);

        // Its VM is on its way out.
        let (held, over) = hold(hold_max(1 << 40, true));
        becomes(true);
        over.store(true, Ordering::Relaxed);
        assert_eq!(held.join().unwrap().0, None);
        becomes(false);
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn a_guests_memory_is_found_once_it_is_mapped() {
        const LEN: usize = 4 << 30;
        let m = Mapping::new(LEN, RW).unwrap();
        let (at, end) = (m.at as u64, m.at as u64 + LEN as u64);
        let (_more, blocks) = channel();
        let orders = Orders {
            more: blocks,
            over: Arc::default(),
        };
        let mapped = |bytes, within| await_memory(std::process::id(), bytes, &orders, within);
        let found = mapped(LEN as u64, MAPPED_WITHIN).unwrap();
        // The kernel may have made it one with a neighbour.
        assert!(found.iter().any(|&(a, b)| a <= at && end <= b), "{found:x?}");
        // One that never is isn't waited for.
        let e = mapped(1 << 50, Duration::from_millis(20)).unwrap_err();
        assert!(e.contains("no memory of 1073741824 MiB"), "{e}");
        assert_eq!(hold_max(LEN as u64, true), Duration::from_millis(4 * 2048));
        assert_eq!(hold_max(LEN as u64, false), Duration::from_millis(2048));
    }

    #[test]
    fn the_thread_ends_with_its_vm_or_when_told_to() {
        // Its memory is never mapped: only the drop ends the wait.
        let mut child = std::process::Command::new("sleep").arg("60").spawn().unwrap();
        let t = Instant::now();
        let waiting = Pages::of_boot("test", child.id(), 1 << 40, HOLD_STUCK);
        std::thread::sleep(Duration::from_millis(20));
        drop(waiting);
        child.kill().unwrap();
        child.wait().unwrap();
        // The process is gone.
        let mut gone = Pages::of_boot("test", child.id(), 1 << 30, HOLD_STUCK);
        gone.thread.take().unwrap().join().unwrap();
        assert!(t.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn what_the_kernel_can_do_is_the_same_each_time() {
        assert_eq!((collapses(), aligns()), (try_collapse(), aligns()));
        assert!(collapses().is_some());
        assert_eq!(aligns().is_some(), size() == Some(HUGE));
        if Huge::of(std::process::id()).is_ok() {
            assert_eq!(collapses(), Some(true));
        }
    }
}
