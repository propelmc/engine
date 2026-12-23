//! The handler's Linux half: the handshake socket, the event loop and the ioctls. See the parent
//! module for the protocol.

use super::{
    BLOCK, Event, HUGE, MADV_COLLAPSE, MAX_SAMPLES, MSG_BYTES, Region, UFFDIO_COPY,
    UFFDIO_COPY_MODE_DONTWAKE, UFFDIO_UNREGISTER, UFFDIO_WAKE, UFFDIO_ZEROPAGE, block_size, decode,
    parse_regions, percentiles, runs,
};
use crate::pagesource::PageSource;
use crate::{PropelError, Result};
use propel_proto::api::UffdStats;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
    /// 2 MiB blocks served as one huge page, and those that were to be one and stayed on small ones.
    huge: AtomicU64,
    small: AtomicU64,
    samples: Mutex<Vec<u32>>,
}

/// What the serving thread shares with its owner.
#[derive(Debug, Default)]
struct Shared {
    counters: Counters,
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
    /// dropped.
    pub fn start(
        path: &Path,
        source: Arc<dyn PageSource>,
        handshake_timeout: Duration,
    ) -> Result<UffdServer> {
        let _ = std::fs::remove_file(path);
        let listener = UnixListener::bind(path).map_err(|e| PropelError::io("bind", path, e))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| PropelError::io("configure", path, e))?;
        let (stop_rx, stop_tx) = pipe().map_err(PropelError::internal)?;
        let shared = Arc::new(Shared::default());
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

    /// Demand faults so far (cheap: no percentiles).
    pub fn demand_faults(&self) -> u64 {
        self.shared.counters.demand_faults.load(Ordering::Relaxed)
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
        super::with_chunks(s, self.source.chunk_stats(login))
    }
}

impl Drop for UffdServer {
    fn drop(&mut self) {
        // SAFETY: a one-byte write to our own pipe; it can't block (O_NONBLOCK).
        unsafe { libc::write(self.stop.as_raw_fd(), [1u8].as_ptr().cast(), 1) };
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

/// Blocks in a row that couldn't become huge pages, after which no further one is tried.
const MAX_MISSES: u32 = 8;
/// The time all such attempts of one wake may take: the guest waits meanwhile, and gains nothing.
const MISSES_MAX: Duration = Duration::from_millis(250);
/// What a huge page is here, in bytes: not everywhere the 2 MiB of [`HUGE`] (aarch64 with pages of
/// 16 KiB: 32 MiB). A kernel without them has no such file.
const PMD_SIZE: &str = "/sys/kernel/mm/transparent_hugepage/hpage_pmd_size";

/// Makes 2 MiB blocks of Firecracker's memory huge pages, through its pidfd, as long as that works.
#[derive(Debug)]
struct Huge {
    pidfd: OwnedFd,
    /// Misses since the last block that became one.
    missed: u32,
    /// What all misses so far took.
    lost: Duration,
}

impl Huge {
    /// For the process `pid`, or why there can be none: the kernel (Linux 6.1 is the first that can),
    /// its huge pages' size, the rights this process has over that one.
    fn of(pid: u32) -> std::result::Result<Huge, String> {
        let size = std::fs::read_to_string(PMD_SIZE).map_err(|e| format!("{PMD_SIZE}: {e}"))?;
        if size.trim() != HUGE.to_string() {
            return Err(format!("a huge page is {} bytes here", size.trim()));
        }
        // SAFETY: pidfd_open takes a pid and flags, and returns an fd we then own.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) } as RawFd;
        if fd < 0 {
            return Err(format!("pidfd_open: {}", io::Error::last_os_error()));
        }
        let huge = Huge {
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

    /// Makes the [`HUGE`] bytes at `at` one huge page. Every page of them must be there: in memory
    /// registered with userfaultfd the kernel takes no hole, nor its shared zero page, for zeros.
    /// `false`: they stay on small pages, for want of a free huge one or because one of theirs is in
    /// use elsewhere just now.
    fn collapse(&mut self, at: u64) -> bool {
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

    /// Whether to leave it: where no huge page is free, each miss first has the kernel look for one.
    fn hopeless(&self) -> bool {
        self.missed >= MAX_MISSES || self.lost >= MISSES_MAX
    }
}

/// Outcome of serving one fault.
#[derive(Debug, PartialEq, Eq)]
enum Served {
    Yes,
    Again,
    Gone,
}

struct Server<'a> {
    uffd: Uffd<'a>,
    regions: Vec<Region>,
    /// Per region, which of its blocks were served whole (one bit per block).
    served: Vec<Vec<u64>>,
    /// The block a fault is served as ([`block_size`] of the source's and the region's page).
    blocks: Vec<u64>,
    source: &'a dyn PageSource,
    counters: &'a Counters,
    cause: &'a Mutex<Option<PropelError>>,
    buf: Vec<u8>,
    /// Serves whole 2 MiB blocks as huge pages; `None` where it can't.
    huge: Option<Huge>,
}

impl<'a> Server<'a> {
    fn new(
        uffd: Uffd<'a>,
        regions: Vec<Region>,
        source: &'a dyn PageSource,
        counters: &'a Counters,
        cause: &'a Mutex<Option<PropelError>>,
    ) -> Server<'a> {
        let blocks: Vec<u64> = regions
            .iter()
            .map(|r| block_size(source.block_size(), r.page_size))
            .collect();
        let served = regions
            .iter()
            .zip(&blocks)
            .map(|(r, &b)| vec![0u64; r.block_index(r.base_host_virt_addr, b).1.div_ceil(64)])
            .collect();
        let max = blocks.iter().copied().max().unwrap_or(BLOCK);
        Server {
            uffd,
            regions,
            served,
            blocks,
            source,
            counters,
            cause,
            buf: Vec::with_capacity(max as usize),
            huge: None,
        }
    }

    fn serve(&mut self, addr: u64) -> std::result::Result<Served, String> {
        let i = self
            .regions
            .iter()
            .position(|r| r.contains(addr))
            .ok_or_else(|| format!("fault at {addr:#x} outside every guest region"))?;
        let r = self.regions[i];
        let (bit, _) = r.block_index(addr, self.blocks[i]);
        let whole = self.served[i][bit / 64] & (1 << (bit % 64)) == 0;
        // A fault in a block already served was queued before the copy woke its thread: serve
        // its one page (normally `EEXIST`, then a wake), never the whole block again.
        let block = if whole { self.blocks[i] } else { r.page_size };
        let (dst, len, src_off) = r.block_for(addr, block);
        let n = len as usize;
        let data: &[u8] = match self.source.mapped(src_off, n) {
            Some(d) => d,
            None => {
                self.buf.resize(n, 0);
                if let Err(e) = self.source.read_at(src_off, &mut self.buf[..n]) {
                    let why = e.to_string();
                    *self.cause.lock().unwrap_or_else(PoisonError::into_inner) = Some(e);
                    return Err(why);
                }
                &self.buf[..n]
            }
        };
        let mut existed = false;
        // A whole 2 MiB block becomes one huge page before the guest sees it: all of it placed as
        // data (zeros too), nobody woken, collapsed, then everyone woken.
        let huge = whole && len == HUGE && dst.is_multiple_of(HUGE) && self.huge.is_some();
        let parts = match huge {
            true => vec![(0, n, false)],
            false => runs(data, r.page_size),
        };
        for (off, n, zero) in parts {
            let run = &data[off..off + n];
            match fill_run(
                &self.uffd,
                self.counters,
                &r,
                dst + off as u64,
                run,
                match (zero, huge) {
                    (true, _) => Place::Zeros,
                    (false, true) => Place::Held,
                    (false, false) => Place::Data,
                },
                &mut existed,
            )? {
                Served::Yes => {}
                other => return Ok(other),
            }
        }
        if huge && let Some(h) = &mut self.huge {
            let c = self.counters;
            let count = if h.collapse(dst) { &c.huge } else { &c.small };
            count.fetch_add(1, Ordering::Relaxed);
            let _ = self.uffd.range_op(UFFDIO_WAKE, dst, len);
            if h.hopeless() {
                crate::logln!(
                    "uffd: too few free huge pages: {} chunks became one, {} didn't ({:.0} ms lost); the rest stay \
                     on 4 KiB pages",
                    c.huge.load(Ordering::Relaxed),
                    c.small.load(Ordering::Relaxed),
                    crate::boot::ms(h.lost)
                );
                self.huge = None;
            }
        }
        if existed {
            self.counters.eexist.fetch_add(1, Ordering::Relaxed);
            // The faulting page may be one that was present: make sure its thread runs.
            let _ = self.uffd.range_op(UFFDIO_WAKE, r.page_of(addr), r.page_size);
        }
        if whole {
            self.served[i][bit / 64] |= 1 << (bit % 64);
        }
        Ok(Served::Yes)
    }

    /// A `UFFD_EVENT_REMOVE` (only a balloon causes one): the range stops being served, so a
    /// later fault there gets a fresh zero page from the kernel, as the guest expects.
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

/// The thread: handshake, then the event loop. `Ok` only for a requested stop: every other end
/// (Firecracker's memory gone, the uffd closed, a fatal error) is an `Err` naming it.
fn serve(
    listener: &UnixListener,
    stop: &OwnedFd,
    source: &dyn PageSource,
    shared: &Shared,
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
    if srv.blocks.contains(&HUGE) {
        match Huge::of(pid) {
            Ok(h) => srv.huge = Some(h),
            Err(why) => crate::logln!("uffd: the guest stays on 4 KiB pages: {why}"),
        }
    }
    let mut pending: Vec<(u64, Instant)> = Vec::new();
    let mut retry: Vec<(u64, Instant)> = Vec::new();
    let mut events = Vec::new();
    loop {
        let wait = if pending.is_empty() { None } else { Some(RETRY) };
        let ready =
            poll_in([uffd_fd.as_raw_fd(), stop.as_raw_fd()], wait).map_err(|e| format!("poll: {e}"))?;
        if ready[1] != 0 {
            return Ok(());
        }
        if ready[0] & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            return Err(format!(
                "the userfaultfd reported an error (poll revents {:#x})",
                ready[0]
            ));
        }
        let t = Instant::now();
        events.clear();
        if !read_events(&uffd_fd, &mut events)? {
            return Err("the userfaultfd closed".into());
        }
        // Removes first: until they are read, every ioctl answers EAGAIN.
        for e in &events {
            match *e {
                Event::Remove { start, end } => srv.remove(start, end),
                Event::Pagefault { addr, .. } => {
                    shared.counters.demand_faults.fetch_add(1, Ordering::Relaxed);
                    pending.push((addr, t));
                }
                Event::Other(_) => {}
            }
        }
        for (addr, since) in pending.drain(..) {
            match srv.serve(addr)? {
                Served::Yes => {
                    let mut s = shared
                        .counters
                        .samples
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    if s.len() < MAX_SAMPLES {
                        s.push(since.elapsed().as_micros().min(u128::from(u32::MAX)) as u32);
                    }
                }
                Served::Again => {
                    shared.counters.eagain.fetch_add(1, Ordering::Relaxed);
                    retry.push((addr, since));
                }
                Served::Gone => return Err("Firecracker's memory is gone (its VM exited)".into()),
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
        let srv = UffdServer::start(&sock, source, Duration::from_secs(10)).unwrap();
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
        let srv = UffdServer::start(&sock, source, Duration::from_secs(10)).unwrap();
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
        inner: crate::pagesource::ChunkSource<std::io::Cursor<Vec<u8>>>,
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
        let inner = crate::pagesource::ChunkSource::new(index, std::io::Cursor::new(out)).unwrap();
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
        match Huge::of(std::process::id()) {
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
        let srv = UffdServer::start(&sock, src.clone(), Duration::from_secs(10)).unwrap();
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

    /// `AnonHugePages` of the mapping that holds `at`, in bytes.
    fn huge_bytes(at: u64) -> u64 {
        let smaps = std::fs::read_to_string("/proc/self/smaps").unwrap();
        let mut inside = false;
        for l in smaps.lines() {
            let range = l.split(' ').next().and_then(|r| r.split_once('-'));
            if let Some((a, b)) = range
                && let (Ok(a), Ok(b)) = (u64::from_str_radix(a, 16), u64::from_str_radix(b, 16))
            {
                inside = (a..b).contains(&at);
            } else if inside && let Some(v) = l.strip_prefix("AnonHugePages:") {
                return v.trim().trim_end_matches(" kB").parse::<u64>().unwrap() << 10;
            }
        }
        panic!("{at:#x} is in no mapping");
    }

    /// Chunks reach the guest as huge pages, whatever mix of zeros and data they hold: on 4 KiB
    /// ones a woken server under nested KVM needed minutes for what its next hibernate asks of it.
    #[test]
    fn whole_chunks_become_huge_pages() {
        let me = match Huge::of(std::process::id()) {
            Ok(h) => h,
            Err(why) => return crate::logln!("skipped: {why}"),
        };
        let (img, src) = chunked_image();
        let Some(vm) = FakeVm::at(0, img.len()) else {
            return;
        };
        let (counters, cause) = (Counters::default(), Mutex::new(None));
        let mut srv = vm.server(&src, &counters, &cause);
        srv.huge = Some(me);
        let base = vm.base as u64;
        // Chunk 0 holds a page already: a fault served before.
        assert_eq!(
            srv.uffd.copy(base + 7 * 4096, &img[7 * 4096..8 * 4096], false),
            Ok(Fill::Done)
        );
        for c in 0..5 {
            assert_eq!(srv.serve(base + c * HUGE + 4096), Ok(Served::Yes), "chunk {c}");
        }
        assert!(vm.slice() == &img[..], "guest memory matches the image");
        let n = |c: &AtomicU64| c.load(Ordering::Relaxed);
        assert_eq!(
            (n(&counters.huge), n(&counters.small)),
            (4, 0),
            "the tail is no whole chunk"
        );
        assert_eq!(huge_bytes(base), 4 * HUGE);
    }

    /// Where a chunk can't become a huge page it is served all the same, and once that is given up the
    /// ones after it as before: their zeros as the kernel's zero page.
    #[test]
    fn a_chunk_that_cant_become_a_huge_page_is_served_on_small_ones() {
        let (img, src) = chunked_image();
        let Some(vm) = FakeVm::at(0, img.len()) else {
            return;
        };
        // A process that is gone by the time its memory should change.
        let mut child = std::process::Command::new("sleep").arg("60").spawn().unwrap();
        let gone = Huge::of(child.id());
        child.kill().unwrap();
        child.wait().unwrap();
        let mut gone = match gone {
            Ok(h) => h,
            Err(why) => return crate::logln!("skipped: {why}"),
        };
        gone.missed = MAX_MISSES - 3;
        let (counters, cause) = (Counters::default(), Mutex::new(None));
        let mut srv = vm.server(&src, &counters, &cause);
        srv.huge = Some(gone);
        let n = |c: &AtomicU64| c.load(Ordering::Relaxed);
        for c in 0..5 {
            assert_eq!(srv.serve(vm.base as u64 + c * HUGE), Ok(Served::Yes), "chunk {c}");
            assert_eq!(srv.huge.is_some(), c < 2, "the third miss is the last");
            assert_eq!(n(&counters.bytes_zeroed), 0, "chunk {c}");
        }
        assert!(vm.slice() == &img[..], "guest memory matches the image");
        assert_eq!((n(&counters.huge), n(&counters.small)), (0, 3));
    }

    #[test]
    fn huge_pages_are_given_up_after_misses_in_a_row_or_too_long() {
        assert!(
            Huge::of(0).unwrap_err().contains("pidfd_open") || !Path::new(PMD_SIZE).exists(),
            "no such process"
        );
        let huge = |missed, lost| Huge {
            pidfd: pipe().unwrap().0,
            missed,
            lost,
        };
        assert!(!huge(MAX_MISSES - 1, Duration::ZERO).hopeless());
        assert!(huge(MAX_MISSES, Duration::ZERO).hopeless());
        assert!(
            huge(0, MISSES_MAX).hopeless(),
            "a hit in between brings no time back"
        );
        // A pipe is no process: a miss, whose time counts.
        let mut h = huge(0, Duration::ZERO);
        assert!(!h.collapse(0) && h.missed == 1 && h.lost > Duration::ZERO);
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
        let mut srv = vm.server(&src, &counters, &cause);
        let marker = vec![0xEEu8; 4096];
        // A present page in the middle of data chunk 0 and of zero chunk 1.
        let (p0, p1) = (
            vm.base as u64 + 5 * 4096,
            vm.base as u64 + CHUNK as u64 + 9 * 4096,
        );
        assert_eq!(srv.uffd.copy(p0, &marker, false), Ok(Fill::Done));
        assert_eq!(srv.uffd.copy(p1, &marker, false), Ok(Fill::Done));
        assert_eq!(srv.blocks, [CHUNK as u64]);
        assert_eq!(srv.served, [vec![0u64; 1]], "5 blocks, one word");
        for c in 0..5u64 {
            let fault = vm.base as u64 + c * CHUNK as u64 + 3 * 4096 + 17;
            assert_eq!(srv.serve(fault), Ok(Served::Yes), "chunk {c}");
        }
        assert_eq!(srv.served[0][0], 0b1_1111);
        assert_eq!(counters.eexist.load(Ordering::Relaxed), 2);
        let mut want = img.clone();
        want[5 * 4096..6 * 4096].fill(0xEE);
        want[CHUNK + 9 * 4096..CHUNK + 10 * 4096].fill(0xEE);
        assert!(
            vm.slice() == &want[..],
            "the present pages are kept, the rest served"
        );
        assert_eq!(src.reads.lock().unwrap().len(), 5);
        // A fault left over in a served block: its page alone, which exists (then a wake).
        assert_eq!(
            srv.serve(vm.base as u64 + 2 * CHUNK as u64 + 100),
            Ok(Served::Yes)
        );
        assert_eq!(src.reads.lock().unwrap().last(), Some(&(2 * CHUNK as u64, 4096)));
        assert_eq!(counters.eexist.load(Ordering::Relaxed), 3);
        assert!(
            srv.serve(vm.base as u64 + len as u64)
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
        let src = crate::pagesource::ChunkSource::new(index, std::io::Cursor::new(out)).unwrap();
        let Some(vm) = FakeVm::new(img.len()) else { return };
        let (counters, cause) = (Counters::default(), Mutex::new(None));
        let mut srv = vm.server(&src, &counters, &cause);
        let e = srv.serve(vm.base as u64).unwrap_err();
        assert!(e.contains("corrupt"), "{e}");
        assert!(cause.lock().unwrap().is_some());
        assert_eq!(srv.served[0][0], 0, "nothing marked served");
    }

    #[test]
    fn a_missing_handshake_fails_and_a_stop_ends_the_wait() {
        let d = tempfile::tempdir().unwrap();
        let mem = d.path().join("m");
        std::fs::write(&mem, vec![1u8; 4096]).unwrap();
        let src: Arc<dyn PageSource> = Arc::new(MappedFile::open(&mem).unwrap());
        let srv =
            UffdServer::start(&d.path().join("a.sock"), src.clone(), Duration::from_millis(50)).unwrap();
        wait_for(|| srv.failed().is_some());
        assert!(srv.failed().unwrap().contains("never connected"));
        // Dropping a server still waiting returns promptly.
        let t = Instant::now();
        drop(UffdServer::start(&d.path().join("b.sock"), src.clone(), Duration::from_secs(60)).unwrap());
        assert!(t.elapsed() < Duration::from_secs(5));
        // A connection that sends garbage fails the handshake.
        let p = d.path().join("c.sock");
        let srv = UffdServer::start(&p, src.clone(), Duration::from_secs(10)).unwrap();
        let mut s = UnixStream::connect(&p).unwrap();
        s.write_all(b"{\"not\":\"regions\"}").unwrap();
        wait_for(|| srv.failed().is_some());
        assert!(srv.failed().unwrap().contains("handshake"), "{:?}", srv.failed());
        // Valid regions without a descriptor.
        let p = d.path().join("d.sock");
        let srv = UffdServer::start(&p, src, Duration::from_secs(10)).unwrap();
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
