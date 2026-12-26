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
//! which the guest then saves.
//!
//! **What misses is tried again** while Firecracker is held. On a host whose free memory is in small pieces
//! the kernel says no to most blocks at first, a hundred in a row, each in well under a millisecond, and yes
//! to the same ones a moment later, once the attempts between have moved enough out of the way: 2 GiB took
//! 2–4 s there. That goes on for as long as it gains the guest more time than it takes ([`Worth`]).
//!
//! **What is still missing then** the guest starts without. Most of a host's blocks can hold a page that the
//! kernel never moves, one of its own, and then there is no making room: gigabytes are free, and a few
//! hundred blocks stay on small pages whatever is done. Four things keep the start short all the same:
//! - All of the VM is on one CPU until its guest's kernel is up, as several get in each other's way there
//!   ([`one_cpu`]).
//! - The kernel clears all of the guest's memory as it starts, also of a guest that otherwise does without
//!   ([`scarce`]). So the first touches all come at once, on that one CPU: left to the server, they come from
//!   all of its threads, for as long as it runs.
//! - The kernel is kept from moving memory by itself ([`tidying`]): until the guest is over, or all of its memory
//!   is in huge pages after all.
//! - Nothing else makes room any more. A few more huge pages took the kernel so long, and whoever used the memory
//!   it moved, that a start with it took twice as long as one without. Once the server answers, if it is one
//!   that stays ([`Pages::settle`]), a block becomes a huge page after all, but only out of what is free by
//!   then ([`pieces`]). The guest waits for each, so they take a fifth of its time at most ([`REST`]), and end
//!   before its memory is written down.
//!
//! **Where it can't.** Before Linux 6.1 there is no such advice, where a huge page isn't 2 MiB (aarch64
//! with pages of 16 KiB: 32 MiB) it isn't asked for, and KVM maps a huge page as one only if the guest's
//! memory begins on a 2 MiB boundary, which it does since Linux 6.7. The guest then runs on 4 KiB pages:
//! correct, and slow where KVM is nested. [`collapses`], [`aligns`] and [`size`] are what `doctor` says
//! about it.

use crate::uffd::{HUGE, MADV_COLLAPSE};
use std::cell::Cell;
use std::collections::VecDeque;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

mod one_cpu;
mod pieces;
pub mod tidying;
mod toll;

use crate::backing::Shortage;
use one_cpu::OneCpu;
use pieces::Room;
use tidying::Stopped;
use toll::Toll;

/// How many blocks of 2 MiB the host has free in one piece each; `None`: the kernel doesn't say.
pub(crate) fn free_blocks() -> Option<u64> {
    pieces::free()
}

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
        self.ask(at) == Answer::Huge
    }

    fn ask(&self, at: u64) -> Answer {
        let range = libc::iovec {
            iov_base: at as *mut _,
            iov_len: HUGE as usize,
        };
        match self.advise(&[range]) {
            Ok(HUGE) => Answer::Huge,
            Err(e) if e.raw_os_error() == Some(libc::ENOMEM) => Answer::NoRoom,
            _ => Answer::NotNow,
        }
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

    /// Whether there was a process to signal.
    fn signal(&self, signal: libc::c_int) -> bool {
        let info = std::ptr::null::<libc::siginfo_t>();
        // SAFETY: a signal to the process of our own pidfd.
        let r = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.pidfd.as_raw_fd(),
                signal,
                info,
                0,
            )
        };
        r == 0
    }

    /// Whether the process hasn't ended.
    fn lives(&self) -> bool {
        self.signal(0)
    }

    /// Has the process stand still until what this returns is dropped.
    fn hold(&self) -> Held<'_> {
        self.signal(libc::SIGSTOP);
        Held(self)
    }
}

/// What the kernel says to a block that is to be one huge page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    Huge,
    /// It has no memory for it in one piece.
    NoRoom,
    /// Something else is in the way, such as a page of the block that is in use elsewhere just now.
    NotNow,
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
                    &|at| again.ask(at),
                    &pieces::free,
                    &orders,
                    vec![],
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
/// Whether holding it still gains the guest more than it takes is asked each time this has passed.
const HOLD_ROUND: Duration = Duration::from_millis(500);
/// Held for this long, which it isn't on a host with enough large pieces free, is worth a line in the log.
const HELD_LONG: Duration = Duration::from_secs(1);
/// How often a guest that started on one CPU is asked whether its kernel is up.
const UP_POLL: Duration = Duration::from_millis(20);
/// How often one that starts on small pages is looked at.
const LOOK: Duration = Duration::from_secs(1);

/// How long a guest needs to start on small pages for each block of its memory that is on them: what it is
/// worth to make it a huge page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Worth(Duration);

impl Worth {
    const SLOW: Worth = Worth(crate::backing::SMALL_BLOCK);
    /// Where they don't trap, or not for long: 1.2 ms under Hyper-V, and what the guest gains later.
    const FAST: Worth = Worth(Duration::from_millis(2));

    /// Where small pages are slow ([`crate::backing::small_pages_slow`]), or aren't.
    pub fn of(slow: bool) -> Worth {
        if slow { Worth::SLOW } else { Worth::FAST }
    }

    fn all(self, blocks: usize) -> Duration {
        self.0.saturating_mul(u32::try_from(blocks).unwrap_or(u32::MAX))
    }

    /// How long a Firecracker that boots a guest of `bytes` may be held: its API answers that much later.
    pub fn hold_max(self, bytes: u64) -> Duration {
        self.all(usize::try_from(bytes / HUGE).unwrap_or(usize::MAX))
    }

    /// Whether `blocks` that became huge pages were worth the time it took.
    fn pays(self, blocks: usize, took: Duration) -> bool {
        self.all(blocks) >= took
    }
}

/// How a guest boots for the pages that the host has for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Boot {
    /// Its kernel doesn't clear all of its memory as it starts.
    pub fast: bool,
    pub worth: Worth,
    /// Firecracker answers within this time that it runs: it may be held until then.
    pub answers_within: Duration,
}

impl Boot {
    /// A guest of `bytes` that may boot `fast`, on a host whose small pages are `slow`
    /// ([`crate::backing::small_pages_slow`]) and that has too few large pieces for it (`scarce`).
    pub fn of(fast: bool, bytes: u64, slow: bool, scarce: bool) -> Boot {
        let worth = Worth::of(slow);
        Boot {
            // On small pages, it is up and running sooner if its kernel touches all of its memory first.
            fast: fast && !(slow && scarce),
            worth,
            answers_within: crate::vmm::API_TIMEOUT + worth.hold_max(bytes),
        }
    }
}

/// Whether the host has too few free pieces of memory for a guest of `bytes` by now to be sure that all of it
/// will be in huge pages. The kernel may still make room for them.
pub fn scarce(bytes: u64) -> bool {
    pieces::free().is_some_and(|free| free < bytes / HUGE)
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
    /// What a booted guest's memory cost it, known once Firecracker goes on, and the blocks that are missing.
    shortage: Arc<OnceLock<(Shortage, Vec<u64>)>>,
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
            shortage: Arc::default(),
            thread: std::thread::Builder::new()
                .name("huge-pages".into())
                .spawn(move || run(orders))
                .ok(),
        }
    }

    /// All the memory of the VM `id`, whose Firecracker `pid` is about to map `bytes` of it and boot:
    /// what a guest may use is reserved for it before it starts. Firecracker is held until all of it is
    /// in huge pages, or it isn't worth to wait for more of it. What is missing then is `worth` so much
    /// each; if that is a lot, the guest is on one CPU until its kernel is `up`.
    pub fn of_boot(
        id: &str,
        pid: u32,
        bytes: u64,
        worth: Worth,
        up: impl Fn() -> bool + Send + 'static,
    ) -> Pages {
        // Asked here: the guest is about to boot.
        let huge = Huge::of(pid);
        let id = id.to_owned();
        let shortage: Arc<OnceLock<(Shortage, Vec<u64>)>> = Arc::default();
        let told = shortage.clone();
        let mut pages = Pages::start(Arc::default(), move |orders| {
            let ready = huge.and_then(|huge| {
                let all = blocks(&await_memory(pid, bytes, &orders, MAPPED_WITHIN)?)?;
                let around = Around {
                    up: &up,
                    stop_tidying: &tidying::stop,
                };
                let start = while_held(&id, &huge, all, &orders, worth, &told, &around)?;
                Ok((huge, start))
            });
            match ready {
                Ok((huge, start)) => runs(&id, start, &|at| huge.ask(at), &pieces::free, &orders),
                Err(_) if orders.over() => {}
                Err(why) => {
                    crate::logln!("{id}: the guest boots on whatever pages the kernel gives it: {why}")
                }
            }
        });
        pages.shortage = shortage;
        pages
    }

    /// What it cost the guest that its memory isn't all in huge pages, or wasn't at once. `None`: nothing, or
    /// Firecracker is still held.
    pub fn shortage(&self) -> Option<Shortage> {
        self.shortage.get().map(|(cost, _)| *cost)
    }

    /// The booted server answers, and stays: the blocks that are missing become huge pages from now on, as the
    /// host has room for them. Until then that would only have made it start later.
    pub fn settle(&self) {
        let missing = self.shortage.get().into_iter().flat_map(|(_, left)| left);
        missing.for_each(|&at| self.add(at));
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

#[cfg(test)]
impl Pages {
    /// Those of a guest whose boot missed `blocks`. The other end hears of each block that is to become a huge
    /// page.
    pub(crate) fn missing(blocks: Vec<u64>) -> (Pages, Receiver<u64>) {
        let (tell, told) = channel();
        let pages = Pages::start(Arc::default(), move |orders| {
            orders.more.into_iter().for_each(|at| tell.send(at).unwrap());
        });
        pages.shortage.set((Shortage::default(), blocks)).unwrap();
        (pages, told)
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

/// What a guest that starts on small pages needs to know of its surroundings.
struct Around<'a> {
    /// Its kernel is up.
    up: &'a dyn Fn() -> bool,
    /// Keeps the host's kernel from moving memory by itself ([`tidying::stop`]).
    stop_tidying: &'a dyn Fn() -> Option<Stopped<'static>>,
}

/// A guest that starts on small pages, where they are slow.
struct Start<'a> {
    toll: Toll<'a>,
    /// How many of its blocks are.
    missing: usize,
    /// The host's kernel moves no memory unasked as long as this lives. `None`: that can't be had.
    stopped: Option<Stopped<'static>>,
}

impl Start<'_> {
    /// Waits for the server to answer: the blocks that are missing then, if it stays. `None`: it is over before that.
    fn answers(mut self, orders: &Orders) -> Option<(Vec<u64>, Option<Stopped<'static>>)> {
        let mut missing = vec![];
        while missing.is_empty() {
            if !orders.wait(Duration::ZERO, Some(LOOK), |at| missing.push(at)) {
                return None;
            }
            self.toll.look();
        }
        Some((missing, self.stopped))
    }
}

/// From when a booted guest runs until it is over: what is missing of its huge pages comes once its server is up
/// ([`Pages::settle`]). If it started on small pages, the host's kernel moves no memory unasked until none is
/// missing: the first time that it does it takes what it can from the guest, however long that has been up.
fn runs(
    id: &str,
    start: Option<Start>,
    ask: &dyn Fn(u64) -> Answer,
    free: &dyn Fn() -> Option<u64>,
    orders: &Orders,
) {
    // They come one by one: the first ones say nothing of how many there are.
    let still = Cell::new(start.as_ref().map_or(0, |s| s.missing));
    let (missing, stopped) = match start.map(|s| s.answers(orders)) {
        None => (vec![], None),
        Some(Some(up)) => up,
        Some(None) => return,
    };
    let stopped = Cell::new(stopped);
    let became = || {
        still.set(still.get().saturating_sub(1));
        if still.get() == 0 {
            drop(stopped.take());
        }
    };
    keep_at_it(id, ask, free, orders, missing, &became, RETRY_FOR);
}

/// Has the process of `huge` stand still while its `blocks` become huge pages ([`make_room`]). `told` hears what
/// that cost and which are missing, and it goes on, on one CPU until it is up, if some are and small pages are
/// slow: then this returns its [`Start`]. `Err`: it is over before that. The log calls the guest `id`.
fn while_held<'a>(
    id: &'a str,
    huge: &Huge,
    blocks: Vec<u64>,
    orders: &Orders,
    worth: Worth,
    told: &OnceLock<(Shortage, Vec<u64>)>,
    around: &Around,
) -> Result<Option<Start<'a>>, String> {
    let is_over = || "it was stopped".to_owned();
    let held = huge.hold();
    let t = Instant::now();
    let made = make_room(blocks, orders, worth, &mut |at| {
        huge.touch(at);
        huge.collapse(at)
    });
    let Some((cost, left)) = made else {
        return Err(is_over());
    };
    let slow = worth == Worth::SLOW && !left.is_empty();
    let one_cpu = slow.then(|| OneCpu::of(id, huge)).flatten();
    let (took, missing) = (t.elapsed(), left.len());
    let start = slow.then(|| Start {
        toll: Toll::begins(id, huge.pid, missing),
        missing,
        stopped: (around.stop_tidying)(),
    });
    let _ = told.set((cost, left));
    drop(held);
    if took >= HELD_LONG || missing > 0 {
        crate::logln!(
            "{id}: the guest was held for {:.1} s while the host made room for its memory in 2 MiB pages, \
             {missing} blocks of which are missing{}",
            took.as_secs_f64(),
            match one_cpu {
                Some(_) => ": its kernel starts on one CPU",
                None => "",
            }
        );
    }
    if one_cpu.is_some() {
        // It is worth nothing any more once the kernel should long be up.
        let until = Instant::now() + 2 * cost.missing + MAPPED_WITHIN;
        while !(around.up)() && Instant::now() < until {
            if !orders.wait(Duration::ZERO, Some(UP_POLL), |_| ()) {
                return Err(is_over());
            }
        }
    }
    Ok(start)
}

/// Has `collapse` make huge pages of `blocks`, over and over: until all are, or a round ([`HOLD_ROUND`]) brought
/// less than it took. What that cost, and which are missing; `None`: it is over.
fn make_room(
    blocks: Vec<u64>,
    orders: &Orders,
    worth: Worth,
    collapse: &mut dyn FnMut(u64) -> bool,
) -> Option<(Shortage, Vec<u64>)> {
    let mut left = VecDeque::from(blocks);
    // The misses since a block last became one, when this round began, and how many were left then.
    let (mut missed, mut round, mut had) = (0, Instant::now(), left.len());
    // Until then it took no longer than a guest of this size does anywhere.
    let mut first_miss = None;
    while let Some(&at) = left.front() {
        if orders.over() {
            return None;
        }
        if round.elapsed() >= HOLD_ROUND {
            if !worth.pays(had - left.len(), round.elapsed()) {
                break;
            }
            (round, had) = (Instant::now(), left.len());
        }
        left.pop_front();
        let t = Instant::now();
        if collapse(at) {
            missed = 0;
            continue;
        }
        first_miss.get_or_insert(t);
        left.push_back(at);
        missed += 1;
        if missed >= left.len() {
            missed = 0;
            std::thread::sleep(RETRY);
        }
    }
    let cost = Shortage {
        held: first_miss.map_or(Duration::ZERO, |t| t.elapsed()),
        missing: worth.all(left.len()),
    };
    Some((cost, left.into()))
}

/// Has the kernel make huge pages of the blocks that come through `orders`, one after the other, as long as it
/// has room for one in what is `free` already, and calls `became` for each that is one then. Each is asked for
/// again and again for `within`. Ends when it is over. The log calls the guest `who`.
fn keep_at_it(
    who: &str,
    ask: &dyn Fn(u64) -> Answer,
    free: &dyn Fn() -> Option<u64>,
    orders: &Orders,
    first: Vec<u64>,
    became: &dyn Fn(),
    within: Duration,
) {
    let until = Instant::now() + within;
    let mut left: VecDeque<(u64, Instant)> = first.into_iter().map(|at| (at, until)).collect();
    // The misses since a block last became one or came, and the pause once all have missed.
    let (mut missed, mut pause, mut room) = (0, RETRY, Room::default());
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
                let free = free();
                let answer = match room.worth_asking(free) {
                    true => ask(at),
                    false => Answer::NoRoom,
                };
                let rest = t.elapsed() * REST;
                if answer == Answer::Huge {
                    became();
                    (missed, pause) = (0, RETRY);
                } else if t < until {
                    left.push_back((at, until));
                    missed += 1;
                    if answer == Answer::NoRoom {
                        // Nor for any other.
                        (room, missed) = (Room::none_of(free), left.len());
                    }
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
pub(crate) const RW: libc::c_int = libc::PROT_READ | libc::PROT_WRITE;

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
            let ask = |at| match collapse(at) {
                true => Answer::Huge,
                false => Answer::NotNow,
            };
            keep_at_it("test", &ask, &|| None, &orders, vec![], &tell, within);
        });
        blocks.into_iter().for_each(|at| pages.add(at));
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
        if let Err(why) = Huge::of(std::process::id()) {
            return crate::logln!("skipped: {why}");
        }
        crate::testkit::given_huge_pages(8, || {
            let huge = Huge::of(std::process::id()).unwrap();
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
            let until = Instant::now() + crate::testkit::HUGE_PAGES_WITHIN;
            for n in 0..8 {
                let left = until.saturating_duration_since(Instant::now());
                became
                    .recv_timeout(left)
                    .map_err(|e| format!("{n} of 8 blocks became one: {e}"))?;
            }
            assert_eq!(crate::testkit::huge_bytes(base), 8 * HUGE);
            assert_eq!(mem[HUGE as usize + 5 * 4096], 0xEF);
            let set = mem.iter().filter(|b| **b != 0).count();
            assert_eq!((mem[0], mem[4095], set), (0xAB, 0xCD, 3));
            Ok(())
        });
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
        let tidying_stopped = Arc::new(AtomicU64::new(0));
        let hold_for = |worth: Worth, blocks: Vec<u64>| {
            let over = Arc::new(AtomicBool::new(false));
            let (more, blocks_to_come) = channel();
            let orders = Orders {
                more: blocks_to_come,
                over: over.clone(),
            };
            let (is_up, told) = (Arc::new(AtomicBool::new(false)), Arc::new(OnceLock::new()));
            let (up, tell, stops) = (is_up.clone(), told.clone(), tidying_stopped.clone());
            let held = std::thread::spawn(move || {
                let _more = more;
                let huge = Huge::open(pid).unwrap();
                let t = Instant::now();
                let around = Around {
                    up: &|| up.load(Ordering::Relaxed),
                    stop_tidying: &|| {
                        stops.fetch_add(1, Ordering::Relaxed);
                        None
                    },
                };
                (
                    while_held("test", &huge, blocks, &orders, worth, &tell, &around),
                    t.elapsed(),
                )
            });
            (held, over, is_up, told)
        };
        let hold = |worth| hold_for(worth, missing.clone());
        let stops = || tidying_stopped.load(Ordering::Relaxed);
        let cpus = || {
            let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
            let line = status.lines().find(|l| l.starts_with("Cpus_allowed:")).unwrap();
            let ones = |c: char| c.to_digit(16).map_or(0, u32::count_ones);
            line.split_once('\t').unwrap().1.chars().map(ones).sum::<u32>()
        };
        let all = cpus();

        // Where small pages are slow, it goes on with less, and on one CPU until its guest's kernel is up.
        let began = Instant::now();
        let (held, _over, is_up, told) = hold(Worth::SLOW);
        becomes(true);
        becomes(false);
        // (What it says of that itself is from the first miss on.)
        assert!(began.elapsed() >= HOLD_ROUND, "{:?}", began.elapsed());
        let (cost, left): &(Shortage, Vec<u64>) = told.get().unwrap();
        assert!(
            !cost.held.is_zero() && cost.held < Duration::from_secs(30),
            "{cost:?}"
        );
        assert_eq!((cost.missing, left.len()), (Duration::from_millis(2 * 21), 2));
        assert_eq!((cpus(), stops()), (1, 1));
        is_up.store(true, Ordering::Relaxed);
        assert_eq!((held.join().unwrap().0.is_ok(), cpus()), (true, all));

        // Elsewhere it needn't.
        let (held, _over, _, told) = hold(Worth::FAST);
        becomes(true);
        let (done, took) = held.join().unwrap();
        assert_eq!(
            (done.is_ok(), told.get().unwrap().1.len(), cpus()),
            (true, 2, all)
        );
        assert!(took >= HOLD_ROUND && took < Duration::from_secs(30), "{took:?}");
        becomes(false);
        // Nor where nothing is missing.
        let (held, ..) = hold_for(Worth::SLOW, vec![]);
        assert!(held.join().unwrap().0.is_ok());
        assert_eq!((cpus(), stops()), (all, 1), "the kernel is left to itself");

        // Its VM is on its way out: while it is held, and while its kernel starts.
        let (held, over, _, told) = hold(Worth::SLOW);
        becomes(true);
        over.store(true, Ordering::Relaxed);
        assert!(held.join().unwrap().0.is_err());
        becomes(false);
        assert_eq!(told.get(), None);
        let (held, over, ..) = hold(Worth::SLOW);
        becomes(true);
        becomes(false);
        over.store(true, Ordering::Relaxed);
        assert_eq!((held.join().unwrap().0.is_err(), cpus()), (true, all));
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
    }

    #[test]
    fn a_guest_is_held_as_long_as_it_gains_by_it() {
        let (slow, fast) = (Worth::of(true), Worth::of(false));
        assert_eq!(slow.hold_max(4 << 30), Duration::from_millis(21 * 2048));
        assert_eq!(fast.hold_max(4 << 30), Duration::from_millis(2 * 2048));
        // 512 first touches at 42 µs are worth 21 ms, and next to nothing where they don't trap.
        let second = Duration::from_secs(1);
        assert!(slow.pays(48, second) && !slow.pays(47, second) && !slow.pays(0, second));
        assert!(fast.pays(500, second) && !fast.pays(499, second));
        // The kernel says how much is free, and it is more than nothing.
        assert!(!scarce(HUGE - 1) && scarce(u64::MAX));
    }

    #[test]
    fn a_guest_boots_for_the_pages_it_gets() {
        const BYTES: u64 = 4 << 30;
        let s = Duration::from_secs_f64;
        let of = |fast, slow, scarce| Boot::of(fast, BYTES, slow, scarce);
        // Nothing but nested KVM makes one that may boot fast clear its memory first, and only if some of it will
        // be in small pages.
        for (slow, scarce, fast) in [
            (true, true, false),
            (true, false, true),
            (false, true, true),
            (false, false, true),
        ] {
            assert_eq!(of(true, slow, scarce).fast, fast, "{slow} {scarce}");
            assert!(!of(false, slow, scarce).fast, "it has to: {slow} {scarce}");
        }
        assert_eq!(
            (of(true, true, true).worth, of(true, false, true).worth),
            (Worth::SLOW, Worth::FAST)
        );
        // Firecracker can't answer while it is held.
        assert_eq!(of(true, true, true).answers_within, s(10.0 + 2048.0 * 0.021));
        assert_eq!(of(true, false, true).answers_within, s(10.0 + 2048.0 * 0.002));
    }

    /// Room that is there takes its time, too: it says nothing of the host until a block misses.
    #[test]
    fn only_what_misses_costs_a_guest_anything() {
        let (_more, blocks_to_come) = channel();
        let orders = Orders {
            more: blocks_to_come,
            over: Arc::default(),
        };
        let all = |n: u64| (1..=n).map(|b| b * HUGE).collect::<Vec<_>>();
        let each = Duration::from_millis(5);
        let (cost, left) = make_room(all(40), &orders, Worth::SLOW, &mut |_| {
            std::thread::sleep(each);
            true
        })
        .unwrap();
        assert_eq!((cost, left), (Shortage::default(), Vec::new()));

        // One finds no room, at first.
        let t = Instant::now();
        let mut tries = 0;
        let (cost, left) = make_room(all(40), &orders, Worth::SLOW, &mut |_| {
            std::thread::sleep(each);
            tries += 1;
            tries != 31
        })
        .unwrap();
        let took = t.elapsed();
        assert_eq!((left, cost.missing, tries), (Vec::new(), Duration::ZERO, 41));
        assert!(
            cost.held >= 11 * each && cost.held <= took - 30 * each,
            "{cost:?} of {took:?}"
        );

        orders.over.store(true, Ordering::Relaxed);
        assert!(make_room(all(1), &orders, Worth::SLOW, &mut |_| true).is_none());
    }

    #[test]
    fn a_running_guests_blocks_wait_for_memory_that_is_free_already() {
        let (tell, asked) = channel();
        let free = Arc::new(AtomicU64::new(8));
        let has = free.clone();
        let pages = Pages::start(Arc::default(), move |orders| {
            let ask = |at| {
                tell.send(at).unwrap();
                // Eight free pieces are what the kernel keeps for itself.
                match has.load(Ordering::Relaxed) > 8 {
                    true => Answer::Huge,
                    false => Answer::NoRoom,
                }
            };
            let free = || Some(has.load(Ordering::Relaxed));
            keep_at_it("test", &ask, &free, &orders, vec![], &|| (), RETRY_FOR);
        });
        // What a boot missed, once its server is up.
        let missing = (1..=300).map(|n| n * HUGE).collect();
        pages.shortage.set((Shortage::default(), missing)).unwrap();
        assert!(asked.recv_timeout(Duration::from_millis(100)).is_err());
        pages.settle();
        // One miss is enough, for all of them.
        asked.recv_timeout(Duration::from_secs(60)).unwrap();
        assert!(asked.recv_timeout(Duration::from_millis(500)).is_err());
        free.store(9, Ordering::Relaxed);
        for _ in 0..300 {
            asked.recv_timeout(Duration::from_secs(60)).unwrap();
        }
    }

    /// Whenever it may move memory again, it takes the small pages of the guest first.
    #[test]
    fn the_kernel_moves_nothing_unasked_until_no_block_is_missing_or_the_guest_is_over() {
        let d = tempfile::tempdir().unwrap();
        let setting = d.path().join("setting");
        let is = || std::fs::read_to_string(&setting).unwrap();
        // A guest that started without two blocks, on a host with so many free pieces. Two are enough for both.
        let guest = |free: &Arc<AtomicU64>| {
            std::fs::write(&setting, "20").unwrap();
            let stopped = tidying::stopped(&setting);
            assert_eq!(is(), "0");
            let (tell, asked) = channel();
            let has = free.clone();
            let pages = Pages::start(Arc::default(), move |orders| {
                let start = Start {
                    toll: Toll::begins("test", std::process::id(), 2),
                    missing: 2,
                    stopped: Some(stopped),
                };
                let ask = |at| {
                    // Read first: whoever hears of it may change it.
                    let has = has.load(Ordering::Relaxed);
                    tell.send(at).unwrap();
                    match has {
                        0..=1 => Answer::NoRoom,
                        _ => Answer::Huge,
                    }
                };
                let free = || Some(has.load(Ordering::Relaxed));
                runs("test", Some(start), &ask, &free, &orders);
            });
            pages
                .shortage
                .set((Shortage::default(), vec![HUGE, 2 * HUGE]))
                .unwrap();
            (pages, asked)
        };
        let long = Duration::from_secs(60);

        // A build's is gone without ever having been one that stays.
        let free = Arc::new(AtomicU64::new(1));
        let (pages, asked) = guest(&free);
        assert!(asked.recv_timeout(2 * LOOK).is_err());
        assert_eq!(is(), "0");
        drop(pages);
        assert_eq!(is(), "20");

        // One whose server answers, and that never gets its huge pages.
        let (pages, asked) = guest(&free);
        pages.settle();
        asked.recv_timeout(long).unwrap();
        assert!(asked.recv_timeout(Duration::from_millis(200)).is_err());
        assert_eq!(is(), "0");
        drop(pages);
        assert_eq!(is(), "20");

        // One that gets them.
        let (pages, asked) = guest(&free);
        pages.settle();
        asked.recv_timeout(long).unwrap();
        assert_eq!(is(), "0");
        free.store(2, Ordering::Relaxed);
        asked.recv_timeout(long).unwrap();
        asked.recv_timeout(long).unwrap();
        let becomes_20 = || {
            let t = Instant::now();
            while is() != "20" && t.elapsed() < long {
                std::thread::sleep(UP_POLL);
            }
            assert_eq!(is(), "20");
        };
        becomes_20();
        drop(pages);
        assert_eq!(is(), "20");

        // One of its two blocks is a huge page before the thread hears of the other.
        let (pages, asked) = guest(&free);
        pages.add(HUGE);
        asked.recv_timeout(long).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(is(), "0", "one is still missing");
        pages.add(2 * HUGE);
        asked.recv_timeout(long).unwrap();
        becomes_20();
    }

    #[test]
    fn the_thread_ends_with_its_vm_or_when_told_to() {
        // Its memory is never mapped: only the drop ends the wait.
        let mut child = std::process::Command::new("sleep").arg("60").spawn().unwrap();
        let t = Instant::now();
        let waiting = Pages::of_boot("test", child.id(), 1 << 40, Worth::SLOW, || true);
        std::thread::sleep(Duration::from_millis(20));
        drop(waiting);
        child.kill().unwrap();
        child.wait().unwrap();
        // The process is gone.
        let mut gone = Pages::of_boot("test", child.id(), 1 << 30, Worth::SLOW, || true);
        gone.thread.take().unwrap().join().unwrap();
        assert_eq!(gone.shortage(), None);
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
