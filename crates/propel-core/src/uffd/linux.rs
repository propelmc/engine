//! The handler's Linux half: the handshake socket, the event loop and the ioctls. See the parent
//! module for the protocol.

use super::ahead::{Ahead, Next, StopOnDrop};
use super::{
    BLOCK, Event, HUGE, MAX_SAMPLES, MSG_BYTES, Region, UFFDIO_COPY, UFFDIO_COPY_MODE_DONTWAKE,
    UFFDIO_UNREGISTER, UFFDIO_WAKE, UFFDIO_ZEROPAGE, block_size, decode, micros, parse_regions, percentiles,
    runs,
};
use crate::first::First;
use crate::pagesource::PageSource;
use crate::thp::Handover;
use crate::{PropelError, Result};
use propel_proto::api::UffdStats;
use std::collections::HashSet;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The handshake message's size limit (a handful of regions is a few hundred bytes).
const MAX_HANDSHAKE: usize = 64 << 10;
/// How long a fault deferred by `EAGAIN` waits before it is retried.
const RETRY: Duration = Duration::from_millis(1);

#[derive(Debug, Default)]
struct Counters {
    demand_faults: AtomicU64,
    bytes_copied: AtomicU64,
    /// Bytes placed with `UFFDIO_ZEROPAGE` (reported in 64 KiB `zero_blocks`).
    bytes_zeroed: AtomicU64,
    eexist: AtomicU64,
    eagain: AtomicU64,
    removes: AtomicU64,
    /// 2 MiB blocks that are one huge page, and those that were to be one and are on small ones so far.
    huge: AtomicU64,
    small: AtomicU64,
    /// Blocks placed before the guest asked for them.
    ahead: AtomicU64,
    samples: Mutex<Vec<u32>>,
}

impl Counters {
    /// One of `small` is a huge page now.
    fn became_huge(&self) {
        self.huge.fetch_add(1, Ordering::Relaxed);
        self.small.fetch_sub(1, Ordering::Relaxed);
    }

    /// The guest has what it waited for since `since`.
    fn waited(&self, since: Instant) {
        let mut s = self.samples.lock().unwrap_or_else(PoisonError::into_inner);
        if s.len() < MAX_SAMPLES {
            s.push(u32::try_from(micros(since.elapsed())).unwrap_or(u32::MAX));
        }
    }
}

/// What the serving threads share with their owner.
#[derive(Debug, Default)]
struct Shared {
    counters: Counters,
    /// Set once the guest's memory is about to be written down: no more huge pages.
    saving: Arc<AtomicBool>,
    /// What is loaded before the guest asks for it; `None`: nothing.
    ahead: Option<Ahead>,
    /// Set once Firecracker's handshake arrived and checked out.
    connected: AtomicBool,
    /// Firecracker's pid from `SO_PEERCRED`.
    peer_pid: AtomicU64,
    /// Why the handler stopped serving (a fatal error); the VM can't run without it.
    failed: Mutex<Option<String>>,
    /// The page source's own error when a read failed (`remote_fetch_failed` names its chunk).
    cause: Mutex<Option<PropelError>>,
}

/// A running handler for one instance. Dropping it stops and joins its thread and closes the
/// uffd, the socket and the listener (whose path is removed).
#[derive(Debug)]
pub struct UffdServer {
    shared: Arc<Shared>,
    source: Arc<dyn PageSource>,
    stop: OwnedFd,
    thread: Option<JoinHandle<()>>,
    path: PathBuf,
}

fn errno() -> i32 {
    io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: pipe2 fills two fds we then own.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fresh fds from pipe2.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// Writes a byte to a pipe of our own, which wakes whoever polls its other end.
fn ring(tx: &OwnedFd) {
    // SAFETY: a one-byte write to our own pipe; it can't block (O_NONBLOCK).
    unsafe { libc::write(tx.as_raw_fd(), [1u8].as_ptr().cast(), 1) };
}

/// `poll` on `fds` (`POLLIN`), restarted on `EINTR`; returns each fd's `revents`.
fn poll_in<const N: usize>(fds: [RawFd; N], timeout: Option<Duration>) -> io::Result<[i16; N]> {
    let mut p = fds.map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    let ms = timeout.map_or(-1, |t| t.as_millis().min(i32::MAX as u128) as i32);
    loop {
        // SAFETY: `p` is a valid pollfd array of its length.
        let n = unsafe { libc::poll(p.as_mut_ptr(), N as libc::nfds_t, ms) };
        if n >= 0 {
            return Ok(p.map(|x| x.revents));
        }
        if errno() != libc::EINTR {
            return Err(io::Error::last_os_error());
        }
    }
}

impl UffdServer {
    /// Binds `path` (replacing a stale socket) and starts serving: the thread waits up to
    /// `handshake_timeout` for Firecracker's handshake, then serves faults from `source` until
    /// dropped. `first`: what the guest is known to ask for first, loaded before it does (`None`:
    /// nothing is, as it has to be for a VM with a balloon).
    pub fn start(
        path: &Path,
        source: Arc<dyn PageSource>,
        first: Option<First>,
        handshake_timeout: Duration,
    ) -> Result<UffdServer> {
        let _ = std::fs::remove_file(path);
        let listener = UnixListener::bind(path).map_err(|e| PropelError::io("bind", path, e))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| PropelError::io("configure", path, e))?;
        let (stop_rx, stop_tx) = pipe().map_err(PropelError::internal)?;
        let shared = Arc::new(Shared {
            ahead: first.map(Ahead::new),
            ..Shared::default()
        });
        let s = shared.clone();
        let src = source.clone();
        let thread = std::thread::Builder::new()
            .name("uffd".into())
            .spawn(move || {
                // Any end but a requested stop leaves the guest's next fault unserved: record it
                // (a panic included) so the supervisor kills the VM instead of keeping it frozen.
                let served = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    serve(&listener, &stop_rx, src.as_ref(), &s, handshake_timeout)
                }))
                .unwrap_or_else(|_| Err("the handler panicked".into()));
                if let Err(e) = served {
                    *s.failed.lock().unwrap_or_else(PoisonError::into_inner) = Some(e);
                }
            })
            .map_err(|e| PropelError::Internal(format!("uffd thread: {e}")))?;
        Ok(UffdServer {
            shared,
            source,
            stop: stop_tx,
            thread: Some(thread),
            path: path.to_path_buf(),
        })
    }

    /// Whether Firecracker's handshake arrived.
    pub fn connected(&self) -> bool {
        self.shared.connected.load(Ordering::SeqCst)
    }

    /// Firecracker's pid as the socket reported it (0 before the handshake).
    pub fn peer_pid(&self) -> u32 {
        self.shared.peer_pid.load(Ordering::SeqCst) as u32
    }

    /// The guest answers: what it asked for until now is what it asks for first.
    pub fn settle(&self) {
        if let Some(a) = &self.shared.ahead {
            a.settle();
        }
    }

    /// What it asked for first ([`UffdServer::settle`]), for its next wake.
    pub fn first(&self) -> Option<First> {
        self.shared.ahead.as_ref()?.learned()
    }

    /// Why the handler stopped serving, if it did.
    pub fn failed(&self) -> Option<String> {
        self.shared
            .failed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The page source's error behind [`UffdServer::failed`], when a read caused it.
    pub fn cause(&self) -> Option<PropelError> {
        self.shared
            .cause
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// No more blocks become huge pages: the guest's memory is about to be written down.
    pub fn end_huge_pages(&self) {
        self.shared.saving.store(true, Ordering::Relaxed);
    }

    /// Demand faults so far, and chunks loaded before any (cheap: no percentiles).
    pub fn served(&self) -> (u64, u64) {
        let c = &self.shared.counters;
        (
            c.demand_faults.load(Ordering::Relaxed),
            c.ahead.load(Ordering::Relaxed),
        )
    }

    /// The counters, and the chunk tier's with its bytes cut at `login` (the first player's
    /// join).
    pub fn stats(&self, login: Option<Instant>) -> UffdStats {
        let c = &self.shared.counters;
        // Copied under the lock, sorted outside it: the serving thread never waits on a sort.
        let samples = c.samples.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let (p50, p99) = percentiles(samples);
        let get = |a: &AtomicU64| a.load(Ordering::Relaxed);
        let s = UffdStats {
            demand_faults: get(&c.demand_faults),
            bytes_copied: get(&c.bytes_copied),
            zero_blocks: get(&c.bytes_zeroed).div_ceil(BLOCK),
            huge_chunks: get(&c.huge),
            small_chunks: get(&c.small),
            eexist: get(&c.eexist),
            eagain: get(&c.eagain),
            removes: get(&c.removes),
            fault_us_p50: p50,
            fault_us_p99: p99,
            disk: None,
            remote: None,
        };
        let mut chunks = self.source.chunk_stats(login);
        if let Some((_, c)) = &mut chunks {
            c.prefetch.chunks = get(&self.shared.counters.ahead);
        }
        super::with_chunks(s, chunks)
    }
}

impl Drop for UffdServer {
    fn drop(&mut self) {
        ring(&self.stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Accepts Firecracker's connection and reads its handshake: the regions and the uffd.
fn handshake(
    listener: &UnixListener,
    stop: &OwnedFd,
    source_len: u64,
    timeout: Duration,
) -> std::result::Result<Option<(UnixStream, OwnedFd, Vec<Region>)>, String> {
    let deadline = Instant::now() + timeout;
    let left = || deadline.saturating_duration_since(Instant::now());
    let stream = loop {
        let ready = poll_in([listener.as_raw_fd(), stop.as_raw_fd()], Some(left()))
            .map_err(|e| format!("poll: {e}"))?;
        if ready[1] != 0 {
            return Ok(None);
        }
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(format!("accept: {e}")),
        }
        if left().is_zero() {
            return Err(format!(
                "Firecracker never connected to {} within {} ms",
                super::SOCKET,
                timeout.as_millis()
            ));
        }
    };
    let mut body = Vec::new();
    let mut uffd: Option<OwnedFd> = None;
    loop {
        let ready = poll_in([stream.as_raw_fd(), stop.as_raw_fd()], Some(left()))
            .map_err(|e| format!("poll: {e}"))?;
        if ready[1] != 0 {
            return Ok(None);
        }
        if ready[0] == 0 {
            return Err("Firecracker's handshake did not arrive in time".into());
        }
        let (n, fd) = recv_with_fd(&stream).map_err(|e| format!("recvmsg: {e}"))?;
        if let Some(fd) = fd {
            if uffd.is_some() {
                return Err("Firecracker sent more than one descriptor".into());
            }
            uffd = Some(fd);
        }
        if n.is_empty() {
            return Err("Firecracker closed the socket mid-handshake".into());
        }
        body.extend_from_slice(&n);
        if body.len() > MAX_HANDSHAKE {
            return Err(format!("handshake larger than {MAX_HANDSHAKE} bytes"));
        }
        if let Some(regions) = parse_regions(&body, source_len).map_err(|e| e.to_string())? {
            let uffd = uffd.ok_or("Firecracker's handshake carried no userfaultfd")?;
            return Ok(Some((stream, uffd, regions)));
        }
    }
}

/// One `recvmsg` with room for one `SCM_RIGHTS` descriptor (received close-on-exec).
fn recv_with_fd(s: &UnixStream) -> io::Result<(Vec<u8>, Option<OwnedFd>)> {
    let mut buf = vec![0u8; MAX_HANDSHAKE];
    // SAFETY: CMSG_SPACE is a pure size computation.
    let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) } as usize;
    let mut cmsg = vec![0u64; space.div_ceil(8)];
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    // SAFETY: zeroed msghdr, then pointed at our live buffers.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg.as_mut_ptr().cast();
    msg.msg_controllen = (cmsg.len() * 8) as _;
    let n = loop {
        // SAFETY: recvmsg into the buffers above.
        let n = unsafe { libc::recvmsg(s.as_raw_fd(), &raw mut msg, libc::MSG_CMSG_CLOEXEC) };
        if n >= 0 {
            break n as usize;
        }
        if errno() != libc::EINTR {
            return Err(io::Error::last_os_error());
        }
    };
    let mut fd = None;
    // SAFETY: walking the control messages the kernel wrote into `cmsg`.
    unsafe {
        let mut c = libc::CMSG_FIRSTHDR(&raw const msg);
        while !c.is_null() {
            if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                let raw: RawFd = std::ptr::read_unaligned(libc::CMSG_DATA(c).cast());
                fd = Some(OwnedFd::from_raw_fd(raw));
            }
            c = libc::CMSG_NXTHDR(&raw const msg, c);
        }
    }
    buf.truncate(n);
    Ok((buf, fd))
}

fn peer_pid(s: &UnixStream) -> u32 {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: getsockopt into a ucred of the right size.
    let rc = unsafe {
        libc::getsockopt(
            s.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &raw mut len,
        )
    };
    if rc == 0 { cred.pid as u32 } else { 0 }
}

/// What one ioctl over a range did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fill {
    /// Every byte placed (and the range woken).
    Done,
    /// The first `n` bytes placed; then a page that was already present.
    Partial(u64),
    /// The first page was already present.
    Exists,
    /// The address space is changing: retry after draining the queue.
    Again,
    /// No registered range covers the whole request: part of it was unregistered (a
    /// `UFFD_EVENT_REMOVE`), and the kernel serves that part itself now.
    Unregistered,
    /// Firecracker's memory is gone (the VM exited).
    Gone,
}

#[repr(C)]
struct Copy {
    dst: u64,
    src: u64,
    len: u64,
    mode: u64,
    copy: i64,
}

#[repr(C)]
struct Zero {
    start: u64,
    len: u64,
    mode: u64,
    zeropage: i64,
}

#[repr(C)]
struct Range {
    start: u64,
    len: u64,
}

/// Interprets an `UFFDIO_COPY`/`UFFDIO_ZEROPAGE` result: `rc`, the errno, and the count field
/// (bytes done, or a negative errno).
fn fill_result(rc: i32, err: i32, count: i64, len: u64) -> std::result::Result<Fill, String> {
    if rc == 0 {
        return Ok(Fill::Done);
    }
    if count > 0 && (count as u64) < len {
        return Ok(Fill::Partial(count as u64));
    }
    match err {
        libc::EEXIST => Ok(Fill::Exists),
        libc::EAGAIN => Ok(Fill::Again),
        libc::ENOENT => Ok(Fill::Unregistered),
        libc::ESRCH => Ok(Fill::Gone),
        e => Err(format!(
            "userfaultfd ioctl failed: {}",
            io::Error::from_raw_os_error(e)
        )),
    }
}

struct Uffd<'a> {
    fd: &'a OwnedFd,
}

impl Uffd<'_> {
    /// Places `src` at `dst`; whoever waits for it runs on at once unless `hold`, which leaves
    /// them to a later `UFFDIO_WAKE`.
    fn copy(&self, dst: u64, src: &[u8], hold: bool) -> std::result::Result<Fill, String> {
        let mut c = Copy {
            dst,
            src: src.as_ptr() as u64,
            len: src.len() as u64,
            mode: if hold { UFFDIO_COPY_MODE_DONTWAKE } else { 0 },
            copy: 0,
        };
        // SAFETY: UFFDIO_COPY reads `len` bytes at `src` (a live slice) into the registered
        // range at `dst` in Firecracker's address space.
        let rc = unsafe { libc::ioctl(self.fd.as_raw_fd(), UFFDIO_COPY as _, &raw mut c) };
        fill_result(rc, errno(), c.copy, src.len() as u64)
    }

    fn zero(&self, dst: u64, len: u64) -> std::result::Result<Fill, String> {
        let mut z = Zero {
            start: dst,
            len,
            mode: 0,
            zeropage: 0,
        };
        // SAFETY: UFFDIO_ZEROPAGE on a registered range.
        let rc = unsafe { libc::ioctl(self.fd.as_raw_fd(), UFFDIO_ZEROPAGE as _, &raw mut z) };
        fill_result(rc, errno(), z.zeropage, len)
    }

    fn range_op(&self, op: u64, start: u64, len: u64) -> io::Result<()> {
        let mut r = Range { start, len };
        // SAFETY: UFFDIO_WAKE / UFFDIO_UNREGISTER take a uffdio_range.
        if unsafe { libc::ioctl(self.fd.as_raw_fd(), op as _, &raw mut r) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// Why a block wasn't served.
#[derive(Debug)]
enum Trouble {
    /// The source couldn't read it: nobody has it, and it can be tried again.
    Source(PropelError),
    /// Nothing can be served any more.
    Kernel(String),
}

impl From<String> for Trouble {
    fn from(why: String) -> Trouble {
        Trouble::Kernel(why)
    }
}

/// Outcome of serving one fault.
#[derive(Debug, PartialEq, Eq)]
enum Served {
    Yes,
    /// Another thread is placing its block, and wakes whoever waits for it.
    Elsewhere,
    Again,
    Gone,
}

/// Where a block is: nobody placed it yet, a thread is placing it, it is in the guest's memory. It is
/// `HERE` before its last wake-up: a fault read while it is `COMING` is woken by that.
const MISSING: u8 = 0;
const COMING: u8 = 1;
const HERE: u8 = 2;

/// Serves one guest, from several threads at once: each block is placed by the one that claimed it.
struct Server<'a> {
    uffd: Uffd<'a>,
    regions: Vec<Region>,
    /// Per region, where each of its blocks is.
    blocks: Vec<Vec<AtomicU8>>,
    /// The size of its blocks ([`block_size`] of the source's and the region's page).
    sizes: Vec<u64>,
    source: &'a dyn PageSource,
    counters: &'a Counters,
    cause: &'a Mutex<Option<PropelError>>,
    ahead: Option<&'a Ahead>,
    /// Serves whole 2 MiB blocks as huge pages; `None` where it can't.
    huge: Option<Handover>,
    /// Faults in blocks that another thread is placing: which block, and since when.
    waiting: Mutex<Vec<(usize, usize, Instant)>>,
}

/// What the event loop keeps from one fault to the next.
#[derive(Default)]
struct Kept {
    /// What it reads into.
    buf: Vec<u8>,
    /// Pages whose fault came after their block, and was only woken.
    woken: HashSet<u64>,
}

impl<'a> Server<'a> {
    fn new(
        uffd: Uffd<'a>,
        regions: Vec<Region>,
        source: &'a dyn PageSource,
        counters: &'a Counters,
        cause: &'a Mutex<Option<PropelError>>,
    ) -> Server<'a> {
        let sizes: Vec<u64> = regions
            .iter()
            .map(|r| block_size(source.block_size(), r.page_size))
            .collect();
        let blocks = regions
            .iter()
            .zip(&sizes)
            .map(|(r, &b)| {
                let n = r.block_index(r.base_host_virt_addr, b).1;
                std::iter::repeat_with(|| AtomicU8::new(MISSING))
                    .take(n)
                    .collect()
            })
            .collect();
        Server {
            uffd,
            regions,
            blocks,
            sizes,
            source,
            counters,
            cause,
            ahead: None,
            huge: None,
            waiting: Mutex::default(),
        }
    }

    /// The region `addr` is in, and which of its blocks.
    fn block_of(&self, addr: u64) -> Option<(usize, usize)> {
        let i = self.regions.iter().position(|r| r.contains(addr))?;
        Some((i, self.regions[i].block_index(addr, self.sizes[i]).0))
    }

    /// Serves the fault at `addr`. What the source can't read then ends the handler: the guest needs it.
    fn serve(&self, addr: u64, kept: &mut Kept) -> std::result::Result<Served, String> {
        self.try_serve(addr, kept).map_err(|t| match t {
            Trouble::Kernel(why) => why,
            Trouble::Source(e) => {
                let why = e.to_string();
                *self.cause.lock().unwrap_or_else(PoisonError::into_inner) = Some(e);
                why
            }
        })
    }

    fn try_serve(&self, addr: u64, kept: &mut Kept) -> std::result::Result<Served, Trouble> {
        let (i, at) = self
            .block_of(addr)
            .ok_or_else(|| format!("fault at {addr:#x} outside every guest region"))?;
        let r = self.regions[i];
        match self.claim(i, at) {
            MISSING => {
                let (_, _, off) = r.block_for(addr, self.sizes[i]);
                if let Some(a) = self.ahead {
                    a.asked(off / self.sizes[i]);
                }
                self.place(i, at, addr, &mut kept.buf)
            }
            COMING => Ok(Served::Elsewhere),
            _ => self.stale(&r, r.page_of(addr), kept),
        }
    }

    /// The fault at `addr` waits since `since` for a block that another thread is placing.
    fn waits(&self, addr: u64, since: Instant) {
        let Some((i, at)) = self.block_of(addr) else {
            return;
        };
        let mut waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
        // Asked with the lock held: whoever places it looks here after it is `HERE`.
        match self.blocks[i][at].load(Ordering::SeqCst) {
            HERE => self.counters.waited(since),
            _ => waiting.push((i, at, since)),
        }
    }

    /// Block `at` of region `i` is `HERE`: so is the end of the waits for it.
    fn arrived(&self, i: usize, at: usize) {
        let mut waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
        for (.., since) in waiting.extract_if(.., |w| (w.0, w.1) == (i, at)) {
            self.counters.waited(since);
        }
    }

    /// Leaves the fault at `addr` to whichever thread is free first, if it is work: its block has to be
    /// read, and nobody is at it.
    fn hand_over(&self, addr: u64, since: Instant) -> bool {
        let (Some(ahead), Some((i, at))) = (self.ahead, self.block_of(addr)) else {
            return false;
        };
        let (_, _, off) = self.regions[i].block_for(addr, self.sizes[i]);
        let work = self.blocks[i][at].load(Ordering::SeqCst) == MISSING && self.source.stored(off);
        if work {
            ahead.fault(addr, since);
        }
        work
    }

    /// Places page `page` of the source (counted in its blocks) before the guest asks for it, unless it
    /// is all zero, another thread's or outside of its memory (`Elsewhere`).
    fn load(&self, page: u64, buf: &mut Vec<u8>) -> std::result::Result<Served, Trouble> {
        let block = self.source.block_size();
        let found = page.checked_mul(block).and_then(|off| {
            let i = self
                .regions
                .iter()
                .position(|r| (r.offset..r.offset + r.size).contains(&off))?;
            let r = &self.regions[i];
            let addr = r.base_host_virt_addr + (off - r.offset);
            (self.sizes[i] == block && self.source.stored(off)).then_some((i, addr))
        });
        let Some((i, addr)) = found else {
            return Ok(Served::Elsewhere);
        };
        let at = self.regions[i].block_index(addr, block).0;
        if self.claim(i, at) != MISSING {
            return Ok(Served::Elsewhere);
        }
        let placed = self.place(i, at, addr, buf);
        if matches!(placed, Err(Trouble::Source(_))) {
            // Whoever waits for it meanwhile asks again. A fault's own failure wakes nobody: it is final.
            let (dst, len, _) = self.regions[i].block_for(addr, block);
            let _ = self.uffd.range_op(UFFDIO_WAKE, dst, len);
        }
        placed
    }

    /// Where block `at` of region `i` was; if it was `MISSING`, it is this thread's to place now.
    fn claim(&self, i: usize, at: usize) -> u8 {
        let claimed =
            self.blocks[i][at].compare_exchange(MISSING, COMING, Ordering::SeqCst, Ordering::SeqCst);
        claimed.unwrap_or_else(|was| was)
    }

    /// Places block `at` of region `i`, the one around `addr`, which this thread claimed.
    fn place(
        &self,
        i: usize,
        at: usize,
        addr: u64,
        buf: &mut Vec<u8>,
    ) -> std::result::Result<Served, Trouble> {
        let r = self.regions[i];
        let (dst, len, off) = r.block_for(addr, self.sizes[i]);
        // A whole 2 MiB block becomes one huge page before the guest sees it: all of it placed as
        // data (zeros too), nobody woken, collapsed, then everyone woken. One that can't be is tried again
        // while the guest runs.
        let huge = self
            .huge
            .as_ref()
            .filter(|_| len == HUGE && dst.is_multiple_of(HUGE));
        let placed = self.fill(&r, dst, len, off, huge.is_some(), buf);
        if !matches!(placed, Ok(Served::Yes)) {
            self.blocks[i][at].store(MISSING, Ordering::SeqCst);
            return placed;
        }
        let collapsed = huge.map(|h| h.collapse(dst));
        match collapsed {
            Some(true) => self.counters.huge.fetch_add(1, Ordering::Relaxed),
            Some(false) => self.counters.small.fetch_add(1, Ordering::Relaxed),
            None => 0,
        };
        // Before the guest runs on: it may answer at once.
        if let Some(a) = self.ahead
            && self.source.stored(off)
        {
            a.given(off / self.sizes[i]);
        }
        self.blocks[i][at].store(HERE, Ordering::SeqCst);
        let _ = self.uffd.range_op(UFFDIO_WAKE, dst, len);
        self.arrived(i, at);
        if let (Some(h), Some(false)) = (huge, collapsed) {
            h.later(dst);
        }
        Ok(Served::Yes)
    }

    /// Fills `len` bytes at `dst` with the source's from `off` on; `held`: as data, zeros too, and
    /// waking nobody.
    fn fill(
        &self,
        r: &Region,
        dst: u64,
        len: u64,
        off: u64,
        held: bool,
        buf: &mut Vec<u8>,
    ) -> std::result::Result<Served, Trouble> {
        let n = len as usize;
        let data: &[u8] = match self.source.mapped(off, n) {
            Some(d) => d,
            None => {
                buf.resize(n.max(buf.len()), 0);
                self.source.read_at(off, &mut buf[..n]).map_err(Trouble::Source)?;
                &buf[..n]
            }
        };
        let mut existed = false;
        let parts = match held {
            true => vec![(0, n, false)],
            false => runs(data, r.page_size),
        };
        for (at, n, zero) in parts {
            let run = &data[at..at + n];
            let how = match (zero, held) {
                (true, _) => Place::Zeros,
                (false, true) => Place::Held,
                (false, false) => Place::Data,
            };
            match fill_run(
                &self.uffd,
                self.counters,
                r,
                dst + at as u64,
                run,
                how,
                &mut existed,
            )? {
                Served::Yes => {}
                other => return Ok(other),
            }
        }
        if existed {
            self.counters.eexist.fetch_add(1, Ordering::Relaxed);
        }
        Ok(Served::Yes)
    }

    /// A fault at `page` that was queued before its block woke its thread: the page is there, and the
    /// thread needs only be woken. If it asks again it wasn't, and gets that page.
    fn stale(&self, r: &Region, page: u64, kept: &mut Kept) -> std::result::Result<Served, Trouble> {
        let served = if kept.woken.insert(page) {
            self.counters.eexist.fetch_add(1, Ordering::Relaxed);
            Served::Yes
        } else {
            let off = r.offset + (page - r.base_host_virt_addr);
            self.fill(r, page, r.page_size, off, false, &mut kept.buf)?
        };
        let _ = self.uffd.range_op(UFFDIO_WAKE, page, r.page_size);
        Ok(served)
    }

    /// A `UFFD_EVENT_REMOVE` (only a balloon causes one): the range stops being served, so a
    /// later fault there gets a fresh zero page from the kernel, as the guest expects. A block that
    /// another thread places between the event's reading and this would stay as it was in the snapshot:
    /// a VM with a balloon must not have its memory loaded ahead ([`UffdServer::start`]).
    fn remove(&self, start: u64, end: u64) {
        let _ = self.uffd.range_op(UFFDIO_UNREGISTER, start, end - start);
        self.counters.removes.fetch_add(1, Ordering::Relaxed);
    }
}

/// How [`fill_run`] places a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// The run's bytes; whoever waits for them runs on at once.
    Data,
    /// The run's bytes, waking nobody: the caller does.
    Held,
    /// All zeros: the kernel's zero page.
    Zeros,
}

/// Places one run of a block (`data`, as `how` says) at `dst` in region `r`: one ioctl
/// for the whole run, resumed past a page already present (`EEXIST`), page by page once part of
/// it turns out unregistered.
fn fill_run(
    uffd: &Uffd<'_>,
    counters: &Counters,
    r: &Region,
    dst: u64,
    data: &[u8],
    how: Place,
    existed: &mut bool,
) -> std::result::Result<Served, String> {
    let zero = how == Place::Zeros;
    let end = dst + data.len() as u64;
    let mut at = dst;
    // How much one ioctl covers: the rest of the run, or a page once part of it turned out
    // unregistered.
    let mut step = data.len() as u64;
    while at < end {
        let off = (at - dst) as usize;
        let n = step.min(end - at);
        let res = if zero {
            uffd.zero(at, n)?
        } else {
            uffd.copy(at, &data[off..off + n as usize], how == Place::Held)?
        };
        match res {
            Fill::Done => {
                account(counters, zero, n);
                at += n;
            }
            Fill::Partial(k) => {
                account(counters, zero, k);
                at += k;
            }
            Fill::Exists => {
                // Present already (another vCPU's fault): skip the page.
                *existed = true;
                at += r.page_size;
            }
            // Page by page from here; a page that is itself unregistered is skipped (its
            // faulting thread was woken by the unregister and gets a fresh zero page).
            Fill::Unregistered if step > r.page_size => step = r.page_size,
            Fill::Unregistered => at += r.page_size,
            // Nothing of this attempt was placed (`Partial` covers progress).
            Fill::Again => return Ok(Served::Again),
            Fill::Gone => return Ok(Served::Gone),
        }
    }
    Ok(Served::Yes)
}

fn account(counters: &Counters, zero: bool, bytes: u64) {
    if zero {
        counters.bytes_zeroed.fetch_add(bytes, Ordering::Relaxed);
    } else {
        counters.bytes_copied.fetch_add(bytes, Ordering::Relaxed);
    }
}

/// Reads every queued message (the fd is non-blocking). `None` once the uffd is closed.
fn read_events(fd: &OwnedFd, out: &mut Vec<Event>) -> std::result::Result<bool, String> {
    let mut buf = [0u8; MSG_BYTES * 64];
    loop {
        // SAFETY: read into a local buffer.
        let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n > 0 {
            for m in buf[..n as usize].as_chunks::<MSG_BYTES>().0 {
                out.push(decode(m));
            }
            continue;
        }
        if n == 0 {
            return Ok(false);
        }
        match errno() {
            libc::EAGAIN => return Ok(true),
            libc::EINTR => {}
            e => return Err(format!("read userfaultfd: {}", io::Error::from_raw_os_error(e))),
        }
    }
}

const GONE: &str = "Firecracker's memory is gone (its VM exited)";

/// The thread: handshake, then the event loop, with as many helpers beside it as the source wants
/// ([`PageSource::helpers`]) if there is an [`Ahead`]. `Ok` only for a requested stop: every other end
/// (Firecracker's memory gone, the uffd closed, a fatal error) is an `Err` naming it.
fn serve(
    listener: &UnixListener,
    stop: &OwnedFd,
    source: &dyn PageSource,
    shared: &Arc<Shared>,
    handshake_timeout: Duration,
) -> std::result::Result<(), String> {
    let Some((stream, uffd_fd, regions)) = handshake(listener, stop, source.len(), handshake_timeout)? else {
        return Ok(());
    };
    let pid = peer_pid(&stream);
    shared.peer_pid.store(u64::from(pid), Ordering::SeqCst);
    shared.connected.store(true, Ordering::SeqCst);
    let mut srv = Server::new(
        Uffd { fd: &uffd_fd },
        regions,
        source,
        &shared.counters,
        &shared.cause,
    );
    if srv.sizes.contains(&HUGE) {
        let s = shared.clone();
        match Handover::of("uffd", pid, shared.saving.clone(), move || {
            s.counters.became_huge();
        }) {
            Ok(h) => srv.huge = Some(h),
            Err(why) => crate::logln!("uffd: the guest stays on 4 KiB pages: {why}"),
        }
    }
    srv.ahead = shared.ahead.as_ref();
    let Some(ahead) = srv.ahead else {
        return answer(&srv, stop, None);
    };
    // A helper that fails ends the event loop: a byte in the pipe, and why.
    let (trouble, tell) = pipe().map_err(|e| format!("pipe: {e}"))?;
    let why = Mutex::new(None);
    std::thread::scope(|s| {
        let _stop = StopOnDrop(ahead);
        for k in 0..source.helpers() {
            let (srv, tell, why) = (&srv, &tell, &why);
            let help = move || {
                let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| help(srv, ahead, k)))
                    .unwrap_or_else(|_| Err("a helper of the handler panicked".into()));
                if let Err(e) = done {
                    why.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .get_or_insert(e);
                    ring(tell);
                }
            };
            // Without it the guest waits for its faults, no more.
            let _ = std::thread::Builder::new()
                .name(format!("uffd-ahead-{k}"))
                .spawn_scoped(s, help);
        }
        answer(&srv, stop, Some((&trouble, &why)))
    })
}

/// Helper number `k`: does what is to be done ([`Next`]) until it is stopped or the source wants fewer
/// helpers. One that fails to load ahead leaves too: the guest may never ask for that page, and if the
/// source reads nothing any more, its next fault says so.
fn help(srv: &Server<'_>, ahead: &Ahead, k: usize) -> std::result::Result<(), String> {
    let counters = srv.counters;
    let mut kept = Kept::default();
    while k < srv.source.helpers()
        && let Some(next) = ahead.take(&mut kept.buf)
    {
        loop {
            let done = match next {
                Next::Fault(addr, _) => srv.serve(addr, &mut kept).map_err(Trouble::Kernel),
                Next::Load(page) => srv.load(page, &mut kept.buf),
            };
            match (done, next) {
                (Ok(Served::Yes), Next::Fault(_, since)) => counters.waited(since),
                (Ok(Served::Elsewhere), Next::Fault(addr, since)) => srv.waits(addr, since),
                (Ok(Served::Yes), _) => {
                    counters.ahead.fetch_add(1, Ordering::Relaxed);
                }
                (Ok(Served::Elsewhere), _) => {}
                (Ok(Served::Again), _) if ahead.stopped() => return Ok(()),
                (Ok(Served::Again), _) => {
                    counters.eagain.fetch_add(1, Ordering::Relaxed);
                    std::thread::sleep(RETRY);
                    continue;
                }
                (Ok(Served::Gone), _) => return Err(GONE.into()),
                (Err(Trouble::Kernel(why)), _) => return Err(why),
                (Err(Trouble::Source(e)), _) => {
                    crate::logln!("uffd: a helper less loads ahead of the guest: {e}");
                    return Ok(());
                }
            }
            break;
        }
    }
    Ok(())
}

/// The event loop: answers the guest's faults until `stop`, or until a helper writes to `trouble` why
/// it can't go on.
fn answer(
    srv: &Server<'_>,
    stop: &OwnedFd,
    trouble: Option<(&OwnedFd, &Mutex<Option<String>>)>,
) -> std::result::Result<(), String> {
    let counters = srv.counters;
    let uffd = srv.uffd.fd;
    let mut kept = Kept::default();
    let mut pending: Vec<(u64, Instant)> = Vec::new();
    let mut retry: Vec<(u64, Instant)> = Vec::new();
    let mut events = Vec::new();
    loop {
        let wait = if pending.is_empty() { None } else { Some(RETRY) };
        // `poll` passes over a negative descriptor.
        let helpers = trouble.map_or(-1, |(t, _)| t.as_raw_fd());
        let ready =
            poll_in([uffd.as_raw_fd(), stop.as_raw_fd(), helpers], wait).map_err(|e| format!("poll: {e}"))?;
        if ready[1] != 0 {
            return Ok(());
        }
        if ready[2] != 0
            && let Some((_, why)) = trouble
        {
            let why = why.lock().unwrap_or_else(PoisonError::into_inner).take();
            return Err(why.unwrap_or_else(|| "a helper of the handler ended".into()));
        }
        if ready[0] & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            return Err(format!(
                "the userfaultfd reported an error (poll revents {:#x})",
                ready[0]
            ));
        }
        let t = Instant::now();
        events.clear();
        if !read_events(uffd, &mut events)? {
            return Err("the userfaultfd closed".into());
        }
        // Removes first: until they are read, every ioctl answers EAGAIN.
        for e in &events {
            match *e {
                Event::Remove { start, end } => srv.remove(start, end),
                Event::Pagefault { addr, .. } => {
                    counters.demand_faults.fetch_add(1, Ordering::Relaxed);
                    pending.push((addr, t));
                }
                Event::Other(_) => {}
            }
        }
        let quick = pending
            .drain(..)
            .filter(|&(addr, since)| !srv.hand_over(addr, since));
        let left_over = std::iter::from_fn(|| srv.ahead?.left_over());
        for (addr, since) in quick.chain(left_over) {
            match srv.serve(addr, &mut kept)? {
                Served::Yes => counters.waited(since),
                Served::Elsewhere => srv.waits(addr, since),
                Served::Again => {
                    counters.eagain.fetch_add(1, Ordering::Relaxed);
                    retry.push((addr, since));
                }
                Served::Gone => return Err(GONE.into()),
            }
        }
        std::mem::swap(&mut pending, &mut retry);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pagesource::MappedFile;
    use crate::uffd::{
        BLOCK, UFFD_API, UFFD_FEATURE_EVENT_REMOVE, UFFD_USER_MODE_ONLY, UFFDIO_API, UFFDIO_REGISTER,
        UFFDIO_REGISTER_MODE_MISSING,
    };
    use propel_proto::api::ChunkStats;
    use std::io::Write;

    #[test]
    fn ioctl_results_are_classified() {
        assert_eq!(fill_result(0, 0, 4096, 4096), Ok(Fill::Done));
        assert_eq!(
            fill_result(-1, libc::EAGAIN, 8192, 65536),
            Ok(Fill::Partial(8192))
        );
        assert_eq!(
            fill_result(-1, libc::EEXIST, -i64::from(libc::EEXIST), 65536),
            Ok(Fill::Exists)
        );
        assert_eq!(
            fill_result(-1, libc::EAGAIN, -i64::from(libc::EAGAIN), 4096),
            Ok(Fill::Again)
        );
        assert_eq!(fill_result(-1, libc::ESRCH, 0, 4096), Ok(Fill::Gone));
        assert_eq!(
            fill_result(-1, libc::ENOENT, -i64::from(libc::ENOENT), 65536),
            Ok(Fill::Unregistered)
        );
        assert!(
            fill_result(-1, libc::EINVAL, -22, 4096)
                .unwrap_err()
                .contains("ioctl failed")
        );
    }

    /// A stand-in for Firecracker: a userfaultfd over an anonymous mapping (user-mode faults
    /// only, so no privilege is needed where the sysctl allows it), registered MISSING, sent to
    /// the handler with the v1.18 handshake.
    struct FakeVm {
        base: *mut u8,
        len: usize,
        uffd: OwnedFd,
        /// The mapping `base` is in.
        mapped: (*mut libc::c_void, usize),
    }

    impl FakeVm {
        /// Its memory begins a page after a 2 MiB boundary: none of it can become a huge page.
        fn new(len: usize) -> Option<FakeVm> {
            FakeVm::at(4096, len)
        }

        /// Its memory begins `past` bytes after a 2 MiB boundary (Firecracker's: on one).
        fn at(past: usize, len: usize) -> Option<FakeVm> {
            let room = len + past + CHUNK;
            // SAFETY: plain syscalls on fds and a mapping this test owns.
            unsafe {
                let fd = libc::syscall(
                    libc::SYS_userfaultfd,
                    libc::O_CLOEXEC | libc::O_NONBLOCK | UFFD_USER_MODE_ONLY,
                ) as i32;
                if fd < 0 {
                    crate::logln!(
                        "skipped: userfaultfd unavailable ({})",
                        io::Error::last_os_error()
                    );
                    return None;
                }
                let uffd = OwnedFd::from_raw_fd(fd);
                let mut api = [UFFD_API, UFFD_FEATURE_EVENT_REMOVE, 0u64];
                assert_eq!(
                    libc::ioctl(fd, UFFDIO_API as _, api.as_mut_ptr()),
                    0,
                    "UFFDIO_API"
                );
                let map = libc::mmap(
                    std::ptr::null_mut(),
                    room,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                    -1,
                    0,
                );
                assert_ne!(map, libc::MAP_FAILED);
                let base = map.byte_add(map.align_offset(CHUNK) + past);
                let mut reg = [base as u64, len as u64, UFFDIO_REGISTER_MODE_MISSING, 0u64];
                assert_eq!(
                    libc::ioctl(fd, UFFDIO_REGISTER as _, reg.as_mut_ptr()),
                    0,
                    "UFFDIO_REGISTER"
                );
                Some(FakeVm {
                    base: base.cast(),
                    len,
                    uffd,
                    mapped: (map, room),
                })
            }
        }

        /// Firecracker's `send_uffd_handshake`: one sendmsg, JSON + SCM_RIGHTS, socket kept.
        fn handshake(&self, sock: &Path) -> UnixStream {
            let s = UnixStream::connect(sock).unwrap();
            let body = format!(
                r#"[{{"base_host_virt_addr":{},"size":{},"offset":0,"page_size":4096,"page_size_kib":4096}}]"#,
                self.base as u64, self.len
            );
            let mut iov = libc::iovec {
                iov_base: body.as_ptr() as *mut _,
                iov_len: body.len(),
            };
            // SAFETY: building a one-fd SCM_RIGHTS message over live buffers.
            unsafe {
                let space = libc::CMSG_SPACE(4) as usize;
                let mut cbuf = vec![0u64; space.div_ceil(8)];
                let mut msg: libc::msghdr = std::mem::zeroed();
                msg.msg_iov = &raw mut iov;
                msg.msg_iovlen = 1;
                msg.msg_control = cbuf.as_mut_ptr().cast();
                msg.msg_controllen = space as _;
                let c = libc::CMSG_FIRSTHDR(&raw const msg);
                (*c).cmsg_level = libc::SOL_SOCKET;
                (*c).cmsg_type = libc::SCM_RIGHTS;
                (*c).cmsg_len = libc::CMSG_LEN(4) as _;
                std::ptr::write_unaligned(libc::CMSG_DATA(c).cast::<i32>(), self.uffd.as_raw_fd());
                assert!(libc::sendmsg(s.as_raw_fd(), &raw const msg, 0) > 0);
            }
            s
        }

        /// What the handler's thread would serve this memory with, on small pages.
        fn server<'a>(
            &'a self,
            source: &'a dyn PageSource,
            counters: &'a Counters,
            cause: &'a Mutex<Option<PropelError>>,
        ) -> Server<'a> {
            let region = Region {
                base_host_virt_addr: self.base as u64,
                size: self.len as u64,
                offset: 0,
                page_size: 4096,
            };
            Server::new(Uffd { fd: &self.uffd }, vec![region], source, counters, cause)
        }

        fn slice(&self) -> &[u8] {
            // SAFETY: the mapping lives as long as `self`; reads fault through the handler.
            unsafe { std::slice::from_raw_parts(self.base, self.len) }
        }
    }

    impl Drop for FakeVm {
        fn drop(&mut self) {
            // SAFETY: unmapping our own mapping.
            unsafe { libc::munmap(self.mapped.0, self.mapped.1) };
        }
    }

    fn wait_for(cond: impl Fn() -> bool) {
        let t = Instant::now();
        while !cond() {
            assert!(t.elapsed() < Duration::from_secs(10), "timed out");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// The handler serves real faults byte for byte from the source — data blocks by copy, zero
    /// blocks by zeropage, blocks other threads already populated — and a REMOVE unregisters.
    #[test]
    fn serves_real_faults_from_the_hot_file() {
        let len = 64 * BLOCK as usize; // 4 MiB
        let Some(vm) = FakeVm::new(len) else { return };
        let d = tempfile::tempdir().unwrap();
        let mut img = vec![0u8; len];
        for (i, b) in img.iter_mut().enumerate() {
            // Every other 64 KiB block is all zeros.
            if (i / BLOCK as usize).is_multiple_of(2) {
                *b = (i % 253) as u8 + 1;
            }
        }
        let mem = d.path().join("hot.mem");
        std::fs::File::create(&mem).unwrap().write_all(&img).unwrap();
        let source: Arc<dyn PageSource> = Arc::new(MappedFile::open(&mem).unwrap());
        let sock = d.path().join("uffd.sock");
        let srv = UffdServer::start(&sock, source, None, Duration::from_secs(10)).unwrap();
        assert!(!srv.connected());
        let _keep = vm.handshake(&sock);
        wait_for(|| srv.connected());
        assert_eq!(srv.peer_pid(), std::process::id());
        // Four threads fault the same memory concurrently (EEXIST paths), reading it all.
        let base = vm.base as usize;
        let sums: Vec<u64> = std::thread::scope(|s| {
            let hs: Vec<_> = (0..4)
                .map(|k| {
                    s.spawn(move || {
                        // SAFETY: the mapping outlives the scope.
                        let m = unsafe { std::slice::from_raw_parts(base as *const u8, len) };
                        let mut sum = 0u64;
                        for i in (k * 512..len).step_by(4096) {
                            sum += u64::from(m[i]);
                        }
                        sum
                    })
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(sums.len(), 4);
        assert!(
            vm.slice() == &img[..],
            "guest memory matches the image byte for byte"
        );
        // The handler counts a block after its ioctl has woken the faulting thread: wait for the
        // last one to land.
        wait_for(|| {
            let st = srv.stats(None);
            st.zero_blocks >= 32 && st.bytes_copied >= 32 * BLOCK
        });
        let st = srv.stats(None);
        assert!(st.demand_faults >= 64, "{st:?}");
        assert!(st.zero_blocks >= 32, "{st:?}");
        assert_eq!(st.bytes_copied, 32 * BLOCK, "{st:?}");
        assert!(
            st.fault_us_p50.is_some() && st.fault_us_p99 >= st.fault_us_p50,
            "{st:?}"
        );
        assert_eq!(srv.failed(), None);
        // A REMOVE (what a balloon would cause): the range is unregistered, then reads zero.
        // SAFETY: madvise on our own mapping.
        assert_eq!(
            unsafe { libc::madvise(vm.base.cast(), BLOCK as usize, libc::MADV_DONTNEED) },
            0
        );
        wait_for(|| srv.stats(None).removes == 1);
        assert!(vm.slice()[..BLOCK as usize].iter().all(|&b| b == 0));
        drop(srv);
        assert!(!sock.exists(), "the socket is removed");
    }

    /// A fault whose block reaches into an unregistered range (what a REMOVE leaves) is served
    /// page by page: the registered pages get the image, the unregistered ones stay the
    /// kernel's zero pages, and the handler keeps serving.
    #[test]
    fn a_block_reaching_into_an_unregistered_range_is_served_page_by_page() {
        let len = 4 * BLOCK as usize;
        let Some(vm) = FakeVm::new(len) else { return };
        let d = tempfile::tempdir().unwrap();
        let img: Vec<u8> = (0..len).map(|i| (i % 251) as u8 + 1).collect();
        let mem = d.path().join("hot.mem");
        std::fs::write(&mem, &img).unwrap();
        let source: Arc<dyn PageSource> = Arc::new(MappedFile::open(&mem).unwrap());
        let sock = d.path().join("uffd.sock");
        let srv = UffdServer::start(&sock, source, None, Duration::from_secs(10)).unwrap();
        let _keep = vm.handshake(&sock);
        wait_for(|| srv.connected());
        // The second half of block 1 stops being registered.
        let half = BLOCK as usize / 2;
        let gone = vm.base as u64 + BLOCK + half as u64;
        let mut range = [gone, half as u64];
        // SAFETY: UFFDIO_UNREGISTER on the test's own registered mapping.
        assert_eq!(
            unsafe { libc::ioctl(vm.uffd.as_raw_fd(), UFFDIO_UNREGISTER as _, range.as_mut_ptr()) },
            0
        );
        let m = vm.slice();
        let at = BLOCK as usize;
        assert_eq!(m[at + 100], img[at + 100], "the registered half is the image");
        assert_eq!(m[at + half - 1], img[at + half - 1]);
        assert!(
            m[at + half..at + 2 * half].iter().all(|&b| b == 0),
            "the rest is zero pages"
        );
        assert_eq!(m[0], img[0], "other blocks are still served");
        assert_eq!(srv.failed(), None);
    }

    /// A chunked source that records every read (offset, length) the handler makes.
    #[derive(Debug)]
    struct Counting {
        inner: crate::pagesource::ChunkSource<Vec<u8>>,
        reads: Mutex<Vec<(u64, usize)>>,
    }

    impl PageSource for Counting {
        fn len(&self) -> u64 {
            self.inner.len()
        }
        fn read_at(&self, off: u64, dst: &mut [u8]) -> Result<()> {
            self.reads.lock().unwrap().push((off, dst.len()));
            self.inner.read_at(off, dst)
        }
        fn block_size(&self) -> u64 {
            self.inner.block_size()
        }
        fn stored(&self, off: u64) -> bool {
            self.inner.stored(off)
        }
        fn chunk_stats(&self, login: Option<Instant>) -> Option<(crate::pagesource::ChunkTier, ChunkStats)> {
            self.inner.chunk_stats(login)
        }
    }

    const CHUNK: usize = 2 << 20;

    /// Four chunks and a 192 KiB tail: chunk 0 data, chunk 1 all zero (omitted from the
    /// disk tier), chunk 2 alternating 64 KiB zero and data blocks, chunk 3 data, the tail data.
    fn chunked_image() -> (Vec<u8>, Counting) {
        let len = 4 * CHUNK + (192 << 10);
        let b = BLOCK as usize;
        let img: Vec<u8> = (0..len)
            .map(|i| match i / CHUNK {
                1 => 0,
                2 if (i / b).is_multiple_of(2) => 0,
                _ => (i % 251) as u8 + 1,
            })
            .collect();
        let mut out = Vec::new();
        let index = crate::chunks::write_chunks(&img[..], CHUNK as u64, &mut out).unwrap();
        let inner = crate::pagesource::ChunkSource::new(index, out).unwrap();
        assert_eq!(inner.block_size(), CHUNK as u64);
        (
            img,
            Counting {
                inner,
                reads: Mutex::new(Vec::new()),
            },
        )
    }

    /// The disk tier's 2 MiB chunks are served whole: one read and decompression per chunk
    /// however many threads fault into it, a tail clipped to the region, zero runs by zeropage.
    #[test]
    fn serves_whole_chunks_from_a_chunked_source() {
        whole_chunks(4096, false);
    }

    /// The same where the memory begins as Firecracker's does: the chunks are placed as data, zeros too,
    /// and the threads that wait for one, all asleep until it is a huge page, run on.
    #[test]
    fn serves_whole_chunks_as_huge_pages() {
        match crate::thp::Huge::of(std::process::id()) {
            Ok(_) => whole_chunks(0, true),
            Err(why) => crate::logln!("skipped: {why}"),
        }
    }

    fn whole_chunks(past: usize, huge: bool) {
        let (img, src) = chunked_image();
        let len = img.len();
        let Some(vm) = FakeVm::at(past, len) else {
            return;
        };
        let src = Arc::new(src);
        let d = tempfile::tempdir().unwrap();
        let sock = d.path().join("uffd.sock");
        let srv = UffdServer::start(&sock, src.clone(), None, Duration::from_secs(10)).unwrap();
        let _keep = vm.handshake(&sock);
        wait_for(|| srv.connected());
        let base = vm.base as usize;
        std::thread::scope(|s| {
            for k in 0..4 {
                s.spawn(move || {
                    // SAFETY: the mapping outlives the scope.
                    let m = unsafe { std::slice::from_raw_parts(base as *const u8, len) };
                    let mut sum = 0u64;
                    for i in (k * 4096..len).step_by(4 * 4096) {
                        sum += u64::from(m[i]);
                    }
                    sum
                });
            }
        });
        assert!(vm.slice() == &img[..], "guest memory matches the image");
        let reads = src.reads.lock().unwrap().clone();
        let whole: Vec<_> = reads.iter().filter(|(_, n)| *n > 4096).copied().collect();
        // Each chunk read once, whole (the tail clipped to the image), whatever the faults.
        let mut chunks: Vec<_> = whole.clone();
        chunks.sort_unstable();
        assert_eq!(
            chunks,
            [
                (0, CHUNK),
                (CHUNK as u64, CHUNK),
                (2 * CHUNK as u64, CHUNK),
                (3 * CHUNK as u64, CHUNK),
                (4 * CHUNK as u64, 192 << 10)
            ],
            "{reads:?}"
        );
        // Anything else was a fault queued before its block landed: one page each.
        assert!(
            reads.iter().all(|(_, n)| *n == 4096 || *n >= 192 << 10),
            "{reads:?}"
        );
        assert_eq!(src.inner.decoded(), 5, "each chunk loaded once");
        let (_, cs) = src.inner.chunk_stats(None).unwrap();
        assert_eq!(cs.requests, 4, "the zero chunk costs no read");
        // Chunk 1's 32 blocks and chunk 2's 16 zero ones.
        let zeros = if huge { 0 } else { 48 };
        let copied = len as u64 - zeros * BLOCK;
        wait_for(|| srv.stats(None).bytes_copied >= copied);
        let st = srv.stats(None);
        assert_eq!((st.bytes_copied, st.zero_blocks), (copied, zeros), "{st:?}");
        // One that stays on small pages for want of a huge one was served the same way.
        let asked = st.huge_chunks + st.small_chunks;
        assert_eq!(asked, if huge { 4 } else { 0 }, "{st:?}");
        assert!(st.demand_faults >= 5, "{st:?}");
        assert_eq!(srv.failed(), None);
    }

    /// A wake of an image of `n` chunks, each full of its number and one: the handler's server for it,
    /// told that `first` is asked for first.
    fn waking(d: &Path, n: usize, first: First) -> Option<(FakeVm, UffdServer, Arc<Counting>, UnixStream)> {
        let img: Vec<u8> = (0..n * CHUNK).map(|i| (i / CHUNK) as u8 + 1).collect();
        let mut out = Vec::new();
        let index = crate::chunks::write_chunks(&img[..], CHUNK as u64, &mut out).unwrap();
        let src = Arc::new(Counting {
            inner: crate::pagesource::ChunkSource::new(index, out).unwrap(),
            reads: Mutex::new(Vec::new()),
        });
        let vm = FakeVm::at(0, n * CHUNK)?;
        let sock = d.join("uffd.sock");
        let srv = UffdServer::start(&sock, src.clone(), Some(first), Duration::from_secs(10)).unwrap();
        let keep = vm.handshake(&sock);
        Some((vm, srv, src, keep))
    }

    const UNKNOWN: fn() -> First = || First::unknown(CHUNK as u64);

    /// What a server asked for on its last wake is there before it asks; what it was given until it
    /// answered is what its next wake begins with.
    #[test]
    fn a_wake_is_loaded_with_what_the_last_one_asked_for() {
        let d = tempfile::tempdir().unwrap();
        // The second wake leaves out page 1 (and 17, which this image doesn't have, nor page 90).
        let last = UNKNOWN().next(vec![6, 1, 3, 17, 90, 4]);
        let Some((vm, srv, src, _keep)) = waking(d.path(), 8, last.clone()) else {
            return;
        };
        let ahead = || srv.stats(None).disk.unwrap().prefetch.chunks;
        wait_for(|| ahead() == 3);
        assert_eq!(srv.stats(None).demand_faults, 0, "nobody asked");
        for c in [6, 3, 4, 1, 0] {
            assert_eq!(vm.slice()[c * CHUNK + 9], c as u8 + 1);
        }
        let st = srv.stats(None);
        assert_eq!((st.demand_faults, ahead()), (2, 3), "{st:?}");
        assert_eq!(srv.first(), None, "it doesn't answer yet");
        srv.settle();
        assert_eq!(vm.slice()[7 * CHUNK], 8);
        wait_for(|| src.inner.decoded() == 6);
        let next = srv.first().unwrap();
        let mut given: Vec<u64> = next.ahead().collect();
        assert_eq!(
            given.split_off(3),
            [1, 0],
            "asked for in this order, after those loaded ahead"
        );
        given.sort_unstable();
        assert_eq!(given, [3, 4, 6]);
        assert_eq!(srv.failed(), None);
    }

    /// The first wake of a server: each chunk it asks for brings the two after it, until it answers.
    #[test]
    fn a_first_wake_is_loaded_with_what_comes_after_each_fault() {
        let d = tempfile::tempdir().unwrap();
        let Some((vm, srv, src, _keep)) = waking(d.path(), 12, UNKNOWN()) else {
            return;
        };
        assert_eq!(vm.slice()[2 * CHUNK], 3);
        wait_for(|| srv.stats(None).disk.unwrap().prefetch.chunks == 2);
        assert_eq!(vm.slice()[4 * CHUNK], 5);
        assert_eq!(srv.stats(None).demand_faults, 1);
        srv.settle();
        assert_eq!(vm.slice()[8 * CHUNK], 9);
        assert_eq!(srv.stats(None).demand_faults, 2);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(src.inner.decoded(), 4, "nothing comes with it any more");
        assert!(!srv.first().unwrap().is_unknown());
    }

    /// Threads that fault everywhere while the helpers load the same chunks: each is loaded once, and
    /// nobody is left waiting.
    #[test]
    fn faults_and_helpers_load_each_chunk_once() {
        for round in 0..20 {
            let d = tempfile::tempdir().unwrap();
            let last = UNKNOWN().next((0..24).rev().collect());
            let Some((vm, srv, src, _keep)) = waking(d.path(), 24, last) else {
                return;
            };
            let base = vm.base as usize;
            std::thread::scope(|s| {
                for k in 0..4 {
                    s.spawn(move || {
                        // SAFETY: the mapping outlives the scope.
                        let m = unsafe { std::slice::from_raw_parts(base as *const u8, 24 * CHUNK) };
                        for c in (0..24).map(|c| (c * 5 + k * 7) % 24) {
                            assert_eq!(m[c * CHUNK + k * 4096], c as u8 + 1);
                        }
                    });
                }
            });
            assert_eq!(srv.failed(), None);
            let (st, waits) = (srv.stats(None), || {
                srv.shared.counters.samples.lock().unwrap().len()
            });
            wait_for(|| waits() as u64 == st.demand_faults);
            drop(srv);
            assert_eq!(src.inner.decoded(), 24, "round {round}");
        }
    }

    /// A chunk that can't be loaded ahead ends nothing. If the server does ask for it, that ends the
    /// handler.
    #[test]
    fn a_chunk_that_cant_be_read_matters_only_once_it_is_asked_for() {
        let d = tempfile::tempdir().unwrap();
        let img = vec![7u8; 3 * CHUNK];
        let mut out = Vec::new();
        let index = crate::chunks::write_chunks(&img[..], CHUNK as u64, &mut out).unwrap();
        let last = out.len() - 1;
        out[last] ^= 0xFF;
        let src = Arc::new(crate::pagesource::ChunkSource::new(index, out).unwrap());
        let Some(vm) = FakeVm::at(0, img.len()) else {
            return;
        };
        let sock = d.path().join("uffd.sock");
        let first = Some(UNKNOWN().next(vec![0, 2]));
        let srv = UffdServer::start(&sock, src.clone(), first, Duration::from_secs(10)).unwrap();
        let _keep = vm.handshake(&sock);
        let failures = || src.chunk_stats(None).unwrap().1.chunk_failures;
        wait_for(|| srv.served().1 == 1 && failures() == 1);
        assert_eq!(vm.slice()[CHUNK], 7);
        assert_eq!((srv.failed(), srv.cause().is_some()), (None, false));
        let base = vm.base as usize;
        // SAFETY: memory of this test's own mapping; the thread ends before it does.
        let asks = std::thread::spawn(move || unsafe { ((base + 2 * CHUNK) as *const u8).read_volatile() });
        wait_for(|| srv.failed().is_some());
        assert!(srv.failed().unwrap().contains("corrupt"), "{:?}", srv.failed());
        assert!(srv.cause().is_some());
        drop(srv);
        assert_eq!(
            failures(),
            2,
            "once ahead, and once for good when it was asked for"
        );
        // Nobody serves it any more.
        let (uffd, at) = (Uffd { fd: &vm.uffd }, (base + 2 * CHUNK) as u64);
        assert_eq!(uffd.zero(at, 4096), Ok(Fill::Done));
        assert_eq!(asks.join().unwrap(), 0);
    }

    /// A source whose every load waits until `n` have begun. The first `fail` of them fail.
    #[derive(Debug)]
    struct Together {
        inner: Counting,
        n: usize,
        fail: usize,
        begun: Mutex<usize>,
        more: std::sync::Condvar,
    }

    impl Together {
        /// Which one this is, once enough have begun.
        fn begin(&self) -> usize {
            let mut begun = self.begun.lock().unwrap();
            *begun += 1;
            let k = *begun;
            self.more.notify_all();
            let waited = self
                .more
                .wait_timeout_while(begun, Duration::from_secs(10), |b| *b < self.n);
            assert!(!waited.unwrap().1.timed_out(), "not {} at once", self.n);
            k
        }
    }

    impl PageSource for Together {
        fn len(&self) -> u64 {
            self.inner.len()
        }
        fn read_at(&self, off: u64, dst: &mut [u8]) -> Result<()> {
            if self.begin() <= self.fail {
                return Err(PropelError::Internal("on purpose".into()));
            }
            self.inner.read_at(off, dst)
        }
        fn helpers(&self) -> usize {
            3
        }
        fn block_size(&self) -> u64 {
            self.inner.block_size()
        }
        fn stored(&self, off: u64) -> bool {
            self.inner.stored(off)
        }
    }

    /// The server's memory, the handler for it once its helpers are free, and its source.
    fn together(
        d: &Path,
        (n, fail): (usize, usize),
        first: First,
    ) -> Option<(FakeVm, UffdServer, Arc<Together>, UnixStream)> {
        let (img, inner) = chunked_image();
        let src = Arc::new(Together {
            inner,
            n,
            fail,
            begun: Mutex::new(0),
            more: std::sync::Condvar::new(),
        });
        let vm = FakeVm::at(0, img.len())?;
        let sock = d.join("uffd.sock");
        let srv = UffdServer::start(&sock, src.clone(), Some(first), Duration::from_secs(10)).unwrap();
        let keep = vm.handshake(&sock);
        Some((vm, srv, src, keep))
    }

    /// Faults that come together are answered together: the helpers take what they are free for, and the
    /// handler's own thread the rest.
    #[test]
    fn faults_dont_wait_for_each_other() {
        let d = tempfile::tempdir().unwrap();
        // A list, so that no neighbours are loaded: of a page this memory doesn't have.
        let Some((vm, srv, _src, _keep)) = together(d.path(), (4, 0), UNKNOWN().next(vec![90])) else {
            return;
        };
        wait_for(|| srv.shared.ahead.as_ref().unwrap().free() == 3);
        std::thread::scope(|s| {
            // Every chunk that isn't zero.
            for c in [0, 2, 3, 4] {
                let at = c * CHUNK + (64 << 10);
                let m = vm.slice();
                s.spawn(move || assert_eq!(m[at], (at % 251) as u8 + 1));
            }
        });
        assert_eq!(srv.failed(), None);
        assert_eq!(srv.served(), (4, 0));
    }

    /// A server that asks for a chunk while it is loaded ahead waits for that. If it fails, the server
    /// asks again, and that is what counts.
    #[test]
    fn a_fault_whose_chunk_fails_to_be_loaded_ahead_is_served_after_all() {
        let d = tempfile::tempdir().unwrap();
        let Some((vm, srv, src, _keep)) = together(d.path(), (2, 1), UNKNOWN().next(vec![2])) else {
            return;
        };
        wait_for(|| *src.begun.lock().unwrap() == 1);
        std::thread::scope(|s| {
            let at = 2 * CHUNK + (64 << 10);
            let m = vm.slice();
            let asks = s.spawn(move || m[at]);
            wait_for(|| srv.served().0 == 1);
            std::thread::sleep(Duration::from_millis(20));
            assert_eq!(*src.begun.lock().unwrap(), 1, "it is on its way");
            src.begin();
            assert_eq!(asks.join().unwrap(), (at % 251) as u8 + 1);
        });
        assert_eq!(*src.inner.reads.lock().unwrap(), [(2 * CHUNK as u64, CHUNK)]);
        assert_eq!(srv.served(), (2, 0));
        assert_eq!(srv.failed(), None);
    }

    /// The last chunk of the list, taken while the kernel puts every placement off: the server may be
    /// waiting for it, so it is tried until it is there.
    #[test]
    fn a_helper_keeps_at_a_chunk_that_was_put_off() {
        let (img, src) = chunked_image();
        let Some(vm) = FakeVm::at(0, img.len()) else {
            return;
        };
        let (counters, cause) = (Counters::default(), Mutex::new(None));
        let ahead = Ahead::new(UNKNOWN().next(vec![2]));
        let srv = vm.server(&src, &counters, &cause);
        let base = vm.base as usize;
        let n = |c: &AtomicU64| c.load(Ordering::Relaxed);
        std::thread::scope(|s| {
            // Returns once its event was read; until then nothing can be placed.
            // SAFETY: memory of this test's own mapping, which outlives the scope.
            let gives_back = s
                .spawn(move || unsafe { libc::madvise(base as *mut _, BLOCK as usize, libc::MADV_DONTNEED) });
            assert_ne!(poll_in([vm.uffd.as_raw_fd()], None).unwrap()[0], 0);
            let helper = s.spawn(|| help(&srv, &ahead, 0));
            wait_for(|| n(&counters.eagain) >= 3);
            assert_eq!(n(&counters.ahead), 0);
            assert!(read_events(srv.uffd.fd, &mut Vec::new()).unwrap());
            assert_eq!(gives_back.join().unwrap(), 0);
            wait_for(|| n(&counters.ahead) == 1);
            drop(StopOnDrop(&ahead));
            assert_eq!(helper.join().unwrap(), Ok(()));
        });
        assert_eq!(n(&counters.ahead), 1);
        assert!(vm.slice()[2 * CHUNK..3 * CHUNK] == img[2 * CHUNK..3 * CHUNK]);
    }

    /// A handler that panics ends, its waiting helpers with it, and says so.
    #[test]
    fn a_handler_that_panics_ends_with_its_helpers() {
        #[derive(Debug)]
        struct Panics;
        impl PageSource for Panics {
            fn read_at(&self, _: u64, _: &mut [u8]) -> Result<()> {
                panic!("on purpose")
            }
            fn len(&self) -> u64 {
                2 * CHUNK as u64
            }
        }
        let d = tempfile::tempdir().unwrap();
        let Some(vm) = FakeVm::at(0, 2 * CHUNK) else {
            return;
        };
        let sock = d.path().join("uffd.sock");
        let srv =
            UffdServer::start(&sock, Arc::new(Panics), Some(UNKNOWN()), Duration::from_secs(10)).unwrap();
        let _keep = vm.handshake(&sock);
        let base = vm.base as usize;
        // SAFETY: memory of this test's own mapping; the thread ends before it does.
        let asks = std::thread::spawn(move || unsafe { (base as *const u8).read_volatile() });
        wait_for(|| srv.failed().is_some());
        assert!(
            srv.failed().unwrap().contains("the handler panicked"),
            "{:?}",
            srv.failed()
        );
        drop(srv);
        // Nobody serves it any more.
        let uffd = Uffd { fd: &vm.uffd };
        assert_eq!(uffd.zero(base as u64, 4096), Ok(Fill::Done));
        assert_eq!(asks.join().unwrap(), 0);
    }

    /// Chunks reach the guest as huge pages, whatever mix of zeros and data they hold: on 4 KiB
    /// ones a woken server under nested KVM needed minutes for what its next hibernate asks of it.
    #[test]
    fn whole_chunks_become_huge_pages() {
        let (img, src) = chunked_image();
        become_huge(&img, &src);
        // So do the blocks of a hot file, for a guest that is slow on small pages.
        let d = tempfile::tempdir().unwrap();
        let hot = d.path().join("hot.mem");
        std::fs::write(&hot, &img).unwrap();
        become_huge(&img, &MappedFile::open(&hot).unwrap().in_blocks_of(HUGE));
    }

    fn become_huge(img: &[u8], src: &dyn PageSource) {
        let shared = Arc::new(Shared::default());
        let s = shared.clone();
        let me = match Handover::of("test", std::process::id(), Arc::default(), move || {
            s.counters.became_huge();
        }) {
            Ok(h) => h,
            Err(why) => return crate::logln!("skipped: {why}"),
        };
        let Some(vm) = FakeVm::at(0, img.len()) else {
            return;
        };
        let counters = &shared.counters;
        let mut srv = vm.server(src, counters, &shared.cause);
        srv.huge = Some(me);
        let base = vm.base as u64;
        // Chunk 0 holds a page already: a fault served before.
        assert_eq!(
            srv.uffd.copy(base + 7 * 4096, &img[7 * 4096..8 * 4096], false),
            Ok(Fill::Done)
        );
        for c in 0..5 {
            assert_eq!(
                srv.serve(base + c * HUGE + 4096, &mut Kept::default()),
                Ok(Served::Yes),
                "chunk {c}"
            );
        }
        assert!(vm.slice() == img, "guest memory matches the image");
        let n = |c: &AtomicU64| c.load(Ordering::Relaxed);
        // One that missed is made one a little later.
        let t = Instant::now();
        while n(&counters.small) > 0 && t.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            (n(&counters.huge), n(&counters.small)),
            (4, 0),
            "the tail is no whole chunk"
        );
        assert_eq!(crate::testkit::huge_bytes(base), 4 * HUGE);
        assert!(vm.slice() == img, "and still does");
    }

    /// A chunk that can't become a huge page is served all the same, as data, for it to be made one later.
    #[test]
    fn a_chunk_that_cant_become_a_huge_page_is_served_on_small_ones() {
        let (img, src) = chunked_image();
        let Some(vm) = FakeVm::at(0, img.len()) else {
            return;
        };
        // A process that is gone by the time its memory should change.
        let mut child = std::process::Command::new("sleep").arg("60").spawn().unwrap();
        let gone = Handover::of("test", child.id(), Arc::default(), || {
            panic!("nothing became one")
        });
        child.kill().unwrap();
        child.wait().unwrap();
        let gone = match gone {
            Ok(h) => h,
            Err(why) => return crate::logln!("skipped: {why}"),
        };
        let (counters, cause) = (Counters::default(), Mutex::new(None));
        let mut srv = vm.server(&src, &counters, &cause);
        srv.huge = Some(gone);
        let n = |c: &AtomicU64| c.load(Ordering::Relaxed);
        for c in 0..4 {
            assert_eq!(
                srv.serve(vm.base as u64 + c * HUGE, &mut Kept::default()),
                Ok(Served::Yes),
                "chunk {c}"
            );
        }
        assert_eq!(n(&counters.bytes_zeroed), 0);
        assert_eq!(
            srv.serve(vm.base as u64 + 4 * HUGE, &mut Kept::default()),
            Ok(Served::Yes),
            "the tail"
        );
        assert!(vm.slice() == &img[..], "guest memory matches the image");
        assert_eq!((n(&counters.huge), n(&counters.small)), (0, 4));
    }

    /// A 2 MiB block with pages already present (here placed by hand, as another vCPU's fault
    /// would) is resumed past each one, copy and zeropage alike; a later fault in a served block
    /// reads and tries just its page.
    #[test]
    fn a_whole_chunk_resumes_past_present_pages_and_a_stale_fault_costs_one_page() {
        let (img, src) = chunked_image();
        let len = img.len();
        let Some(vm) = FakeVm::new(len) else { return };
        let (counters, cause) = (Counters::default(), Mutex::new(None));
        let srv = vm.server(&src, &counters, &cause);
        let marker = vec![0xEEu8; 4096];
        // A present page in the middle of data chunk 0 and of zero chunk 1.
        let (p0, p1) = (
            vm.base as u64 + 5 * 4096,
            vm.base as u64 + CHUNK as u64 + 9 * 4096,
        );
        assert_eq!(srv.uffd.copy(p0, &marker, false), Ok(Fill::Done));
        assert_eq!(srv.uffd.copy(p1, &marker, false), Ok(Fill::Done));
        assert_eq!(srv.sizes, [CHUNK as u64]);
        let at = |srv: &Server<'_>| -> Vec<u8> {
            srv.blocks[0].iter().map(|b| b.load(Ordering::SeqCst)).collect()
        };
        assert_eq!(at(&srv), [MISSING; 5]);
        let mut kept = Kept::default();
        for c in 0..5u64 {
            let fault = vm.base as u64 + c * CHUNK as u64 + 3 * 4096 + 17;
            assert_eq!(srv.serve(fault, &mut kept), Ok(Served::Yes), "chunk {c}");
        }
        assert_eq!(at(&srv), [HERE; 5]);
        assert_eq!(counters.eexist.load(Ordering::Relaxed), 2);
        let mut want = img.clone();
        want[5 * 4096..6 * 4096].fill(0xEE);
        want[CHUNK + 9 * 4096..CHUNK + 10 * 4096].fill(0xEE);
        assert!(
            vm.slice() == &want[..],
            "the present pages are kept, the rest served"
        );
        assert_eq!(src.reads.lock().unwrap().len(), 5);
        // A fault left over in a served block: only woken, and served its page if it comes again.
        assert_eq!(
            srv.serve(vm.base as u64 + 2 * CHUNK as u64 + 100, &mut kept),
            Ok(Served::Yes)
        );
        assert_eq!(src.reads.lock().unwrap().len(), 5);
        assert_eq!(counters.eexist.load(Ordering::Relaxed), 3);
        assert_eq!(
            srv.serve(vm.base as u64 + 2 * CHUNK as u64 + 100, &mut kept),
            Ok(Served::Yes)
        );
        assert_eq!(src.reads.lock().unwrap().last(), Some(&(2 * CHUNK as u64, 4096)));
        assert_eq!(counters.eexist.load(Ordering::Relaxed), 4);
        assert!(
            srv.serve(vm.base as u64 + len as u64, &mut kept)
                .unwrap_err()
                .contains("outside")
        );
    }

    /// A source that fails its reads names its error for the supervisor.
    #[test]
    fn a_failed_chunk_read_is_recorded_as_the_cause() {
        let (img, _) = chunked_image();
        let mut out = Vec::new();
        let index = crate::chunks::write_chunks(&img[..], CHUNK as u64, &mut out).unwrap();
        out[10] ^= 0xFF;
        let src = crate::pagesource::ChunkSource::new(index, out).unwrap();
        let Some(vm) = FakeVm::new(img.len()) else { return };
        let (counters, cause) = (Counters::default(), Mutex::new(None));
        let srv = vm.server(&src, &counters, &cause);
        let e = srv.serve(vm.base as u64, &mut Kept::default()).unwrap_err();
        assert!(e.contains("corrupt"), "{e}");
        assert!(cause.lock().unwrap().is_some());
        assert_eq!(
            srv.blocks[0][0].load(Ordering::SeqCst),
            MISSING,
            "it can be tried again"
        );
    }

    #[test]
    fn a_missing_handshake_fails_and_a_stop_ends_the_wait() {
        let d = tempfile::tempdir().unwrap();
        let mem = d.path().join("m");
        std::fs::write(&mem, vec![1u8; 4096]).unwrap();
        let src: Arc<dyn PageSource> = Arc::new(MappedFile::open(&mem).unwrap());
        let srv = UffdServer::start(
            &d.path().join("a.sock"),
            src.clone(),
            None,
            Duration::from_millis(50),
        )
        .unwrap();
        wait_for(|| srv.failed().is_some());
        assert!(srv.failed().unwrap().contains("never connected"));
        // Dropping a server still waiting returns promptly.
        let t = Instant::now();
        drop(
            UffdServer::start(
                &d.path().join("b.sock"),
                src.clone(),
                None,
                Duration::from_secs(60),
            )
            .unwrap(),
        );
        assert!(t.elapsed() < Duration::from_secs(5));
        // A connection that sends garbage fails the handshake.
        let p = d.path().join("c.sock");
        let srv = UffdServer::start(&p, src.clone(), None, Duration::from_secs(10)).unwrap();
        let mut s = UnixStream::connect(&p).unwrap();
        s.write_all(b"{\"not\":\"regions\"}").unwrap();
        wait_for(|| srv.failed().is_some());
        assert!(srv.failed().unwrap().contains("handshake"), "{:?}", srv.failed());
        // Valid regions without a descriptor.
        let p = d.path().join("d.sock");
        let srv = UffdServer::start(&p, src, None, Duration::from_secs(10)).unwrap();
        let mut s = UnixStream::connect(&p).unwrap();
        s.write_all(br#"[{"base_host_virt_addr":4096,"size":4096,"offset":0,"page_size":4096}]"#)
            .unwrap();
        wait_for(|| srv.failed().is_some());
        assert!(
            srv.failed().unwrap().contains("no userfaultfd"),
            "{:?}",
            srv.failed()
        );
        drop(s);
    }
}
