//! Where a restore's guest memory comes from (spec §6.3): the native UFFD handler reads every
//! page it serves through a [`PageSource`], so the backing store is interchangeable behind it.
//!
//! - [`MappedFile`] (v0.1): the snapshot's hot file (tmpfs or hugetlbfs), mapped read-only, so a
//!   fault is one `UFFDIO_COPY` straight out of the mapping.
//! - [`ChunkSource`]: the disk tier (`propel.chunks/v1`: per-2 MiB zstd-1 frames, zero pages
//!   omitted, per-chunk sha256) read in place. It is the v0.2 `LocalCompressedChunks` seam, and
//!   `RemoteChunks` (object storage, Range GETs over the same format) plugs in next to it. A block of it is
//!   a request or several, so it says how many threads may load at once ([`PageSource::helpers`]), and asks
//!   before each request whether the block is still wanted ([`PageSource::read_while`]).

use crate::chunks::{ChunkIndex, FrameDecoder};
use crate::fsx::ReadAt;
use crate::{PropelError, Result};
use propel_proto::api::ChunkStats;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// Which chunked tier a source pages from (`uffd.disk` or `uffd.remote`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkTier {
    Disk,
    Remote,
}

/// A guest memory image, read at byte offsets.
pub trait PageSource: Send + Sync + std::fmt::Debug {
    /// The image's length in bytes.
    fn len(&self) -> u64;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Fills `dst` with the bytes at `off..off + dst.len()`, which must lie within [`Self::len`].
    fn read_at(&self, off: u64, dst: &mut [u8]) -> Result<()>;

    /// [`Self::read_at`] for as long as the block is wanted: a source that may take several requests for it
    /// asks `wanted` before each. `false`: it wasn't any more, and `dst` is as it may be. `ahead`: the guest
    /// doesn't wait for the block yet ([`Self::guest_waits`]).
    fn read_while(&self, off: u64, dst: &mut [u8], _ahead: bool, _wanted: &dyn Fn() -> bool) -> Result<bool> {
        self.read_at(off, dst).map(|()| true)
    }

    /// The guest waits for the block at `off` by now, which is being read ahead. The source may hear of it
    /// more than once: whoever reads it says so again when asked whether it is `wanted`.
    fn guest_waits(&self, _off: u64) {}

    /// The bytes at `off..off + len` without a copy, when the source lives in memory.
    fn mapped(&self, _off: u64, _len: usize) -> Option<&[u8]> {
        None
    }

    /// How much the UFFD handler serves per fault (aligned in the image): [`BLOCK`] for a
    /// mapped file, whose reads cost nothing, unless the guest is to have huge pages
    /// ([`MappedFile::in_blocks_of`]); a chunked source's whole page, which it verifies
    /// and decompresses at once anyway, so each chunk is loaded once per restore rather than
    /// once per 64 KiB.
    ///
    /// [`BLOCK`]: crate::uffd::BLOCK
    fn block_size(&self) -> u64 {
        crate::uffd::BLOCK
    }

    /// Whether the source holds anything for the block at `off`: `false` for one it knows to be all zero.
    fn stored(&self, _off: u64) -> bool {
        true
    }

    /// How many threads may load blocks ahead of the guest just now, and, with one more, how many of its
    /// faults may be answered at once ([`crate::uffd::ahead`]). As many begin as it says at the handshake,
    /// and one that is too many before a block ends for good: if it says more later, nobody comes back.
    ///
    /// Unless the source knows better, as many as are of use where loading is work for a CPU: three are as
    /// fast as seven, as each huge page is made with Firecracker's address space to itself.
    fn helpers(&self) -> usize {
        spare_cpus().min(3)
    }

    /// Whether whoever loads a block mostly waits for a network. Then the guest's faults are shared among the
    /// helpers. Where loading is work for a CPU instead, the thread that reads a fault is the quickest to
    /// answer it: to wake another one for it takes longer the busier the CPUs are, and a wake keeps them all
    /// busy (on 4 CPUs it took 50 of 600 ms).
    fn over_network(&self) -> bool {
        false
    }

    /// How many blocks after one that the guest asked for are loaded with it, while nothing is known about
    /// what it asks for ([`crate::uffd::ahead`]).
    fn brings(&self) -> u64 {
        crate::uffd::ahead::NEXT
    }

    /// The guest answers: from now on it isn't one that starts.
    fn settled(&self) {}

    /// A chunked source's paging counters, `bytes_before_login` cut at `login` (when the first
    /// player joined); `None` for a mapped file.
    fn chunk_stats(&self, _login: Option<Instant>) -> Option<(ChunkTier, ChunkStats)> {
        None
    }
}

/// The CPUs there are for this process beside one for a guest.
fn spare_cpus() -> usize {
    // Asked for before each block, and to count them is a system call and more.
    static SPARE: OnceLock<usize> = OnceLock::new();
    *SPARE.get_or_init(|| crate::chunks::threads_for(usize::MAX, u64::MAX) - 1)
}

/// The servers that are starting from a file in memory at the moment ([`MappedFile::for_a_start`]).
static STARTING: AtomicUsize = AtomicUsize::new(0);

/// One of [`STARTING`], for as long as it lives.
#[derive(Debug)]
struct Starting;

impl Starting {
    fn new() -> Starting {
        STARTING.fetch_add(1, Ordering::Relaxed);
        Starting
    }
}

impl Drop for Starting {
    fn drop(&mut self) {
        STARTING.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Whether each of so many servers that start at once can have a helper on a CPU of its own.
fn one_each(starting: usize, spare_cpus: usize) -> bool {
    starting.max(1) <= spare_cpus
}

/// A chunk load that takes longer than this is counted as a stall ([`ChunkStats::stalls_over_100ms`]). The
/// guest of a store that is far away may wait longer before it counts against the store
/// ([`crate::remote::chunks`]).
pub const STALL: Duration = Duration::from_millis(100);
/// Samples a [`Telemetry`] keeps (reads, waits): a 4 GiB guest has 2 Ki chunks.
const MAX_TELEMETRY: usize = 1 << 16;

/// What a chunked source counts ([`ChunkStats`]): every read with its time, so the bytes read
/// before a login can be cut once the login is known.
#[derive(Debug, Default)]
pub struct Telemetry {
    inner: Mutex<Counts>,
}

#[derive(Debug, Default)]
struct Counts {
    /// `(when, compressed bytes)` of each successful read.
    reads: Vec<(Instant, u64)>,
    bytes: u64,
    requests: u64,
    retries: u64,
    failures: u64,
    stalls: u64,
    /// Each chunk load's wait, in microseconds.
    waits: Vec<u32>,
}

impl Telemetry {
    fn counts(&self) -> std::sync::MutexGuard<'_, Counts> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// One read (a request) of `bytes` compressed bytes that succeeded.
    pub fn read(&self, bytes: u64) {
        let mut c = self.counts();
        c.bytes += bytes;
        if c.reads.len() < MAX_TELEMETRY {
            c.reads.push((Instant::now(), bytes));
        }
    }

    /// One request sent (or file read).
    pub fn request(&self) {
        self.counts().requests += 1;
    }

    pub fn retry(&self) {
        self.counts().retries += 1;
    }

    /// One read that failed (a transport error or a frame that failed its check).
    pub fn failure(&self) {
        self.counts().failures += 1;
    }

    /// One chunk load (its reads, retries, verification and decompression) took `d`.
    pub fn wait(&self, d: Duration) {
        let mut c = self.counts();
        if d > STALL {
            c.stalls += 1;
        }
        if c.waits.len() < MAX_TELEMETRY {
            c.waits.push(d.as_micros().min(u128::from(u32::MAX)) as u32);
        }
    }

    /// The counters now; `bytes_before_login` sums the reads before `login`.
    pub fn stats(&self, login: Option<Instant>) -> ChunkStats {
        let c = self.counts();
        let waits = c.waits.clone();
        let stats = ChunkStats {
            bytes_before_login: login.map(|at| c.reads.iter().filter(|(t, _)| *t < at).map(|(_, b)| b).sum()),
            bytes_total: c.bytes,
            requests: c.requests,
            retries: c.retries,
            chunk_failures: c.failures,
            stalls_over_100ms: c.stalls,
            fault_wait_ms_p50: None,
            fault_wait_ms_p99: None,
            prefetch: Default::default(),
        };
        // Sorted with the lock released: the handler records into it on every fault.
        drop(c);
        let (p50, p99) = crate::uffd::percentiles(waits);
        ChunkStats {
            fault_wait_ms_p50: p50.map(|us| us / 1000.0),
            fault_wait_ms_p99: p99.map(|us| us / 1000.0),
            ..stats
        }
    }
}

/// Decoded 2 MiB pages, least recently used evicted first, for the reads of a chunked source that want
/// less than a page. The UFFD handler reads whole ones, which go past it: it absorbs the odd later read
/// of one (a fault queued before its block was copied).
#[derive(Debug)]
pub struct PageCache {
    cap: usize,
    /// `(page index, its bytes)`, the most recently used last.
    pages: Vec<(u64, Vec<u8>)>,
}

impl PageCache {
    pub fn new(cap: usize) -> PageCache {
        PageCache {
            cap: cap.max(1),
            pages: Vec::with_capacity(cap.max(1)),
        }
    }

    /// Fills `dst` with page `idx`'s bytes from `at` on; `false`: it isn't here.
    fn read(&mut self, idx: u64, at: usize, dst: &mut [u8]) -> bool {
        let Some(i) = self.pages.iter().position(|(p, _)| *p == idx) else {
            return false;
        };
        let hit = self.pages.remove(i);
        dst.copy_from_slice(&hit.1[at..at + dst.len()]);
        self.pages.push(hit);
        true
    }

    fn put(&mut self, idx: u64, page: Vec<u8>) {
        self.pages.retain(|(p, _)| *p != idx);
        if self.pages.len() >= self.cap {
            self.pages.remove(0);
        }
        self.pages.push((idx, page));
    }

    /// Pages cached now.
    pub fn len(&self) -> usize {
        self.pages.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pages.is_empty()
    }
}

fn out_of_range(what: &dyn std::fmt::Debug, off: u64, len: usize, total: u64) -> PropelError {
    PropelError::restore_failed(format!(
        "{what:?}: read of {len} bytes at {off} is beyond the {total}-byte memory image"
    ))
}

pub(crate) fn check_range(src: &dyn PageSource, off: u64, len: usize) -> Result<()> {
    match off.checked_add(len as u64) {
        Some(end) if end <= src.len() => Ok(()),
        _ => Err(out_of_range(src, off, len, src.len())),
    }
}

/// Fills `dst` with the bytes at `off` of an image in the chunks of `index`. `load` fills a buffer with a
/// page, all of it: straight where it is wanted, or for a part of one through `cache`, which isn't
/// locked meanwhile. `false`: it gave a page up, and so does this.
pub(crate) fn read_chunked(
    index: &ChunkIndex,
    cache: &Mutex<PageCache>,
    mut off: u64,
    mut dst: &mut [u8],
    load: impl Fn(u64, &mut [u8]) -> Result<bool>,
) -> Result<bool> {
    let cached = || cache.lock().unwrap_or_else(PoisonError::into_inner);
    while !dst.is_empty() {
        let idx = off / index.page_bytes;
        let at = (off % index.page_bytes) as usize;
        let len = index.page_len(idx) as usize;
        let n = (len - at).min(dst.len());
        let (now, rest) = dst.split_at_mut(n);
        if n == len {
            if !load(idx, now)? {
                return Ok(false);
            }
        } else if !cached().read(idx, at, now) {
            let mut page = vec![0; len];
            if !load(idx, &mut page)? {
                return Ok(false);
            }
            now.copy_from_slice(&page[at..at + n]);
            cached().put(idx, page);
        }
        off += n as u64;
        dst = rest;
    }
    Ok(true)
}

/// What a block that is a hole reads as ([`MappedFile`]): never written to, so it takes no memory.
#[cfg(unix)]
static ZEROS: std::sync::LazyLock<Vec<u8>> = std::sync::LazyLock::new(|| vec![0; crate::uffd::HUGE as usize]);

/// A whole file mapped read-only (`MAP_SHARED`: the hot file's own pages, never a copy). Its holes aren't
/// read: in a file in memory the kernel would fill them for that, and nobody counts on it.
#[derive(Debug)]
pub struct MappedFile {
    path: PathBuf,
    /// On Windows `ptr` is a copy of it.
    #[cfg(unix)]
    file: std::fs::File,
    ptr: *const u8,
    len: u64,
    block: u64,
    starting: Mutex<Option<Starting>>,
}

// SAFETY: the mapping is read-only and lives as long as `self`; nothing writes through it.
unsafe impl Send for MappedFile {}
// SAFETY: as above — shared reads of immutable memory.
unsafe impl Sync for MappedFile {}

impl MappedFile {
    /// On Windows (where nothing restores: only tests reach it) a copy of the file.
    #[cfg(not(unix))]
    pub fn open(path: &Path) -> Result<MappedFile> {
        let b = std::fs::read(path)
            .map_err(|e| PropelError::io("open", path, e))?
            .into_boxed_slice();
        let len = b.len() as u64;
        Ok(MappedFile {
            path: path.to_path_buf(),
            ptr: Box::into_raw(b).cast::<u8>().cast_const(),
            len,
            block: crate::uffd::BLOCK,
            starting: Mutex::default(),
        })
    }

    #[cfg(unix)]
    pub fn open(path: &Path) -> Result<MappedFile> {
        use std::os::fd::AsRawFd;
        let f = std::fs::File::open(path).map_err(|e| PropelError::io("open", path, e))?;
        let len = f.metadata().map_err(|e| PropelError::io("read", path, e))?.len();
        let ptr = if len == 0 {
            std::ptr::null()
        } else {
            // SAFETY: a fresh read-only shared mapping of the whole file we just opened.
            let p = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len as usize,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    f.as_raw_fd(),
                    0,
                )
            };
            if p == libc::MAP_FAILED {
                return Err(PropelError::io("map", path, std::io::Error::last_os_error()));
            }
            p.cast::<u8>().cast_const()
        };
        Ok(MappedFile {
            path: path.to_path_buf(),
            file: f,
            ptr,
            len,
            block: crate::uffd::BLOCK,
            starting: Mutex::default(),
        })
    }

    /// Served in blocks of `block` bytes.
    pub fn in_blocks_of(mut self, block: u64) -> MappedFile {
        self.block = block;
        self
    }

    /// For a server that starts now: until it answers, it shares the CPUs with all others that start.
    pub fn for_a_start(mut self) -> MappedFile {
        self.starting = Mutex::new(Some(Starting::new()));
        self
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn slice(&self) -> &[u8] {
        if self.ptr.is_null() {
            return &[];
        }
        // SAFETY: `ptr` maps `len` readable bytes for as long as `self` lives.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len as usize) }
    }
}

impl Drop for MappedFile {
    fn drop(&mut self) {
        // SAFETY: unmapping exactly what `open` mapped.
        #[cfg(unix)]
        if !self.ptr.is_null() {
            unsafe { libc::munmap(self.ptr.cast_mut().cast(), self.len as usize) };
        }
        // SAFETY: the box `open` leaked, of `len` bytes (an empty one is a dangling, non-null
        // pointer, freed as such).
        #[cfg(not(unix))]
        drop(unsafe {
            Box::from_raw(std::ptr::slice_from_raw_parts_mut(
                self.ptr.cast_mut(),
                self.len as usize,
            ))
        });
    }
}

impl PageSource for MappedFile {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&self, off: u64, dst: &mut [u8]) -> Result<()> {
        let src = self
            .mapped(off, dst.len())
            .ok_or_else(|| out_of_range(self, off, dst.len(), self.len))?;
        dst.copy_from_slice(src);
        Ok(())
    }

    fn mapped(&self, off: u64, len: usize) -> Option<&[u8]> {
        let end = off.checked_add(len as u64).filter(|&e| e <= self.len)?;
        #[cfg(unix)]
        if let Some(zeros) = ZEROS.get(..len)
            && crate::snapshots::hot::is_hole(&self.file, off, end)
        {
            return Some(zeros);
        }
        Some(&self.slice()[off as usize..end as usize])
    }

    fn block_size(&self) -> u64 {
        self.block
    }

    /// One, for a file in memory: the kernel copies a block into a server's memory and makes it a huge page
    /// with that memory to itself (0.3 ms each), so three threads need as long for all blocks as one does.
    /// They only take CPUs from the guest: a start took 350 ms with three, and 330 with one. None while more
    /// servers start than there are CPUs for a helper each: four at once on 4 CPUs took 915 ms with one
    /// each, and 880 without.
    fn helpers(&self) -> usize {
        usize::from(one_each(STARTING.load(Ordering::Relaxed), spare_cpus()))
    }

    /// None: to place a block is all the work there is, whether the guest needs it or not. Two more with
    /// each made a first start no faster, and a server 15 % larger.
    fn brings(&self) -> u64 {
        0
    }

    fn settled(&self) {
        *self.starting.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
}

/// Decompressed pages a [`ChunkSource`] keeps (32 MiB of 2 MiB pages) for reads of less than one. A
/// restore reads whole pages ([`PageSource::block_size`]), which take no room here.
pub const CHUNK_CACHE_PAGES: usize = 16;

/// The disk tier read in place: each stored 2 MiB page is verified (sha256) and decompressed, omitted
/// ones read as zeros. A whole page goes straight to where it is wanted, beside those of other
/// threads; a part of one comes from an LRU of [`CHUNK_CACHE_PAGES`] pages.
pub struct ChunkSource<S = std::fs::File> {
    index: ChunkIndex,
    src: S,
    /// Decoders no thread uses just now.
    decoders: Mutex<Vec<FrameDecoder>>,
    cache: Mutex<PageCache>,
    /// Pages verified and decompressed so far.
    decoded: AtomicU64,
    telemetry: Telemetry,
}

impl<S> std::fmt::Debug for ChunkSource<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChunkSource")
            .field("total", &self.index.total_bytes)
            .field("page_bytes", &self.index.page_bytes)
            .finish_non_exhaustive()
    }
}

impl<S: ReadAt> ChunkSource<S> {
    pub fn new(index: ChunkIndex, src: S) -> Result<ChunkSource<S>> {
        index.validate().map_err(|e| e.into_propel())?;
        Ok(ChunkSource {
            index,
            src,
            decoders: Mutex::default(),
            cache: Mutex::new(PageCache::new(CHUNK_CACHE_PAGES)),
            decoded: AtomicU64::new(0),
            telemetry: Telemetry::default(),
        })
    }

    /// Pages verified and decompressed so far.
    pub fn decoded(&self) -> u64 {
        self.decoded.load(Ordering::Relaxed)
    }

    /// Fills `out` with page `idx`, all of it.
    fn load(&self, idx: u64, out: &mut [u8]) -> Result<()> {
        let tm = &self.telemetry;
        if let Some(pos) = self.index.position(idx) {
            let t = Instant::now();
            tm.request();
            let spare = self.decoders.lock().expect("decoders lock").pop();
            let mut dec = spare
                .map_or_else(FrameDecoder::new, Ok)
                .map_err(|e| e.into_propel())?;
            dec.decode(&self.index, pos, &self.src, out).map_err(|e| {
                tm.failure();
                e.into_propel()
            })?;
            self.decoders.lock().expect("decoders lock").push(dec);
            tm.read(self.index.pages[pos].len);
            tm.wait(t.elapsed());
        } else {
            out.fill(0);
        }
        self.decoded.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

impl ChunkSource {
    /// A snapshot's disk tier: `mem.index.json` + `mem.chunks` in `dir`.
    pub fn open(dir: &Path) -> Result<Self> {
        let idx_path = dir.join(crate::store::MEM_INDEX);
        let raw = std::fs::read(&idx_path).map_err(|e| PropelError::io("read", &idx_path, e))?;
        let index = ChunkIndex::from_json(&raw).map_err(|e| e.into_propel())?;
        let path = dir.join(crate::store::MEM_CHUNKS);
        let f = std::fs::File::open(&path).map_err(|e| PropelError::io("open", &path, e))?;
        ChunkSource::new(index, f)
    }
}

impl<S: ReadAt> PageSource for ChunkSource<S> {
    fn len(&self) -> u64 {
        self.index.total_bytes
    }

    fn read_at(&self, off: u64, dst: &mut [u8]) -> Result<()> {
        check_range(self, off, dst.len())?;
        read_chunked(&self.index, &self.cache, off, dst, |idx, out| {
            self.load(idx, out).map(|()| true)
        })
        .map(drop)
    }

    fn block_size(&self) -> u64 {
        self.index.page_bytes
    }

    fn stored(&self, off: u64) -> bool {
        self.index.position(off / self.index.page_bytes).is_some()
    }

    fn chunk_stats(&self, login: Option<Instant>) -> Option<(ChunkTier, ChunkStats)> {
        Some((ChunkTier::Disk, self.telemetry.stats(login)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image() -> Vec<u8> {
        // Two 4 KiB "pages" of data around a zero one, and a short tail.
        let mut v = vec![0u8; 3 * 4096 + 100];
        for (i, b) in v.iter_mut().enumerate().take(4096) {
            *b = (i % 251) as u8;
        }
        v[2 * 4096 + 7] = 9;
        v[3 * 4096 + 99] = 3;
        v
    }

    fn chunked(v: &[u8], page: u64) -> ChunkSource<Vec<u8>> {
        let mut out = Vec::new();
        let index = crate::chunks::write_chunks(v, page, &mut out).unwrap();
        ChunkSource::new(index, out).unwrap()
    }

    #[test]
    fn a_mapped_file_reads_and_lends_its_bytes() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("mem");
        let v = image();
        std::fs::write(&p, &v).unwrap();
        let m = MappedFile::open(&p).unwrap();
        assert_eq!(
            (m.len(), m.is_empty(), m.path()),
            (v.len() as u64, false, p.as_path())
        );
        let mut buf = vec![0u8; 5000];
        m.read_at(4000, &mut buf).unwrap();
        assert_eq!(buf, v[4000..9000]);
        assert_eq!(m.mapped(8192, 4096).unwrap(), &v[8192..12288]);
        assert!(m.mapped(v.len() as u64 - 1, 2).is_none());
        assert!(m.mapped(u64::MAX, 2).is_none(), "no overflow");
        assert_eq!(m.block_size(), crate::uffd::BLOCK);
        let e = m.read_at(v.len() as u64, &mut [0u8; 1]).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::RestoreFailed);
        assert!(e.to_string().contains("beyond"), "{e}");
        // Empty files map to nothing.
        std::fs::write(&p, b"").unwrap();
        let empty = MappedFile::open(&p).unwrap().in_blocks_of(crate::uffd::HUGE);
        assert_eq!(empty.block_size(), crate::uffd::HUGE);
        assert!(empty.is_empty());
        assert_eq!(empty.mapped(0, 0), Some(&[][..]));
        assert!(MappedFile::open(&d.path().join("missing")).is_err());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn the_holes_of_a_file_in_memory_stay_holes() {
        use std::os::unix::fs::{FileExt, MetadataExt};
        const BLOCK: u64 = crate::uffd::BLOCK;
        let d = tempfile::tempdir_in("/dev/shm").unwrap();
        let p = d.path().join("a.mem");
        let f = std::fs::File::create_new(&p).unwrap();
        // A hole, data that begins within a block, and a hole up to the end.
        f.set_len(8 * BLOCK + 100).unwrap();
        let data = 3 * BLOCK + BLOCK / 2;
        f.write_all_at(&[7; BLOCK as usize], data).unwrap();
        let taken = || f.metadata().unwrap().blocks() * 512;
        let before = taken();

        let m = MappedFile::open(&p).unwrap();
        let mut all = vec![1; m.len() as usize];
        for (i, b) in all.chunks_mut(BLOCK as usize).enumerate() {
            let off = i as u64 * BLOCK;
            // The two that data is in are read as they are, and what is a hole of them is filled.
            if off + BLOCK <= data || off >= data + BLOCK {
                m.read_at(off, b).unwrap();
            }
        }
        assert_eq!(taken(), before, "only the data takes memory");
        for i in [3, 4] {
            let b = &mut all[(i * BLOCK) as usize..][..BLOCK as usize];
            m.read_at(i * BLOCK, b).unwrap();
        }
        assert!(all == std::fs::read(&p).unwrap());
        // More than one block is wanted of it at once, too.
        assert_eq!(
            m.mapped(0, 3 * BLOCK as usize).unwrap(),
            &all[..3 * BLOCK as usize]
        );
    }

    #[test]
    fn servers_that_start_at_once_share_the_cpus() {
        assert!(one_each(1, 1) && one_each(3, 3) && !one_each(4, 3));
        assert!(!one_each(1, 0) && !one_each(0, 0), "the only CPU is the guest's");

        // One that starts counts until it answers, or is gone. (No other test has one start: a second one at
        // the same time could take the helper of a test that counts on it.)
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("mem");
        std::fs::write(&p, image()).unwrap();
        let start = || MappedFile::open(&p).unwrap().for_a_start();
        let starting = || STARTING.load(Ordering::Relaxed);
        let m = start();
        assert_eq!(starting(), 1);
        m.settled();
        m.settled();
        assert_eq!(starting(), 0);
        drop(m);
        assert_eq!(starting(), 0);
        let failed = start();
        assert_eq!(starting(), 1);
        drop(failed);
        assert_eq!(starting(), 0);
    }

    #[test]
    fn the_disk_tier_reads_like_the_image_it_came_from() {
        let v = image();
        let src = chunked(&v, 4096);
        assert_eq!(src.len(), v.len() as u64);
        assert!(src.mapped(0, 1).is_none(), "nothing to lend");
        // Every alignment, across stored pages, the omitted zero page and the short tail.
        for (off, len) in [
            (0, 4096),
            (100, 5000),
            (4096, 4096),
            (8000, 4196),
            (12288, 100),
            (0, v.len()),
        ] {
            let mut buf = vec![0xAAu8; len];
            src.read_at(off as u64, &mut buf).unwrap();
            assert_eq!(buf, v[off..off + len], "{off}+{len}");
        }
        assert!(src.read_at(v.len() as u64 - 1, &mut [0u8; 2]).is_err());
        assert!(src.read_at(u64::MAX, &mut [0u8; 1]).is_err());
        assert!(format!("{src:?}").contains("page_bytes: 4096"));
    }

    #[test]
    fn a_chunked_source_is_served_a_chunk_per_fault_a_mapped_file_64_kib() {
        let v = image();
        assert_eq!(chunked(&v, 4096).block_size(), 4096);
        assert_eq!(chunked(&v, 8192).block_size(), 8192);
        let m = MappedFile::open(&std::env::current_exe().unwrap()).unwrap();
        assert_eq!(m.block_size(), crate::uffd::BLOCK);
        // A whole-chunk read decodes the chunk once, the zero one not at all.
        let src = chunked(&v, 8192);
        let mut buf = vec![0u8; 8192];
        src.read_at(0, &mut buf).unwrap();
        assert_eq!(buf, v[..8192]);
        assert_eq!(src.chunk_stats(None).unwrap().1.requests, 1);
        assert!(!src.over_network() && !m.over_network());
    }

    #[test]
    fn interleaved_faults_decode_each_page_once_until_it_is_evicted() {
        let pages = CHUNK_CACHE_PAGES + 1;
        let v: Vec<u8> = (0..pages * 4096).map(|i| (i / 4096 + 1) as u8).collect();
        let src = chunked(&v, 4096);
        let mut buf = [0u8; 1024];
        // Two pages, block by block, alternating: 2 decodes, not 8.
        for block in 0..4 {
            for page in [0u64, 1] {
                src.read_at(page * 4096 + block * 1024, &mut buf).unwrap();
                assert_eq!(buf, [page as u8 + 1; 1024]);
            }
        }
        assert_eq!(src.decoded(), 2);
        // Filling the cache evicts the least recently used page (0) only.
        for page in 2..pages as u64 {
            src.read_at(page * 4096, &mut buf).unwrap();
        }
        assert_eq!(src.decoded(), pages as u64);
        src.read_at(4096, &mut buf).unwrap();
        assert_eq!(src.decoded(), pages as u64, "page 1 is still cached");
        src.read_at(0, &mut buf).unwrap();
        assert_eq!(buf, [1; 1024]);
        assert_eq!(src.decoded(), pages as u64 + 1, "page 0 was evicted");
    }

    #[test]
    fn a_corrupt_chunk_fails_the_read_naming_it() {
        let v = image();
        let mut out = Vec::new();
        let index = crate::chunks::write_chunks(&v[..], 4096, &mut out).unwrap();
        let n = out.len();
        out[n / 2] ^= 0xFF;
        let src = ChunkSource::new(index, out).unwrap();
        let mut buf = vec![0u8; v.len()];
        let e = src.read_at(0, &mut buf).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::RestoreFailed);
        assert!(e.to_string().contains("is corrupt"), "{e}");
    }

    #[test]
    fn a_snapshot_dir_opens_as_a_chunk_source() {
        let d = tempfile::tempdir().unwrap();
        let v = image();
        let mut out = Vec::new();
        let index = crate::chunks::write_chunks(&v[..], 4096, &mut out).unwrap();
        std::fs::write(d.path().join(crate::store::MEM_CHUNKS), out).unwrap();
        std::fs::write(d.path().join(crate::store::MEM_INDEX), index.to_json()).unwrap();
        let src = ChunkSource::open(d.path()).unwrap();
        let mut buf = vec![0u8; v.len()];
        src.read_at(0, &mut buf).unwrap();
        assert_eq!(buf, v);
        std::fs::write(d.path().join(crate::store::MEM_INDEX), b"{}").unwrap();
        assert!(ChunkSource::open(d.path()).is_err());
        assert!(ChunkSource::open(&d.path().join("none")).is_err());
    }
    #[test]
    fn the_disk_tier_counts_like_the_remote_one() {
        let v = image();
        let src = chunked(&v, 4096);
        let mut buf = vec![0u8; v.len()];
        src.read_at(0, &mut buf).unwrap();
        let (tier, st) = src.chunk_stats(None).unwrap();
        assert_eq!(tier, ChunkTier::Disk);
        assert_eq!(st.requests, 3, "a read per stored page; the zero page is free");
        assert!(st.bytes_total > 0);
        assert_eq!((st.retries, st.chunk_failures), (0, 0));
        assert!(st.fault_wait_ms_p50.is_some());
        assert_eq!(st.bytes_before_login, None);
        let (_, after) = src.chunk_stats(Some(Instant::now())).unwrap();
        assert_eq!(after.bytes_before_login, Some(st.bytes_total));
        assert!(
            MappedFile::open(&std::env::current_exe().unwrap())
                .unwrap()
                .chunk_stats(None)
                .is_none()
        );
    }

    #[test]
    fn a_failed_disk_read_counts_as_a_chunk_failure() {
        let v = image();
        let mut out = Vec::new();
        let index = crate::chunks::write_chunks(&v[..], 4096, &mut out).unwrap();
        out[0] ^= 0xFF;
        let src = ChunkSource::new(index, out).unwrap();
        assert!(src.read_at(0, &mut [0u8; 8]).is_err());
        assert_eq!(src.chunk_stats(None).unwrap().1.chunk_failures, 1);
    }

    #[test]
    fn telemetry_counts_stalls_retries_and_cuts_bytes_at_the_login() {
        let t = Telemetry::default();
        t.request();
        t.read(100);
        t.wait(Duration::from_millis(5));
        let login = Instant::now();
        std::thread::sleep(Duration::from_millis(2));
        t.request();
        t.retry();
        t.failure();
        t.request();
        t.read(50);
        t.wait(STALL + Duration::from_millis(1));
        let s = t.stats(Some(login));
        assert_eq!(
            (
                s.bytes_before_login,
                s.bytes_total,
                s.requests,
                s.retries,
                s.chunk_failures,
                s.stalls_over_100ms
            ),
            (Some(100), 150, 3, 1, 1, 1)
        );
        assert!(s.fault_wait_ms_p99.unwrap() > 100.0, "{s:?}");
        assert!(s.fault_wait_ms_p50.unwrap() >= 5.0, "{s:?}");
        assert_eq!(
            s.prefetch,
            propel_proto::api::PrefetchStats::default(),
            "no prefetch yet"
        );
        let empty = Telemetry::default().stats(None);
        assert_eq!((empty.fault_wait_ms_p50, empty.bytes_total), (None, 0));
    }

    #[test]
    fn the_page_cache_keeps_the_most_recent_pages() {
        let mut c = PageCache::new(2);
        assert!(c.is_empty());
        let get = |c: &mut PageCache, idx: u64| {
            let mut b = [0u8; 2];
            c.read(idx, 1, &mut b).then_some(b)
        };
        c.put(1, vec![0, 1, 2, 3]);
        c.put(2, vec![4, 5, 6, 7]);
        assert_eq!(get(&mut c, 1), Some([1, 2]));
        c.put(3, vec![8; 4]);
        assert_eq!(get(&mut c, 2), None, "the least recent");
        assert_eq!((get(&mut c, 1), get(&mut c, 3)), (Some([1, 2]), Some([8; 2])));
        c.put(3, vec![9; 4]);
        assert_eq!((c.len(), get(&mut c, 3)), (2, Some([9; 2])), "once, the newer");
        assert_eq!(get(&mut c, 1), Some([1, 2]));
        assert_eq!(PageCache::new(0).cap, 1, "never empty");
    }

    #[test]
    fn a_failed_load_of_a_part_is_not_cached() {
        let v = image();
        let index = crate::chunks::write_chunks(&v[..], 4096, &mut Vec::new()).unwrap();
        let cache = Mutex::new(PageCache::new(2));
        let read = |ok: Option<bool>| {
            let mut b = [0u8; 4];
            read_chunked(&index, &cache, 8, &mut b, |idx, out| {
                assert!(
                    cache.try_lock().is_ok(),
                    "nobody waits for a load to read another page"
                );
                out.copy_from_slice(&v[idx as usize * 4096..][..out.len()]);
                ok.ok_or(PropelError::Internal("on purpose".into()))
            })
            .map(|read| read.then_some(b))
        };
        assert!(read(None).is_err() && cache.lock().unwrap().is_empty());
        assert_eq!(read(Some(false)).unwrap(), None, "given up");
        assert!(cache.lock().unwrap().is_empty());
        let there = Some(v[8..12].try_into().unwrap());
        assert_eq!(read(Some(true)).unwrap(), there);
        assert_eq!(read(None).unwrap(), there, "it is there");
    }
}
