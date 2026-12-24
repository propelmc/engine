//! `propel.chunks/v1` — the disk-tier memory image format (spec §5.4 step 11; the [H] chunkify
//! format plus per-chunk integrity).
//!
//! A guest memory file is split into fixed `page_bytes` pages (2 MiB). Each non-zero page is
//! compressed independently with zstd level 1 and appended to `mem.chunks`; all-zero pages are
//! omitted and served as zeros. `mem.index.json` lists `{idx, off, len, sha256}` per stored page,
//! where `sha256` covers the *compressed* bytes, so a chunk fetched by range (from a local file or
//! object storage) is verified before it is decompressed.

use crate::digest::Sha256Hex;
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::atomic::AtomicBool;

pub const FORMAT: &str = "propel.chunks/v1";
pub const COMPRESSION: &str = "zstd-1";
pub const DEFAULT_PAGE_BYTES: u64 = 2 << 20;
/// Largest accepted page. Indexes are untrusted input (v0.2 fetches them remotely), so every
/// allocation they drive is bounded before it happens.
pub const MAX_PAGE_BYTES: u64 = 64 << 20;
const ZSTD_LEVEL: i32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChunkIndex {
    pub format: String,
    pub compression: String,
    pub page_bytes: u64,
    /// Size of the original memory file (the last page may be short).
    pub total_bytes: u64,
    /// Stored (non-zero) pages, strictly increasing `idx`, contiguous `off`.
    pub pages: Vec<ChunkEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChunkEntry {
    pub idx: u64,
    pub off: u64,
    pub len: u64,
    pub sha256: Sha256Hex,
}

#[derive(Debug, thiserror::Error)]
pub enum ChunkError {
    #[error("chunk i/o: {0}")]
    Io(#[from] io::Error),
    #[error("invalid chunk index: {0}")]
    InvalidIndex(String),
    #[error("chunk {idx} (mem.chunks offset {off}) is corrupt: {reason}")]
    Corrupt { idx: u64, off: u64, reason: String },
    #[error("page {0} is out of range")]
    OutOfRange(u64),
}

impl ChunkError {
    /// Spec IT-11: a corrupted chunk fails the restore, naming the chunk.
    pub fn into_propel(self) -> crate::PropelError {
        crate::PropelError::restore_failed(self.to_string())
    }
}

impl ChunkIndex {
    pub fn page_count(&self) -> u64 {
        self.total_bytes.div_ceil(self.page_bytes)
    }

    /// Length of page `idx` (the final page may be shorter than `page_bytes`).
    pub fn page_len(&self, idx: u64) -> u64 {
        let start = idx * self.page_bytes;
        self.page_bytes.min(self.total_bytes - start)
    }

    /// Where stored page `idx` is in `pages`; `None` for an omitted (all-zero) page.
    pub fn position(&self, idx: u64) -> Option<usize> {
        self.pages.binary_search_by_key(&idx, |e| e.idx).ok()
    }

    /// Stored page `idx`'s entry; `None` for an omitted (all-zero) page.
    pub fn frame(&self, idx: u64) -> Option<&ChunkEntry> {
        self.position(idx).map(|pos| &self.pages[pos])
    }

    /// Total compressed bytes in `mem.chunks`.
    pub fn stored_bytes(&self) -> u64 {
        self.pages.last().map_or(0, |e| e.off + e.len)
    }

    /// Uncompressed bytes of the stored (non-zero) pages.
    pub fn nonzero_bytes(&self) -> u64 {
        self.pages.iter().map(|e| self.page_len(e.idx)).sum()
    }

    /// Canonical (JCS) JSON — the exact bytes of `mem.index.json`, hashed into the manifest.
    pub fn to_json(&self) -> Vec<u8> {
        crate::jcs::canonical_bytes(self).expect("chunk indexes contain only JCS-safe values")
    }

    pub fn sha256(&self) -> Sha256Hex {
        Sha256Hex::of(&self.to_json())
    }

    pub fn from_json(bytes: &[u8]) -> Result<Self, ChunkError> {
        let ix: ChunkIndex =
            serde_json::from_slice(bytes).map_err(|e| ChunkError::InvalidIndex(e.to_string()))?;
        ix.validate()?;
        Ok(ix)
    }

    /// Structural checks: known format, sane geometry, ordered non-overlapping contiguous entries.
    pub fn validate(&self) -> Result<(), ChunkError> {
        let bad = |m: String| Err(ChunkError::InvalidIndex(m));
        if self.format != FORMAT {
            return bad(format!("format {:?}, expected {FORMAT:?}", self.format));
        }
        if self.compression != COMPRESSION {
            return bad(format!(
                "compression {:?}, expected {COMPRESSION:?}",
                self.compression
            ));
        }
        check_page_bytes(self.page_bytes)?;
        if self.total_bytes > crate::jcs::MAX_SAFE_INTEGER {
            return bad(format!("total_bytes {} exceeds 2^53", self.total_bytes));
        }
        let max_len = max_frame_len(self.page_bytes);
        let mut next_off = 0;
        let mut prev: Option<u64> = None;
        for e in &self.pages {
            if prev.is_some_and(|p| e.idx <= p) {
                return bad(format!("page {} is out of order or duplicated", e.idx));
            }
            if e.idx >= self.page_count() {
                return bad(format!(
                    "page {} is beyond the {} pages of the image",
                    e.idx,
                    self.page_count()
                ));
            }
            if e.off != next_off {
                return bad(format!(
                    "page {} at offset {} (expected {next_off})",
                    e.idx, e.off
                ));
            }
            if e.len == 0 {
                return bad(format!("page {} has zero length", e.idx));
            }
            if e.len > max_len {
                return bad(format!(
                    "page {} is {} bytes, above the zstd bound {max_len}",
                    e.idx, e.len
                ));
            }
            next_off = match e.off.checked_add(e.len) {
                Some(n) => n,
                None => return bad(format!("page {} ends beyond 2^64", e.idx)),
            };
            prev = Some(e.idx);
        }
        Ok(())
    }
}

fn check_page_bytes(page_bytes: u64) -> Result<(), ChunkError> {
    if page_bytes == 0 || !page_bytes.is_multiple_of(4096) || page_bytes > MAX_PAGE_BYTES {
        return Err(ChunkError::InvalidIndex(format!(
            "page_bytes {page_bytes} is not a multiple of 4096 in 4096..={MAX_PAGE_BYTES}"
        )));
    }
    Ok(())
}

/// Worst-case compressed size of one page (zstd's compress bound).
pub fn max_frame_len(page_bytes: u64) -> u64 {
    zstd::zstd_safe::compress_bound(page_bytes as usize) as u64
}

/// Whether every byte is zero (word-at-a-time).
pub fn is_zero(b: &[u8]) -> bool {
    // SAFETY: u128 has no invalid bit patterns.
    let (pre, mid, post) = unsafe { b.align_to::<u128>() };
    pre.iter().all(|&x| x == 0) && mid.iter().all(|&x| x == 0) && post.iter().all(|&x| x == 0)
}

/// Reads until `buf` is full or `src` ends; returns the bytes read.
pub fn fill(src: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match src.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// Streams `src` into `dst` (the `mem.chunks` body) and returns the index.
pub fn write_chunks(
    mut src: impl Read,
    page_bytes: u64,
    mut dst: impl Write,
) -> Result<ChunkIndex, ChunkError> {
    let mut ix = ChunkIndex {
        format: FORMAT.into(),
        compression: COMPRESSION.into(),
        page_bytes,
        total_bytes: 0,
        pages: Vec::new(),
    };
    check_page_bytes(page_bytes)?;
    let mut buf = vec![0u8; page_bytes as usize];
    let mut zstd = zstd::bulk::Compressor::new(ZSTD_LEVEL)?;
    let mut z = Vec::with_capacity(max_frame_len(page_bytes) as usize);
    let mut off = 0;
    for idx in 0.. {
        let n = fill(&mut src, &mut buf)?;
        if n == 0 {
            break;
        }
        ix.total_bytes += n as u64;
        let page = &buf[..n];
        if is_zero(page) {
            if n < buf.len() {
                break;
            }
            continue;
        }
        z.clear();
        zstd.compress_to_buffer(page, &mut z)?;
        dst.write_all(&z)?;
        ix.pages.push(ChunkEntry {
            idx,
            off,
            len: z.len() as u64,
            sha256: Sha256Hex::of(&z),
        });
        off += z.len() as u64;
        if n < buf.len() {
            break;
        }
    }
    dst.flush()?;
    Ok(ix)
}

/// The most threads [`write_chunks_parallel`] and a parallel rehydrate run (fewer on a smaller
/// host): zstd-1 on 4 threads compresses a 2 GiB guest in ~0.4 s and decompresses it in ~0.12 s.
pub const THREADS: usize = 4;
/// How many pages a [`write_chunks_parallel`] worker may run ahead of the writer, per thread: a
/// bounded reorder buffer (a few MiB) however large the image.
const AHEAD_PER_THREAD: u64 = 4;

/// `threads` capped by the host's CPUs and by `work` items (at least one).
pub fn threads_for(threads: usize, work: u64) -> usize {
    let cpus = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let work = usize::try_from(work).unwrap_or(usize::MAX);
    threads.min(cpus).min(work).max(1)
}

/// Compressed frames not yet written, by page (`None`: an all-zero page), and the first error.
type Done = (
    std::collections::BTreeMap<u64, Option<Vec<u8>>>,
    Option<ChunkError>,
);

/// What the workers of [`write_chunks_parallel`] share.
struct Pipeline {
    done: std::sync::Mutex<Done>,
    cv: std::sync::Condvar,
    /// The next page to claim, and how many the writer has written.
    next: std::sync::atomic::AtomicU64,
    written: std::sync::atomic::AtomicU64,
    /// Set on the first error (a worker's or the writer's): every worker stops.
    stop: AtomicBool,
}

impl Pipeline {
    fn lock(&self) -> std::sync::MutexGuard<'_, Done> {
        self.done
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn fail(&self, e: ChunkError) {
        self.lock().1.get_or_insert(e);
        self.halt();
    }

    fn halt(&self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        // Under the lock: a worker between its check and its wait still sees it.
        drop(self.lock());
        self.cv.notify_all();
    }
}

/// [`write_chunks`] of the file `src` on up to `threads` threads (each page read by position,
/// compressed by one worker, written in page order by the caller's thread): the same index and
/// bytes. `between` runs before each page is read — a pause while restores run, a cancel (its
/// error stops the run and is returned).
pub fn write_chunks_parallel(
    src: &std::fs::File,
    page_bytes: u64,
    threads: usize,
    mut dst: impl Write,
    between: &(dyn Fn() -> io::Result<()> + Sync),
) -> Result<ChunkIndex, ChunkError> {
    use std::sync::atomic::Ordering::SeqCst;
    check_page_bytes(page_bytes)?;
    let total = src.metadata()?.len();
    let pages = total.div_ceil(page_bytes);
    let mut ix = ChunkIndex {
        format: FORMAT.into(),
        compression: COMPRESSION.into(),
        page_bytes,
        total_bytes: total,
        pages: Vec::new(),
    };
    let threads = threads_for(threads, pages);
    let ahead = AHEAD_PER_THREAD * threads as u64;
    let p = Pipeline {
        done: std::sync::Mutex::new((std::collections::BTreeMap::new(), None)),
        cv: std::sync::Condvar::new(),
        next: std::sync::atomic::AtomicU64::new(0),
        written: std::sync::atomic::AtomicU64::new(0),
        stop: AtomicBool::new(false),
    };
    let work = || {
        let mut zstd = match zstd::bulk::Compressor::new(ZSTD_LEVEL) {
            Ok(z) => z,
            Err(e) => return p.fail(e.into()),
        };
        let mut buf = vec![0u8; page_bytes as usize];
        loop {
            let idx = p.next.fetch_add(1, SeqCst);
            if idx >= pages || p.stop.load(SeqCst) {
                return;
            }
            // Never more than `ahead` pages past the writer: the reorder buffer stays bounded.
            {
                let mut g = p.lock();
                while !p.stop.load(SeqCst) && idx >= p.written.load(SeqCst) + ahead {
                    g = p.cv.wait(g).unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                if p.stop.load(SeqCst) {
                    return;
                }
            }
            if let Err(e) = between() {
                return p.fail(e.into());
            }
            let start = idx * page_bytes;
            let n = page_bytes.min(total - start) as usize;
            if let Err(e) = crate::fsx::read_exact_at(src, &mut buf[..n], start) {
                return p.fail(e.into());
            }
            let page = &buf[..n];
            let frame = if is_zero(page) {
                None
            } else {
                let mut z = Vec::with_capacity(max_frame_len(page_bytes) as usize);
                if let Err(e) = zstd.compress_to_buffer(page, &mut z) {
                    return p.fail(e.into());
                }
                Some(z)
            };
            p.lock().0.insert(idx, frame);
            p.cv.notify_all();
        }
    };
    let mut off = 0;
    let written = std::thread::scope(|s| -> Result<(), ChunkError> {
        for _ in 0..threads {
            s.spawn(work);
        }
        // Whatever ends the writer (an error, the last page), no worker waits on past it.
        struct Halt<'a>(&'a Pipeline);
        impl Drop for Halt<'_> {
            fn drop(&mut self) {
                self.0.halt();
            }
        }
        let _halt = Halt(&p);
        for idx in 0..pages {
            let frame = {
                let mut g = p.lock();
                loop {
                    if let Some(e) = g.1.take() {
                        return Err(e);
                    }
                    if let Some(f) = g.0.remove(&idx) {
                        break f;
                    }
                    g = p.cv.wait(g).unwrap_or_else(std::sync::PoisonError::into_inner);
                }
            };
            if let Some(z) = frame {
                if let Err(e) = dst.write_all(&z) {
                    p.halt();
                    return Err(e.into());
                }
                ix.pages.push(ChunkEntry {
                    idx,
                    off,
                    len: z.len() as u64,
                    sha256: Sha256Hex::of(&z),
                });
                off += z.len() as u64;
            }
            p.written.store(idx + 1, SeqCst);
            p.cv.notify_all();
        }
        Ok(())
    });
    written?;
    dst.flush()?;
    Ok(ix)
}

/// Decodes single stored pages of an index from its `mem.chunks` file by position (no shared
/// cursor): each thread of a parallel rehydrate, or of a wake, has its own.
pub struct FrameDecoder {
    zstd: zstd::bulk::Decompressor<'static>,
    frame: Vec<u8>,
}

impl std::fmt::Debug for FrameDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrameDecoder").finish_non_exhaustive()
    }
}

impl FrameDecoder {
    pub fn new() -> Result<Self, ChunkError> {
        Ok(FrameDecoder {
            zstd: zstd::bulk::Decompressor::new()?,
            frame: Vec::new(),
        })
    }

    /// Reads `index.pages[pos]`'s frame from `src`, checks its sha256 and decompresses it into
    /// `out` (exactly the page's length).
    pub fn decode(
        &mut self,
        index: &ChunkIndex,
        pos: usize,
        src: &impl crate::fsx::ReadAt,
        out: &mut [u8],
    ) -> Result<(), ChunkError> {
        let e = &index.pages[pos];
        let (idx, off) = (e.idx, e.off);
        let corrupt = |reason: String| ChunkError::Corrupt { idx, off, reason };
        let want = index.page_len(idx) as usize;
        if out.len() != want {
            return Err(ChunkError::InvalidIndex(format!(
                "buffer is {} bytes, page {idx} is {want}",
                out.len()
            )));
        }
        // `len` is bounded by validate().
        self.frame.resize(e.len as usize, 0);
        match src.read_exact_at(&mut self.frame, off) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
                return Err(corrupt(format!("truncated: fewer than {} bytes", e.len)));
            }
            Err(err) => return Err(err.into()),
        }
        let actual = Sha256Hex::of(&self.frame);
        if actual != e.sha256 {
            return Err(corrupt(format!("sha256 {actual}, index says {}", e.sha256)));
        }
        let n = self
            .zstd
            .decompress_to_buffer(&self.frame, out)
            .map_err(|err| corrupt(format!("zstd: {err}")))?;
        if n != want {
            return Err(corrupt(format!("decompressed to {n} bytes, expected {want}")));
        }
        Ok(())
    }
}

/// Random-access reader over `mem.chunks` with per-chunk verification. One zstd context and one
/// frame buffer serve every page.
pub struct ChunkReader<R> {
    index: ChunkIndex,
    src: R,
    zstd: zstd::bulk::Decompressor<'static>,
    frame: Vec<u8>,
}

impl<R> std::fmt::Debug for ChunkReader<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChunkReader")
            .field("index", &self.index)
            .finish_non_exhaustive()
    }
}

impl<R: Read + Seek> ChunkReader<R> {
    pub fn new(index: ChunkIndex, src: R) -> Result<Self, ChunkError> {
        index.validate()?;
        Ok(Self {
            index,
            src,
            zstd: zstd::bulk::Decompressor::new()?,
            frame: Vec::new(),
        })
    }

    pub fn index(&self) -> &ChunkIndex {
        &self.index
    }

    /// Fills `out` (exactly `page_len(idx)` bytes) with page `idx`. Returns `false` for an
    /// omitted zero page, `true` for a stored one.
    pub fn read_page(&mut self, idx: u64, out: &mut [u8]) -> Result<bool, ChunkError> {
        if idx >= self.index.page_count() {
            return Err(ChunkError::OutOfRange(idx));
        }
        let want = self.index.page_len(idx) as usize;
        if out.len() != want {
            return Err(ChunkError::InvalidIndex(format!(
                "buffer is {} bytes, page {idx} is {want}",
                out.len()
            )));
        }
        let Some(pos) = self.index.position(idx) else {
            out.fill(0);
            return Ok(false);
        };
        self.read_frame(pos)?;
        let off = self.index.pages[pos].off;
        let corrupt = |reason: String| ChunkError::Corrupt { idx, off, reason };
        let n = self
            .zstd
            .decompress_to_buffer(&self.frame, out)
            .map_err(|err| corrupt(format!("zstd: {err}")))?;
        if n != want {
            return Err(corrupt(format!("decompressed to {n} bytes, expected {want}")));
        }
        Ok(true)
    }

    /// Reads stored page `pos`'s frame into `self.frame` and checks its sha256.
    fn read_frame(&mut self, pos: usize) -> Result<(), ChunkError> {
        let e = &self.index.pages[pos];
        let (idx, off) = (e.idx, e.off);
        let corrupt = |reason: String| ChunkError::Corrupt { idx, off, reason };
        // `len` is bounded by validate().
        self.frame.resize(e.len as usize, 0);
        self.src.seek(SeekFrom::Start(e.off))?;
        let got = fill(&mut self.src, &mut self.frame)?;
        if got != self.frame.len() {
            return Err(corrupt(format!("truncated: {got} of {} bytes", e.len)));
        }
        let actual = Sha256Hex::of(&self.frame);
        if actual != e.sha256 {
            return Err(corrupt(format!("sha256 {actual}, index says {}", e.sha256)));
        }
        Ok(())
    }

    /// Checks every stored chunk's sha256 without decompressing it (the sha256 covers the
    /// compressed bytes). Returns the chunks checked.
    pub fn verify_frames(&mut self) -> Result<u64, ChunkError> {
        for pos in 0..self.index.pages.len() {
            self.read_frame(pos)?;
        }
        Ok(self.index.pages.len() as u64)
    }

    /// Rehydrates the whole image into `dst` (the disk → hot path). Returns bytes written.
    pub fn restore_to(&mut self, mut dst: impl Write) -> Result<u64, ChunkError> {
        let mut buf = vec![0u8; self.index.page_bytes as usize];
        for idx in 0..self.index.page_count() {
            let len = self.index.page_len(idx) as usize;
            self.read_page(idx, &mut buf[..len])?;
            dst.write_all(&buf[..len])?;
        }
        dst.flush()?;
        Ok(self.index.total_bytes)
    }
}

#[cfg(test)]
mod tests;
