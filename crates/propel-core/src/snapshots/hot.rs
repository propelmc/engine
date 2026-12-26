//! The hot tier (spec §5.4 step 9, §6.2): the snapshot's guest memory where a restore maps it.
//!
//! - **hugetlbfs** (hugetlb backing): `/run/propel/hugetlbfs/<id>.mem`, filled through a shared
//!   `mmap` — hugetlbfs has no `write(2)` — with the pool grown first and read back, never
//!   overcommitted ([`crate::hugepool`]).
//! - **tmpfs**: `/run/propel/shm/hot/<id>.mem`; staged in RAM, the dump is renamed into it. Under
//!   `file-4k` servers map it, so it belongs in 2 MiB pages ([`SHM_MAPPED`], [`huge`]); the UFFD handler
//!   and gVisor only read it.
//! - **disk** (macOS): `hot/<id>.mem` in the home, a sparse file; staged beside it, the dump is
//!   renamed into it. It takes disk space rather than RAM: what of it is in the file cache the
//!   system can have back.
//!
//! All-zero 2 MiB pages are never written (a fresh hot file reads as zeros), and those of a dump that
//! is renamed are given back ([`count_pages`]), which is also how `nonzero_bytes` is counted.
//! [`scan_pages`] reads the staging file through a read-only mapping (no copy into a buffer first),
//! reads only its data extents (`SEEK_DATA` / `SEEK_HOLE`: a hole read through a tmpfs mapping would
//! allocate it), checks them a `u128` at a time and hands the non-zero ones to [`COPY_THREADS`]
//! threads: the kernel zeroes every hugetlb page as it is first written, and that — not the copy — is
//! most of an install, so it scales with CPUs (2 GiB on a bare-metal host: ~0.3 s on one thread, ~0.15
//! s on four).
//!
//! **Handed over.** A checkpoint short of room makes no second hot file: its parent's becomes its
//! own ([`crate::snapshots::rehome_take`], a rename the VM's private mapping follows) and is
//! rewritten in place where the memory differs ([`refill`]). It is written only while nothing
//! maps it: a private mapping sees a file's later changes in every page it hasn't copied, so
//! only once the checkpointed VM is gone, and never with another instance on it. Most of what a
//! refill costs is reading the dump back (from disk, at worst): the pages the VM never had of
//! its own, which `/proc/<pid>/pagemap` tells once they are dumped ([`own_pages_of`]), aren't
//! read at all.
//!
//! The 2 MiB pool is grown when the hot file is created, after the snapshot VM is gone — never
//! ahead of (or overlapping) the boot: the snapshot VM's own memory, its staging file and the
//! pool would then all be resident at once (a third more peak memory, which a small host doesn't
//! have), and pages grown before their file maps them are free pages that a
//! concurrent spawn's admission may take (holding `hot.lock` from boot to install instead would
//! stall every spawn for the whole build).

mod ahead;
#[cfg(target_os = "linux")]
mod holes;
mod huge;

use crate::chunks::is_zero;
use crate::manifest::HotKind;
use crate::vm::StagingDir;
use crate::{PropelError, Result};
#[cfg(target_os = "linux")]
pub use holes::Mapped;
pub use huge::Share;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// The hot tier's page: one hugetlb page.
pub const PAGE: u64 = crate::hugepool::PAGE_BYTES;
/// The most threads [`scan_pages`] runs (fewer on a smaller host or a smaller file).
pub const COPY_THREADS: usize = 8;

/// A hot-tier file being filled. Dropping it unfinished leaves a partial file for the caller's
/// cleanup guard to remove.
#[derive(Debug)]
pub struct HotFile {
    kind: HotKind,
    path: PathBuf,
    len: u64,
    inner: Inner,
    /// The room it was admitted with, while it fills ([`HotFile::holding`]).
    hold: Option<Hold>,
    /// What was written to a new file on disk: the rest of it must stay holes ([`keep_holes`]).
    written: Option<Written>,
    /// [`in_huge_pages`].
    huge: bool,
}

/// Whether the pages that `f` takes from now on are of 2 MiB: a tmpfs says so itself, in the size it would
/// have a file written with.
#[cfg(unix)]
fn in_huge_pages(f: &std::fs::File) -> bool {
    use std::os::unix::fs::MetadataExt;
    f.metadata().is_ok_and(|m| m.blksize() == PAGE)
}
#[cfg(not(unix))]
fn in_huge_pages(_: &std::fs::File) -> bool {
    false
}

/// Servers map this daemon's tmpfs hot files themselves ([`set_mapped`]).
static MAPPED: AtomicBool = AtomicBool::new(false);

/// Says whether servers map the tmpfs hot files of this process themselves (`file-4k`), or something else
/// only reads them (the UFFD handler, gVisor). The daemon says so once, as it starts. Mapped files
/// belong in 2 MiB pages ([`SHM_MAPPED`], [`HotEnv::settle`]).
pub fn set_mapped(on: bool) {
    MAPPED.store(on, Ordering::SeqCst);
}

/// [`set_mapped`].
pub fn mapped() -> bool {
    MAPPED.load(Ordering::SeqCst)
}

/// How long hot file `name` in the run directory `run` is, and how much of that are holes: RAM that it
/// takes once something is written there, or a server that maps it uses it. `None` where there is no such
/// file in RAM.
#[cfg(unix)]
pub fn len_and_holes(run: &Path, name: &str) -> Option<(u64, u64)> {
    let store = crate::store::Store::new(Path::new(""), run);
    let m = std::fs::metadata(store.shm_hot_dir().join(name)).ok()?;
    Some((m.len(), m.len().saturating_sub(taken(&m))))
}

/// What a file takes up.
#[cfg(unix)]
pub(super) fn taken(m: &std::fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::blocks(m) * 512
}

/// The ranges written so far, as `(start, end)`, in no order.
type Written = std::sync::Mutex<Vec<(u64, u64)>>;

/// Room held against every other admission until it is dropped ([`HotEnv::room`], or what a
/// [`HotFile`] holds until it is finished).
pub struct Hold {
    ram: u64,
    filler: Filler,
    _what: Box<dyn std::any::Any + Send>,
}

/// Records which VM fills held room ([`crate::instance::host::Placeholder::filler`]): what it has
/// taken is gone from `MemAvailable`, so it must not count as promised too. `None`: no VM does
/// (any more), and the room counts whole.
pub type Filler = crate::vm::Hook<Option<crate::instance::Reservation>>;

impl Hold {
    /// `what` holds `ram` bytes until it is dropped.
    pub fn new(ram: u64, what: impl std::any::Any + Send) -> Hold {
        Hold {
            ram,
            filler: Filler::default(),
            _what: Box::new(what),
        }
    }

    /// The same room, whose VM is told to `filler`.
    pub fn filled_by(mut self, filler: Filler) -> Hold {
        self.filler = filler;
        self
    }

    /// The same room; `then` is dropped right after it.
    pub fn then(self, then: impl std::any::Any + Send) -> Hold {
        Hold {
            // A tuple drops in order.
            _what: Box::new((self._what, then)),
            ..self
        }
    }

    pub fn filler(&self) -> Filler {
        self.filler.clone()
    }

    pub fn ram(&self) -> u64 {
        self.ram
    }
}

impl std::fmt::Debug for Hold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Hold({})", self.ram)
    }
}

#[derive(Debug)]
enum Inner {
    File(std::fs::File),
    #[cfg(target_os = "linux")]
    Map(linux::Mapping),
}

/// A hot file being made, emptied and removed when dropped before [`Unfinished::disarm`]. Emptied
/// first, or its pages would only come back with its last open descriptor, which any process the
/// daemon is just starting holds until its `exec`: after the pool was handed back
/// ([`HotEnv::release`]), so they would stay in the pool.
#[derive(Debug)]
pub struct Unfinished<'a>(Option<&'a Path>);

impl<'a> Unfinished<'a> {
    pub fn new(path: &'a Path) -> Unfinished<'a> {
        Unfinished(Some(path))
    }

    /// Keeps the file.
    pub fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for Unfinished<'_> {
    fn drop(&mut self) {
        if let Some(p) = self.0 {
            let _ = std::fs::OpenOptions::new()
                .write(true)
                .open(p)
                .and_then(|f| f.set_len(0));
            let _ = std::fs::remove_file(p);
        }
    }
}

impl HotFile {
    /// Creates (replacing) the hot file of `len` bytes, zero-filled.
    pub fn create(kind: &HotKind, path: &Path, len: u64) -> Result<HotFile> {
        let io = |e| PropelError::io("create", path, e);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(io)?;
            if *kind == HotKind::Disk {
                DiskDump::space(dir, len)?;
            }
        }
        let _ = std::fs::remove_file(path);
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(io)?;
        let mut huge = false;
        let inner = match kind {
            HotKind::Tmpfs => {
                f.set_len(len).map_err(io)?;
                huge = in_huge_pages(&f);
                Inner::File(f)
            }
            // Its room is taken now, all of it; what it doesn't need goes back once it is filled.
            HotKind::Disk => {
                let (f, _) = allocated(f, path, len)?;
                f.set_len(len).map_err(io)?;
                Inner::File(f)
            }
            #[cfg(target_os = "linux")]
            HotKind::Hugetlbfs => {
                if !len.is_multiple_of(PAGE) {
                    return Err(PropelError::Internal(format!(
                        "a hugetlbfs file must be a multiple of 2 MiB, not {len} bytes"
                    )));
                }
                f.set_len(len).map_err(io)?;
                Inner::Map(linux::Mapping::shared(f, len as usize).map_err(io)?)
            }
            other => {
                return Err(PropelError::EnvUnsupported {
                    message: format!("hot tier {:?} needs Linux", other.as_str()),
                    remedy: None,
                });
            }
        };
        Ok(HotFile {
            kind: kind.clone(),
            path: path.to_path_buf(),
            len,
            inner,
            hold: None,
            written: (*kind == HotKind::Disk).then(Written::default),
            huge,
        })
    }

    /// Opens hot file `path` of `kind`, which exists already with `len` bytes, to rewrite it in
    /// place ([`refill`]): a hugetlbfs one through a shared mapping (its pages reserved for it
    /// since it was created, so a write takes nothing more from the pool), a tmpfs one as a file.
    /// Nothing is created, removed or zeroed.
    pub fn open_existing(kind: &HotKind, path: &Path, len: u64) -> Result<HotFile> {
        let io = |e| PropelError::io("open", path, e);
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(io)?;
        let have = f.metadata().map_err(io)?.len();
        if have != len {
            return Err(PropelError::Internal(format!(
                "{} is {have} bytes, not the {len} it is rewritten with",
                path.display()
            )));
        }
        let inner = match kind {
            HotKind::Tmpfs | HotKind::Disk => Inner::File(f),
            #[cfg(target_os = "linux")]
            HotKind::Hugetlbfs if len > 0 => Inner::Map(linux::Mapping::shared(f, len as usize).map_err(io)?),
            #[cfg(target_os = "linux")]
            HotKind::Hugetlbfs => Inner::File(f),
            other => {
                return Err(PropelError::EnvUnsupported {
                    message: format!("hot tier {:?} needs Linux", other.as_str()),
                    remedy: None,
                });
            }
        };
        Ok(HotFile {
            kind: kind.clone(),
            path: path.to_path_buf(),
            len,
            inner,
            hold: None,
            written: None,
            huge: false,
        })
    }

    /// Keeps `hold` (the room its RAM was admitted with) until the file is finished or dropped: a
    /// tmpfs file is sparse, its RAM taken only as it fills, so meanwhile the hold is what keeps
    /// other admissions from counting that RAM as free.
    pub fn holding(mut self, hold: Hold) -> HotFile {
        self.hold = Some(hold);
        self
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Writes `data` at `off` (within the file).
    pub fn write_at(&mut self, off: u64, data: &[u8]) -> Result<()> {
        self.writer().write_at(off, data)
    }

    /// Copies the non-zero data of `src` (a file of at most this one's length) into it at the
    /// same offsets ([`scan_pages`]); returns `src`'s length and its non-zero bytes.
    pub fn fill_from(&mut self, src: &Path) -> Result<(u64, u64)> {
        let w = self.writer();
        scan_pages(src, |off, data| w.write_at(off, data))
    }

    /// Rehydrates the stored pages of `index` from its `mem.chunks` file `src` (every frame's
    /// sha256 checked) on up to [`crate::chunks::THREADS`] threads, each page decompressed
    /// straight into the hugetlbfs mapping (a tmpfs file gets only its non-zero 4 KiB runs).
    /// Stops at the first error, or once `cancel` is set (an error too). Returns the pages written.
    pub fn fill_chunks(
        &mut self,
        index: &crate::chunks::ChunkIndex,
        src: &std::fs::File,
        cancel: &AtomicBool,
    ) -> Result<u64> {
        // Its threads write disjoint pages only because the index is strictly increasing: never
        // trust a caller for that (two threads on one page would alias the mapping).
        index.validate().map_err(crate::chunks::ChunkError::into_propel)?;
        let w = self.writer();
        let count = index.pages.len();
        each_page(
            crate::chunks::THREADS,
            count as u64,
            || {
                let dec =
                    crate::chunks::FrameDecoder::new().map_err(crate::chunks::ChunkError::into_propel)?;
                Ok((dec, Vec::new()))
            },
            |(dec, scratch), pos| {
                if cancel.load(Ordering::Relaxed) {
                    return Err(PropelError::Internal(format!(
                        "{}: the rehydrate was cancelled",
                        w.path.display()
                    )));
                }
                let pos = pos as usize;
                let idx = index.pages[pos].idx;
                let len = index.page_len(idx) as usize;
                w.with_page(idx * index.page_bytes, len, scratch, |out| {
                    dec.decode(index, pos, src, out)
                        .map_err(crate::chunks::ChunkError::into_propel)
                })
            },
        )?;
        Ok(count as u64)
    }

    /// A handle that writes from several threads at once, each to its own range.
    fn writer(&mut self) -> HotWriter<'_> {
        let to = match &mut self.inner {
            Inner::File(f) => Target::File(f),
            #[cfg(target_os = "linux")]
            Inner::Map(m) => Target::Map(m.as_ptr() as usize, m.file()),
        };
        HotWriter {
            path: &self.path,
            len: self.len,
            to,
            written: self.written.as_ref(),
            huge: self.huge,
        }
    }

    /// Flushes and closes it.
    pub fn finish(self) -> Result<PathBuf> {
        match self.inner {
            Inner::File(f) => {
                let io = |e| PropelError::io("sync", &self.path, e);
                if let Some(w) = self.written {
                    let written = w.into_inner().unwrap_or_else(|p| p.into_inner());
                    keep_holes(&f, self.len, written).map_err(io)?;
                }
                crate::fsx::fsync(&f).map_err(io)?;
            }
            #[cfg(target_os = "linux")]
            Inner::Map(m) => drop(m),
        }
        Ok(self.path)
    }
}

/// Writes into a [`HotFile`] from several threads. Private: its one concurrent user,
/// [`HotFile::fill_from`], writes through [`scan_pages`], which hands each page to exactly one
/// thread, so the ranges never overlap.
#[derive(Debug)]
struct HotWriter<'a> {
    path: &'a Path,
    len: u64,
    to: Target<'a>,
    written: Option<&'a Written>,
    /// [`in_huge_pages`]: each 2 MiB block with data is taken whole before it is written, since some kernels
    /// (6.14 to 6.16) choose a page by the size of the write, and a guest's memory is written in pieces.
    huge: bool,
}

#[derive(Debug)]
enum Target<'a> {
    File(&'a std::fs::File),
    /// The mapping's address (its [`HotFile`] borrowed mutably for `'a`) and the file it maps.
    #[cfg(target_os = "linux")]
    Map(usize, &'a std::fs::File),
}

/// What [`HotWriter::rewrite`] found and did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Rewrote {
    /// The range held a non-zero byte before.
    was_nonzero: bool,
    /// It differed, and was written.
    wrote: bool,
}

impl HotWriter<'_> {
    fn check_range(&self, off: u64, len: usize) -> Result<()> {
        if off.checked_add(len as u64).is_none_or(|end| end > self.len) {
            return Err(PropelError::Internal(format!(
                "write of {len} bytes at {off} is beyond the {}-byte hot file",
                self.len
            )));
        }
        Ok(())
    }

    /// Fills the `len` bytes at `off` with `fill`: straight in the mapping (hugetlbfs), or in
    /// `scratch` and then written like [`HotWriter::write_at`] (tmpfs). Concurrent calls must
    /// fill disjoint ranges.
    fn with_page(
        &self,
        off: u64,
        len: usize,
        scratch: &mut Vec<u8>,
        fill: impl FnOnce(&mut [u8]) -> Result<()>,
    ) -> Result<()> {
        self.check_range(off, len)?;
        match &self.to {
            Target::File(_) => {
                scratch.resize(len, 0);
                fill(&mut scratch[..len])?;
                self.write_at(off, &scratch[..len])
            }
            #[cfg(target_os = "linux")]
            Target::Map(base, _) => {
                // SAFETY: `off..off + len` is inside the mapping (checked above), which outlives
                // `'a`; fills touch disjoint ranges, so no two threads write the same bytes.
                let page =
                    unsafe { std::slice::from_raw_parts_mut((*base as *mut u8).add(off as usize), len) };
                fill(page)
            }
        }
    }

    /// Makes the `len` bytes at `off` read as `data` (all zeros for `None`), writing only
    /// where they differ: through the mapping, a whole page that differs is copied (a zero one
    /// is read with `pread` first, which reads a hugetlbfs hole as zeros without allocating it);
    /// in a file, each [`ZERO_RUN`] block that differs is written. `touched` is set before the
    /// first write. Concurrent calls must rewrite disjoint ranges.
    fn rewrite(
        &self,
        off: u64,
        data: Option<&[u8]>,
        len: usize,
        scratch: &mut Vec<u8>,
        touched: &AtomicBool,
    ) -> Result<Rewrote> {
        self.check_range(off, len)?;
        let io = |e| PropelError::io("read", self.path, e);
        scratch.resize(len, 0);
        let now = &mut scratch[..len];
        match (&self.to, data) {
            #[cfg(target_os = "linux")]
            (Target::Map(base, _), Some(data)) => {
                // SAFETY: inside the mapping (checked above), which outlives `'a`; callers
                // rewrite disjoint ranges, so no other thread touches these bytes.
                let page =
                    unsafe { std::slice::from_raw_parts_mut((*base as *mut u8).add(off as usize), len) };
                if page == data {
                    return Ok(Rewrote {
                        was_nonzero: !is_zero(data),
                        wrote: false,
                    });
                }
                let was_nonzero = !is_zero(page);
                touched.store(true, Ordering::SeqCst);
                page.copy_from_slice(data);
                Ok(Rewrote {
                    was_nonzero,
                    wrote: true,
                })
            }
            #[cfg(target_os = "linux")]
            (Target::Map(base, f), None) => {
                crate::fsx::read_exact_at(f, now, off).map_err(io)?;
                let was_nonzero = !is_zero(now);
                if was_nonzero {
                    touched.store(true, Ordering::SeqCst);
                    // SAFETY: as above.
                    unsafe { std::ptr::write_bytes((*base as *mut u8).add(off as usize), 0, len) };
                }
                Ok(Rewrote {
                    was_nonzero,
                    wrote: was_nonzero,
                })
            }
            (Target::File(f), data) => {
                crate::fsx::read_exact_at(f, now, off).map_err(io)?;
                let zeros = [0u8; ZERO_RUN as usize];
                let mut wrote = false;
                let mut a = 0;
                while a < len {
                    let b = (a + ZERO_RUN as usize).min(len);
                    let want = data.map_or(&zeros[..b - a], |d| &d[a..b]);
                    if now[a..b] != *want {
                        touched.store(true, Ordering::SeqCst);
                        crate::fsx::write_all_at(f, want, off + a as u64)
                            .map_err(|e| PropelError::io("write", self.path, e))?;
                        wrote = true;
                    }
                    a = b;
                }
                Ok(Rewrote {
                    was_nonzero: !is_zero(now),
                    wrote,
                })
            }
        }
    }

    /// Writes `data` at `off` (within the file). Concurrent calls must write disjoint ranges. A
    /// hot file starts all zeros and each range is written once, so a tmpfs file is written only
    /// its non-zero [`ZERO_RUN`] blocks: its all-zero ones stay holes, which take no RAM (in 2 MiB pages:
    /// only where all 2 MiB are zero).
    fn write_at(&self, off: u64, data: &[u8]) -> Result<()> {
        self.check_range(off, data.len())?;
        match &self.to {
            Target::File(f) => {
                let runs = nonzero_runs(off, data);
                if self.huge && !runs.is_empty() {
                    let from = off / PAGE * PAGE;
                    let to = (off + data.len() as u64).next_multiple_of(PAGE).min(self.len);
                    ahead::take_range(f, from..to).map_err(|e| PropelError::io("allocate", self.path, e))?;
                }
                for &(a, b) in &runs {
                    crate::fsx::write_all_at(f, &data[a..b], off + a as u64)
                        .map_err(|e| PropelError::io("write", self.path, e))?;
                }
                if let Some(w) = self.written {
                    let runs = runs.iter().map(|&(a, b)| (off + a as u64, off + b as u64));
                    w.lock().unwrap_or_else(|p| p.into_inner()).extend(runs);
                }
                Ok(())
            }
            #[cfg(target_os = "linux")]
            Target::Map(base, _) => {
                // SAFETY: `off..off + len` is inside the mapping (checked above), which outlives
                // `'a`; writers touch disjoint ranges, so no two threads write the same bytes.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        data.as_ptr(),
                        (*base as *mut u8).add(off as usize),
                        data.len(),
                    );
                }
                Ok(())
            }
        }
    }
}

/// The gaps that writing only `written` leaves in a file of `len` bytes, ascending.
fn gaps(len: u64, mut written: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    written.sort_unstable();
    let mut gaps = Vec::new();
    let mut at = 0;
    for (start, end) in written.into_iter().chain([(len, len)]) {
        if start > at {
            gaps.push((at, start));
        }
        at = at.max(end);
    }
    gaps
}

/// Gives back the room of what was not `written` of the new file `f`, and keeps it from taking any: a dump's
/// file was allocated whole, and APFS fills gaps with zeroes as it writes a file out, all but those it is
/// told about.
fn keep_holes(f: &std::fs::File, len: u64, written: Vec<(u64, u64)>) -> std::io::Result<()> {
    gaps(len, written)
        .into_iter()
        .try_for_each(|(start, end)| ahead::keep_hole(f, start..end))
}

/// The block a tmpfs hot file skips when it is all zero: one 4 KiB page, the unit tmpfs
/// allocates (a guest's memory is a third zero pages, ~37 % of a JVM's image).
pub const ZERO_RUN: u64 = 4096;

/// The non-zero runs of `data`, written at file offset `off`: `(start, end)` indices into `data`,
/// ascending and coalesced, each block aligned to [`ZERO_RUN`] in the file (the edges may be
/// partial blocks).
pub fn nonzero_runs(off: u64, data: &[u8]) -> Vec<(usize, usize)> {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut a = 0;
    while a < data.len() {
        let to_edge = (ZERO_RUN - (off + a as u64) % ZERO_RUN) as usize;
        let b = (a + to_edge).min(data.len());
        if !is_zero(&data[a..b]) {
            match runs.last_mut() {
                Some(last) if last.1 == a => last.1 = b,
                _ => runs.push((a, b)),
            }
        }
        a = b;
    }
    runs
}

/// The new file `f` at `path` with its `len` bytes taken ([`ahead::take_room`]). If it can't be, it is gone,
/// and a full filesystem is a refusal ([`no_dump_room`]).
fn allocated(f: std::fs::File, path: &Path, len: u64) -> Result<(std::fs::File, bool)> {
    match ahead::take_room(&f, len) {
        Ok(taken) => Ok((f, taken)),
        Err(e) => {
            drop(f);
            let _ = std::fs::remove_file(path);
            if e.kind() != std::io::ErrorKind::StorageFull {
                return Err(PropelError::io("allocate", path, e));
            }
            let dir = path.parent().unwrap_or(path);
            Err(no_dump_room(
                if in_ram(dir) { DUMP_RAM } else { DUMP_SPACE },
                &dir.display().to_string(),
                ahead::room_wanted(len),
                fs_space(dir).map_or(0, |s| s.free),
            ))
        }
    }
}

/// The length of a file [`preallocate`] made for `len` bytes.
#[cfg(test)]
pub(crate) fn ahead_len(len: u64) -> u64 {
    if ahead::SIZED { len } else { 0 }
}

/// Allocates `len` bytes for a memory dump at `path` (created, or replaced) before the VM writes
/// it: Firecracker keeps a file of the right size and overwrites it in place, and so does the VM host
/// on macOS, so its dump then never waits on the filesystem allocating (and, on a `huge=always`
/// tmpfs, it gets 2 MiB pages). The space is taken now — admitted with the staging copy — before any
/// player is drained: a full filesystem refuses here (`capacity_exhausted`), never mid-dump. Where
/// the filesystem can't allocate ahead at all, the file is only sized. Returns whether it allocated.
///
/// On macOS the file stays empty ([`ahead::SIZED`]).
pub fn preallocate(path: &Path, len: u64) -> Result<bool> {
    let io = |e| PropelError::io("allocate", path, e);
    let _ = std::fs::remove_file(path);
    let f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(io)?;
    let (f, taken) = allocated(f, path, len)?;
    if !taken && ahead::SIZED {
        f.set_len(len).map_err(io)?;
    }
    Ok(taken)
}

/// [`HotEnv::prepare`] for the file at `path`, on the hot tier's tmpfs.
fn prepare(path: &Path) {
    #[cfg(target_os = "linux")]
    if mapped()
        && let Err(e) = std::fs::File::open(path).and_then(|f| huge::prepare(&f))
    {
        crate::logln!(
            "propel-engine serve: {}: not asked into 2 MiB pages: {e}",
            path.display()
        );
    }
    #[cfg(not(target_os = "linux"))]
    let _ = path;
}

/// What a dump is short of on a disk. Clients tell the disk from RAM by it (docs/api-v1.md).
pub const DUMP_SPACE: &str = "space for a memory dump in ";
/// The same on a tmpfs.
const DUMP_RAM: &str = "RAM for a memory dump in ";

/// Whether files in `dir` are in RAM: it is on a tmpfs.
#[cfg(target_os = "linux")]
fn in_ram(dir: &Path) -> bool {
    std::fs::File::open(dir).is_ok_and(|d| filesystem(&d) == Some(TMPFS_MAGIC))
}
#[cfg(not(target_os = "linux"))]
fn in_ram(_: &Path) -> bool {
    false
}

/// The refusal of a memory dump of `need` bytes in `dir` on the disk, which has `available` free.
pub(crate) fn no_dump_space(dir: &str, need: u64, available: u64) -> PropelError {
    no_dump_room(DUMP_SPACE, dir, need, available)
}

fn no_dump_room(what: &str, dir: &str, need: u64, available: u64) -> PropelError {
    PropelError::CapacityExhausted {
        unit: "MiB".into(),
        resource: format!("{what}{dir}"),
        need: need.div_ceil(1 << 20),
        available: available >> 20,
        retry_after_s: propel_proto::error::DEFAULT_RETRY_AFTER_S,
    }
}

/// Refuses ([`no_dump_space`]) unless `need` bytes are free on the filesystem holding `dir`; where
/// it can't say, the allocation decides.
fn dump_space(dir: &Path, need: u64) -> Result<()> {
    match fs_space(dir) {
        Some(s) if s.free < need => Err(no_dump_space(&dir.display().to_string(), need, s.free)),
        _ => Ok(()),
    }
}

/// The room on a filesystem, in bytes ([`fs_space`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FsSpace {
    /// Free to an unprivileged writer.
    pub free: u64,
    /// Its size.
    pub total: u64,
}

/// The room on the filesystem holding `dir`; `None` when unknown.
#[cfg(unix)]
pub fn fs_space(dir: &Path) -> Option<FsSpace> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut st = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
    // SAFETY: statvfs fills the struct it is given, for a NUL-terminated path.
    if unsafe { libc::statvfs(c.as_ptr(), st.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: initialised by the successful call above.
    let st = unsafe { st.assume_init() };
    #[allow(clippy::useless_conversion)] // c_ulong / fsblkcnt_t: 32 bits on some targets
    let bytes = |blocks| u64::from(blocks).saturating_mul(u64::from(st.f_frsize));
    Some(FsSpace {
        free: bytes(st.f_bavail),
        total: bytes(st.f_blocks),
    })
}

/// Waits for the room of a removed file. macOS gives a big one's back in pieces, the last of them up to tens
/// of milliseconds after the file is gone, so whoever asks at once for what it was removed for is refused.
/// (It may refuse it for some more once it counts as free: `take_room` of the VM host waits for that.) XFS takes
/// some milliseconds too, and Btrfs says nothing of it before its next commit, up to half a minute later.
pub(crate) struct RoomBack<'a> {
    dir: &'a Path,
    free: Option<u64>,
}

impl<'a> RoomBack<'a> {
    /// No more of it is coming when none has for this long.
    const QUIET: Duration = Duration::from_millis(100);
    /// The most it waits: others give room back too.
    const MOST: Duration = Duration::from_secs(1);

    /// Before the removal of a file on the filesystem holding `dir`.
    pub fn before(dir: &'a Path) -> RoomBack<'a> {
        RoomBack {
            dir,
            free: fs_space(dir).map(|s| s.free),
        }
    }

    /// Once it is gone: until the `bytes` that somebody was short of are free besides, or no more get free.
    pub fn wait(self, bytes: u64) {
        let Some(before) = self.free else { return };
        #[cfg(target_os = "linux")]
        commit_if_btrfs(self.dir);
        let began = Instant::now();
        let (mut most, mut since) = (before, began);
        while let Some(now) = fs_space(self.dir).map(|s| s.free) {
            if now >= before.saturating_add(bytes)
                || since.elapsed() >= Self::QUIET
                || began.elapsed() >= Self::MOST
            {
                return;
            }
            if now > most {
                (most, since) = (now, Instant::now());
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

/// `<linux/magic.h>`.
#[cfg(target_os = "linux")]
const TMPFS_MAGIC: i64 = 0x0102_1994;
#[cfg(target_os = "linux")]
const BTRFS_MAGIC: i64 = 0x9123_683e;

/// Which kind of filesystem `file` is on.
#[cfg(target_os = "linux")]
fn filesystem(file: &std::fs::File) -> Option<i64> {
    use std::os::fd::AsRawFd;
    let mut st = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: fstatfs fills the struct it is given, for a descriptor that is open here.
    if unsafe { libc::fstatfs(file.as_raw_fd(), st.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: initialised by the successful call above.
    let st = unsafe { st.assume_init() };
    #[allow(clippy::unnecessary_cast)] // another type on some targets: each holds the magic
    Some(st.f_type as i64)
}

/// Has the filesystem of `dir` commit what it has, if that is Btrfs.
#[cfg(target_os = "linux")]
fn commit_if_btrfs(dir: &Path) {
    use std::os::fd::AsRawFd;
    let Ok(d) = std::fs::File::open(dir) else { return };
    if filesystem(&d) == Some(BTRFS_MAGIC) {
        // SAFETY: a descriptor that is open here. Whoever asks for the room hears if there is none.
        unsafe { libc::syncfs(d.as_raw_fd()) };
    }
}

/// Windows (never a dump's host): unknown.
#[cfg(not(unix))]
pub fn fs_space(_: &Path) -> Option<FsSpace> {
    None
}

/// What installing a hot tier did.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct HotInstall {
    pub kind: HotKind,
    pub path: PathBuf,
    pub bytes: u64,
    pub nonzero_bytes: u64,
    /// The whole install.
    pub ms: f64,
    /// Of it, creating the hot file: growing the 2 MiB pool for it (hugetlbfs).
    pub alloc_ms: f64,
}

/// A read-only shared mapping of a whole file.
pub(crate) struct View {
    ptr: *const u8,
    len: usize,
}

// SAFETY: a read-only mapping, only ever read.
unsafe impl Sync for View {}

impl View {
    /// On Windows (never a hot tier's host: only tests reach it there) a copy of the file.
    #[cfg(not(unix))]
    fn map(f: &std::fs::File, len: usize) -> std::io::Result<View> {
        let mut b = vec![0u8; len].into_boxed_slice();
        crate::fsx::read_exact_at(f, &mut b, 0)?;
        Ok(View {
            ptr: Box::into_raw(b).cast::<u8>().cast_const(),
            len,
        })
    }

    #[cfg(unix)]
    pub(crate) fn map(f: &std::fs::File, len: usize) -> std::io::Result<View> {
        use std::os::fd::AsRawFd;
        // SAFETY: a fresh read-only mapping of `len` (> 0) bytes of an open file.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                f.as_raw_fd(),
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        Ok(View { ptr: p.cast(), len })
    }

    pub(crate) fn slice(&self) -> &[u8] {
        // SAFETY: `ptr` maps `len` bytes for as long as `self` lives.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for View {
    fn drop(&mut self) {
        // SAFETY: unmapping exactly what `map` mapped.
        #[cfg(unix)]
        unsafe {
            libc::munmap(self.ptr as *mut libc::c_void, self.len)
        };
        // SAFETY: the box `map` leaked, of `len` bytes.
        #[cfg(not(unix))]
        drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(self.ptr.cast_mut(), self.len)) });
    }
}

/// `lseek`: where the next data (`SEEK_DATA`) or hole (`SEEK_HOLE`) of `f` starts, at `from` or after it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn seek(f: &std::fs::File, from: u64, whence: libc::c_int) -> std::io::Result<u64> {
    use std::os::fd::AsRawFd;
    // SAFETY: lseek on an open descriptor; it only moves the file offset.
    let r = unsafe { libc::lseek(f.as_raw_fd(), from as libc::off_t, whence) };
    u64::try_from(r).map_err(|_| std::io::Error::last_os_error())
}

/// Whether `f` holds nothing from `from` to `to`, both within it. `false` where the filesystem can't say.
#[cfg(unix)]
pub fn is_hole(f: &std::fs::File, from: u64, to: u64) -> bool {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        match seek(f, from, libc::SEEK_DATA) {
            Ok(data) => data >= to,
            // No data past `from`.
            Err(e) => e.raw_os_error() == Some(libc::ENXIO),
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (f, from, to);
        false
    }
}

/// The byte ranges of `f` (`len` bytes) that hold data, ascending and clipped to `len`: the
/// file without its holes (`SEEK_DATA` / `SEEK_HOLE`). The whole file when the filesystem can't
/// say.
pub fn data_extents(f: &std::fs::File, len: u64) -> Vec<(u64, u64)> {
    let all = || if len == 0 { Vec::new() } else { vec![(0, len)] };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let mut extents = Vec::new();
        let mut at = 0;
        while at < len {
            let data = match seek(f, at, libc::SEEK_DATA) {
                Ok(d) => d,
                // No data past `at`.
                Err(e) if e.raw_os_error() == Some(libc::ENXIO) => break,
                Err(_) => return all(),
            };
            let Ok(hole) = seek(f, data, libc::SEEK_HOLE) else {
                return all();
            };
            let end = hole.min(len);
            if data < end {
                extents.push((data, end));
            }
            at = hole.max(data + 1);
        }
        extents
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = f;
        all()
    }
}

/// The indices of the [`PAGE`]s that `extents` ([`data_extents`]) touch, ascending, once each.
pub fn extent_pages(extents: &[(u64, u64)]) -> Vec<u64> {
    let mut pages: Vec<u64> = Vec::new();
    for &(a, b) in extents {
        let from = pages.last().map_or(a / PAGE, |&l| (a / PAGE).max(l + 1));
        pages.extend(from..b.div_ceil(PAGE));
    }
    pages
}

/// Calls `page(off, data)` for the data of every [`PAGE`] of `src` with a non-zero byte, from
/// up to [`COPY_THREADS`] threads (each page by exactly one thread). Only data extents are read:
/// `data` is a non-zero extent's part of the page (the whole page in a file without holes; a
/// short last page is passed short), and what is left out reads as zeros. Returns the file's
/// length and the bytes of its non-zero pages; the first error from `page` stops the scan and is
/// returned.
pub fn scan_pages(src: &Path, page: impl Fn(u64, &[u8]) -> Result<()> + Sync) -> Result<(u64, u64)> {
    let f = std::fs::File::open(src).map_err(|e| PropelError::io("read", src, e))?;
    let len = f.metadata().map_err(|e| PropelError::io("read", src, e))?.len();
    if len == 0 {
        return Ok((0, 0));
    }
    let extents = data_extents(&f, len);
    let pages = extent_pages(&extents);
    let view = View::map(&f, len as usize).map_err(|e| PropelError::io("map", src, e))?;
    let nonzero = AtomicU64::new(0);
    let mem = view.slice();
    each_page(
        COPY_THREADS,
        pages.len() as u64,
        || Ok(()),
        |(), i| {
            let p = pages[i as usize];
            let (start, end) = (p * PAGE, ((p + 1) * PAGE).min(len));
            // The extents that reach into this page: the first one ending after its start on.
            let first = extents.partition_point(|&(_, b)| b <= start);
            let mut counted = false;
            for &(a, b) in extents[first..].iter().take_while(|&&(a, _)| a < end) {
                let (a, b) = (a.max(start), b.min(end));
                let data = &mem[a as usize..b as usize];
                if is_zero(data) {
                    continue;
                }
                if !counted {
                    nonzero.fetch_add(end - start, Ordering::Relaxed);
                    counted = true;
                }
                page(a, data)?;
            }
            Ok(())
        },
    )?;
    Ok((len, nonzero.into_inner()))
}

/// Runs `each(state, i)` once for every `i` in `0..count`, on up to `threads` threads (fewer for
/// little work, [`crate::chunks::threads_for`]), each with its own `init()`. The first error stops
/// them all and is returned.
fn each_page<S>(
    threads: usize,
    count: u64,
    init: impl Fn() -> Result<S> + Sync,
    each: impl Fn(&mut S, u64) -> Result<()> + Sync,
) -> Result<()> {
    let next = AtomicU64::new(0);
    let stop = AtomicBool::new(false);
    let failed: Mutex<Option<PropelError>> = Mutex::new(None);
    let run = || -> Result<()> {
        let mut state = init()?;
        while !stop.load(Ordering::Relaxed) {
            let i = next.fetch_add(1, Ordering::Relaxed);
            if i >= count {
                break;
            }
            each(&mut state, i)?;
        }
        Ok(())
    };
    let work = || {
        if let Err(e) = run() {
            stop.store(true, Ordering::Relaxed);
            failed.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert(e);
        }
    };
    let threads = crate::chunks::threads_for(threads, count);
    std::thread::scope(|s| {
        for _ in 1..threads {
            s.spawn(work);
        }
        work();
    });
    match failed.into_inner().unwrap_or_else(|e| e.into_inner()) {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Makes a snapshot's `dump` its hot tier at `dst`, the dump consumed: one that is a file like the
/// tier's own is renamed (one filesystem, no copy); any other is copied into a file `env` makes room
/// for first. For a checkpoint or a hibernate, whose players wait ([`HotEnv::settle`]).
pub fn install(env: &dyn HotEnv, kind: &HotKind, dump: Dump<'_>, dst: &Path) -> Result<HotInstall> {
    install_as(env, kind, dump, dst, true, None, &mut |len, vm| {
        env.create(kind, dst, len, vm)
    })
}

/// The snapshot whose hot file is at `path` (`<id>.mem`).
pub fn id_of(path: &Path) -> String {
    path.file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

/// [`install`] for a build, which no player waits for: a copied dump's file is made by `create(bytes, vm)`
/// (it waits for room), taking over `vm`, the room of the VM it was dumped from ([`HotEnv::create`]). That may
/// be one of another kind than `kind`, elsewhere than at `dst`: what is returned says where the tier is.
pub fn install_with(
    env: &dyn HotEnv,
    kind: &HotKind,
    dump: Dump<'_>,
    dst: &Path,
    vm: Option<Hold>,
    create: &mut dyn FnMut(u64, &mut Option<Hold>) -> Result<HotFile>,
) -> Result<HotInstall> {
    install_as(env, kind, dump, dst, false, vm, create)
}

/// [`scan_pages`] of the dump at `path` alone. On a tmpfs its [`PAGE`]s of zeros are given back too: it was
/// allocated whole, and a hot file has none of them.
fn count_pages(path: &Path, in_ram: bool) -> Result<(u64, u64)> {
    let data = Written::default();
    let counted = scan_pages(path, |at, _| {
        let page = at / PAGE * PAGE;
        data.lock()
            .unwrap_or_else(|p| p.into_inner())
            .push((page, page + PAGE));
        Ok(())
    })?;
    if in_ram {
        let data = data.into_inner().unwrap_or_else(|p| p.into_inner());
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .and_then(|f| keep_holes(&f, counted.0, data))
            .map_err(|e| PropelError::io("give back the zeros of", path, e))?;
    }
    Ok(counted)
}

/// [`install`] and [`install_with`]; `waits`: somebody does ([`HotEnv::settle`]).
fn install_as(
    env: &dyn HotEnv,
    kind: &HotKind,
    dump: Dump<'_>,
    dst: &Path,
    waits: bool,
    mut vm: Option<Hold>,
    create: &mut dyn FnMut(u64, &mut Option<Hold>) -> Result<HotFile>,
) -> Result<HotInstall> {
    let t = Instant::now();
    let mut alloc_ms = 0.0;
    let ((bytes, nonzero_bytes), kind, path) = match (kind, dump) {
        (HotKind::Tmpfs | HotKind::Disk, Dump::InPlace { path: mem, .. }) => {
            drop(vm);
            env.check(kind)?;
            if let Some(dir) = dst.parent() {
                std::fs::create_dir_all(dir).map_err(|e| PropelError::io("create", dir, e))?;
            }
            // In its place before its zeros go back: from then on what servers may fill of its holes is
            // promised to it there ([`crate::room::of_holes`]), so nobody is let in on that.
            std::fs::rename(mem, dst).map_err(|e| PropelError::io("rename", mem, e))?;
            let guard = Unfinished::new(dst);
            let counted = count_pages(dst, *kind == HotKind::Tmpfs)?;
            if *kind == HotKind::Disk {
                // It outlives a crash of the host, so it must be whole after one.
                std::fs::File::open(dst)
                    .and_then(|f| crate::fsx::fsync(&f))
                    .map_err(|e| PropelError::io("sync", dst, e))?;
            }
            env.settle(kind, dst, &id_of(dst), waits);
            guard.disarm();
            (counted, kind.clone(), dst.to_path_buf())
        }
        _ => {
            let len = std::fs::metadata(dump.path())
                .map_err(|e| PropelError::io("read", dump.path(), e))?
                .len();
            let guard = Unfinished::new(dst);
            let ta = Instant::now();
            let hot = create(len, &mut vm)?;
            guard.disarm();
            alloc_ms = crate::boot::ms(ta.elapsed());
            let (kind, path) = (hot.kind.clone(), hot.path.clone());
            let guard = Unfinished::new(&path);
            let counted = fill(hot, dump)?;
            env.settle(&kind, &path, &id_of(&path), waits);
            guard.disarm();
            (counted, kind, path)
        }
    };
    Ok(HotInstall {
        kind,
        path,
        bytes,
        nonzero_bytes,
        ms: crate::boot::ms(t.elapsed()),
        alloc_ms,
    })
}

/// Copies a memory dump into `hot` (created ahead, its pages already admitted: a checkpoint
/// creates it before it drains anyone), finishes it and removes the dump. `(bytes, nonzero
/// bytes)`. A failure leaves `hot`'s file for the caller to remove.
pub fn fill(mut hot: HotFile, dump: Dump<'_>) -> Result<(u64, u64)> {
    let counted = match dump {
        Dump::InPlace { path, .. } => hot.fill_from(path)?,
        Dump::Disk(_) => {
            let src = DumpReader::open(dump)?;
            let w = hot.writer();
            let nonzero = AtomicU64::new(0);
            each_page(
                COPY_THREADS,
                src.pages(),
                || Ok(Vec::new()),
                |buf, p| {
                    if let Some(data) = src.page(p, buf)? {
                        nonzero.fetch_add(data.len() as u64, Ordering::Relaxed);
                        w.write_at(p * PAGE, data)?;
                    }
                    Ok(())
                },
            )?;
            dump.check_read()?;
            (src.len, nonzero.into_inner())
        }
    };
    hot.finish()?;
    let _ = std::fs::remove_file(dump.path());
    Ok(counted)
}

/// Kept free on the store's filesystem beside a memory dump staged there: what running volumes
/// (sparse images on it) and other commits may still write while it lasts.
pub const DUMP_HEADROOM: u64 = 512 << 20;

/// A memory dump staged on the store's disk, its blocks taken before the VM writes it.
#[derive(Debug)]
pub struct DiskDump {
    path: PathBuf,
    /// Open since before the first write: a writeback the disk fails is reported to it, however
    /// long before it is asked ([`DiskDump::check_written`]).
    file: std::fs::File,
}

impl DiskDump {
    /// Refuses (`capacity_exhausted`) unless `need` bytes are free in `dir` and [`DUMP_HEADROOM`]
    /// beside them. Takes nothing.
    pub fn space(dir: &Path, need: u64) -> Result<()> {
        dump_space(dir, ahead::room_wanted(need).max(need + DUMP_HEADROOM))
    }

    /// Allocates `len` bytes for a dump at `path`. Refused (`capacity_exhausted`) unless
    /// [`DUMP_HEADROOM`] stays free beside it, and where the filesystem can't allocate ahead: a
    /// dump that ran out of space would do so with its VM already paused, never to resume.
    pub fn allocate(path: &Path, len: u64) -> Result<DiskDump> {
        let dir = path.parent().unwrap_or(path);
        DiskDump::space(dir, len)?;
        if !preallocate(path, len)? && len > 0 && ahead::TAKES {
            let _ = std::fs::remove_file(path);
            return Err(no_dump_space(
                &format!("{} (its filesystem can't allocate space ahead)", dir.display()),
                len,
                0,
            ));
        }
        let file = std::fs::File::open(path).map_err(|e| PropelError::io("open", path, e))?;
        Ok(DiskDump {
            path: path.to_path_buf(),
            file,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Fails if the disk refused any of the dump: nobody syncs it, so what was written may
    /// have been dropped from the page cache unwritten and read back as zeros. Asked once all of
    /// it was read; waits for none of what is still being written (already read from memory).
    fn check_written(&self) -> Result<()> {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            // Waits for the first byte's page alone, then reports an error of the whole file's.
            // SAFETY: sync_file_range on an open descriptor.
            let r = unsafe {
                libc::sync_file_range(self.file.as_raw_fd(), 0, 1, libc::SYNC_FILE_RANGE_WAIT_BEFORE)
            };
            if r != 0 {
                return Err(PropelError::io(
                    "write",
                    &self.path,
                    std::io::Error::last_os_error(),
                ));
            }
        }
        Ok(())
    }
}

/// Where a VM's memory was dumped, for [`fill`] and [`refill`].
#[derive(Debug, Clone, Copy)]
pub enum Dump<'a> {
    /// Beside the hot tiers of its kind, which it becomes one of by a rename; or, in RAM, is copied
    /// into, read through a mapping, its holes skipped.
    InPlace { path: &'a Path, on_disk: bool },
    /// On the store's disk for want of RAM: read with `pread`, since a disk error under a mapping is a `SIGBUS`,
    /// which would end the daemon and every VM with it.
    Disk(&'a DiskDump),
}

impl<'a> Dump<'a> {
    /// A file on tmpfs.
    pub fn in_ram(path: &'a Path) -> Dump<'a> {
        Dump::InPlace { path, on_disk: false }
    }

    pub fn path(&self) -> &Path {
        match self {
            Dump::InPlace { path, .. } => path,
            Dump::Disk(d) => &d.path,
        }
    }

    /// Where it is, as a snapshot's stats say it ([`crate::staging::STAT`]).
    pub fn place(&self) -> propel_proto::api::DumpStaging {
        match self {
            Dump::InPlace { on_disk: false, .. } => propel_proto::api::DumpStaging::Ram,
            Dump::InPlace { on_disk: true, .. } | Dump::Disk(_) => propel_proto::api::DumpStaging::Disk,
        }
    }

    /// Asked once every byte was read, before anything made of it is committed: fails if what was
    /// read may not be what was dumped.
    pub fn check_read(&self) -> Result<()> {
        match self {
            Dump::InPlace { .. } => Ok(()),
            Dump::Disk(d) => d.check_written(),
        }
    }
}

/// Reads a dump page by page, from several threads.
struct DumpReader<'a> {
    dump: Dump<'a>,
    len: u64,
    /// [`Dump::InPlace`]'s mapping (none when empty) and the [`PAGE`]s that have data: a hole is never
    /// read through the mapping, which would allocate it.
    ram: Option<(View, Vec<u64>)>,
}

impl<'a> DumpReader<'a> {
    fn open(dump: Dump<'a>) -> Result<DumpReader<'a>> {
        let io = |what, e| PropelError::io(what, dump.path(), e);
        let opened;
        let f = match dump {
            Dump::InPlace { path, .. } => {
                opened = std::fs::File::open(path).map_err(|e| io("read", e))?;
                &opened
            }
            Dump::Disk(d) => &d.file,
        };
        let len = f.metadata().map_err(|e| io("read", e))?.len();
        let ram = match dump {
            Dump::InPlace { .. } if len > 0 => {
                let view = View::map(f, len as usize).map_err(|e| io("map", e))?;
                Some((view, extent_pages(&data_extents(f, len))))
            }
            _ => None,
        };
        Ok(DumpReader { dump, len, ram })
    }

    fn pages(&self) -> u64 {
        self.len.div_ceil(PAGE)
    }

    /// Page `p` (a last one short), or `None` when it is all zeros; `buf` is this thread's.
    fn page<'b>(&'b self, p: u64, buf: &'b mut Vec<u8>) -> Result<Option<&'b [u8]>> {
        let (a, b) = (p * PAGE, ((p + 1) * PAGE).min(self.len));
        let data = match (&self.dump, &self.ram) {
            (Dump::Disk(d), _) => {
                buf.resize((b - a) as usize, 0);
                crate::fsx::read_exact_at(&d.file, buf, a)
                    .map_err(|e| PropelError::io("read", &d.path, e))?;
                buf.as_slice()
            }
            (Dump::InPlace { .. }, Some((view, data))) if data.binary_search(&p).is_ok() => {
                &view.slice()[a as usize..b as usize]
            }
            (Dump::InPlace { .. }, _) => return Ok(None),
        };
        Ok((!is_zero(data)).then_some(data))
    }
}

/// What [`refill`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Refilled {
    /// The memory's size.
    pub bytes: u64,
    /// Of it, the bytes of the dump's non-zero [`PAGE`]s.
    pub nonzero_bytes: u64,
    /// The bytes of the pages that differed, and were written.
    pub changed_bytes: u64,
}

/// Rewrites `hot` — a hot file that already holds other memory, a parent's handed to its
/// checkpoint ([`crate::snapshots::rehome_take`]) of which `was_nonzero` bytes aren't zero — in
/// place into the memory dumped at `dump`, writing only the [`PAGE`]s that differ
/// ([`HotWriter::rewrite`]): a dump page that is all zero over a page that is too costs a `pread`
/// and nothing else, so a hugetlbfs hole stays a hole. From up to [`COPY_THREADS`] threads, each
/// page by one. `touched` is set before the first write: until then the file is what it was,
/// byte for byte. It must be written only while nothing else maps it (its VM is gone). `own`,
/// when known ([`own_pages_of`], read once the paused VM was dumped), says which pages that VM
/// had of its own: every other page of the dump is the file's, and neither is read. The dump is
/// removed once it is done; a failure leaves both for the caller's guards.
pub fn refill(
    mut hot: HotFile,
    dump: Dump<'_>,
    own: Option<&[bool]>,
    was_nonzero: u64,
    touched: &AtomicBool,
) -> Result<Refilled> {
    let src = DumpReader::open(dump)?;
    if src.len != hot.len {
        return Err(PropelError::Internal(format!(
            "the dump {} is {} bytes, the hot file {} is {}",
            dump.path().display(),
            src.len,
            hot.path.display(),
            hot.len
        )));
    }
    let w = hot.writer();
    // The non-zero bytes of the pages compared, as they were and as they are now.
    let (before, after) = (AtomicU64::new(0), AtomicU64::new(0));
    let changed = AtomicU64::new(0);
    each_page(
        COPY_THREADS,
        src.pages(),
        || Ok((Vec::new(), Vec::new())),
        |(buf, scratch), p| {
            if own.is_some_and(|o| o.get(p as usize) == Some(&false)) {
                return Ok(());
            }
            let off = p * PAGE;
            let len = PAGE.min(src.len - off);
            let data = src.page(p, buf)?;
            let r = w.rewrite(off, data, len as usize, scratch, touched)?;
            for (is, count) in [
                (r.was_nonzero, &before),
                (data.is_some(), &after),
                (r.wrote, &changed),
            ] {
                if is {
                    count.fetch_add(len, Ordering::Relaxed);
                }
            }
            Ok(())
        },
    )?;
    dump.check_read()?;
    let bytes = src.len;
    drop(src);
    hot.finish()?;
    let _ = std::fs::remove_file(dump.path());
    Ok(Refilled {
        bytes,
        nonzero_bytes: (was_nonzero + after.into_inner()).saturating_sub(before.into_inner()),
        changed_bytes: changed.into_inner(),
    })
}

/// `/proc/<pid>/pagemap`: the page is present.
const PM_PRESENT: u64 = 1 << 63;
/// … a file's page (or shared anonymous): for a private file mapping, not copied on write.
const PM_FILE: u64 = 1 << 61;
/// The page `/proc/<pid>/pagemap` has one entry (8 bytes) per.
#[cfg(target_os = "linux")]
const PAGEMAP_PAGE: u64 = 4096;

/// The mappings in `/proc/<pid>/maps` (`maps`) of the file with device `(major, minor)` and inode
/// `ino`: `(start, end, file offset)` of each.
pub fn file_mappings(maps: &str, dev: (u64, u64), ino: u64) -> Vec<(u64, u64, u64)> {
    maps.lines()
        .filter_map(|l| {
            // `start-end perms offset major:minor inode [path]`, numbers in hex but the inode.
            let mut f = l.split_whitespace();
            let (range, _perms, off, d, i) = (f.next()?, f.next()?, f.next()?, f.next()?, f.next()?);
            let (start, end) = range.split_once('-')?;
            let (maj, min) = d.split_once(':')?;
            let hex = |s: &str| u64::from_str_radix(s, 16).ok();
            ((hex(maj)?, hex(min)?) == dev && i.parse::<u64>().ok()? == ino).then_some((
                hex(start)?,
                hex(end)?,
                hex(off)?,
            ))
        })
        .collect()
}

/// Whether a `/proc/<pid>/pagemap` entry of a private file mapping, once the whole mapping was
/// read, is a page that may differ from the file: anything but the file's page, present.
/// Copied on write, or a hole read: the process's own. Not there: every page was just read, so
/// it was swapped out or is being migrated, and what it holds can't be told.
pub fn pagemap_own(entry: u64) -> bool {
    entry & PM_PRESENT == 0 || entry & PM_FILE == 0
}

/// For each [`PAGE`] of a `len`-byte file a process maps privately at `mappings`
/// ([`file_mappings`]), whether that process may see it differently from the file: `entry(addr)`
/// is the pagemap entry of the address (`None`: unreadable, and so is the whole answer). A page
/// no mapping covers is counted as one that may differ; no mapping at all is no answer.
pub fn own_pages(
    len: u64,
    mappings: &[(u64, u64, u64)],
    mut entry: impl FnMut(u64) -> Option<u64>,
) -> Option<Vec<bool>> {
    if mappings.is_empty() {
        return None;
    }
    let pages = len.div_ceil(PAGE);
    let mut own = vec![true; usize::try_from(pages).ok()?];
    let mut seen = vec![false; own.len()];
    for &(start, end, off) in mappings {
        let file_end = off + end.saturating_sub(start);
        // The pages it maps whole; a short last page whole when it reaches the file's end.
        let first = off.div_ceil(PAGE);
        let last = if file_end >= len { pages } else { file_end / PAGE }.min(pages);
        for p in first..last {
            let i = usize::try_from(p).ok()?;
            // Copied on write (or not) as a whole page: its first 4 KiB says for all of it.
            let o = pagemap_own(entry(start + (p * PAGE - off))?);
            // Mapped twice: either mapping's own copy counts.
            own[i] = if seen[i] { own[i] || o } else { o };
            seen[i] = true;
        }
    }
    Some(own)
}

/// The [`PAGE`]s of hot file `hot` that Firecracker process `pid` (paused, its memory dumped:
/// nothing changes it any more — the dump request itself still does, so never asked before it)
/// may see differently from the file ([`own_pages`]): what it maps of the file is copy-on-write,
/// so every other page reads exactly as the file does, and a [`refill`] skips it. A hole of the
/// file the dump read counts as its own (the kernel faulted a zero page in): compared, to no
/// effect. `None` when it can't tell (no mapping found, `/proc` unreadable): every page is
/// compared.
#[cfg(target_os = "linux")]
pub fn own_pages_of(pid: u32, hot: &Path) -> Option<Vec<bool>> {
    use std::os::unix::fs::MetadataExt;
    let md = std::fs::metadata(hot).ok()?;
    let dev = (u64::from(libc::major(md.dev())), u64::from(libc::minor(md.dev())));
    let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).ok()?;
    let mappings = file_mappings(&maps, dev, md.ino());
    let pagemap = std::fs::File::open(format!("/proc/{pid}/pagemap")).ok()?;
    own_pages(md.len(), &mappings, |addr| {
        let mut b = [0u8; 8];
        crate::fsx::read_exact_at(&pagemap, &mut b, addr / PAGEMAP_PAGE * 8).ok()?;
        Some(u64::from_ne_bytes(b))
    })
}

/// Nothing here tells: every page is compared.
#[cfg(not(target_os = "linux"))]
pub fn own_pages_of(_: u32, _: &Path) -> Option<Vec<bool>> {
    None
}

/// The dump tmpfs's mount options, the first the kernel takes: `huge=always` (2 MiB pages: a
/// 2 GiB dump into a preallocated file in ~0.15 s rather than ~0.8 s into a fresh 4 KiB one),
/// else plain tmpfs. Only memory dumps live there: a small file on it would take a whole 2 MiB.
pub const DUMP_MOUNT: [&str; 2] = ["size=50%,mode=0755,huge=always", "size=50%,mode=0755"];

/// How `/run/propel/shm` is mounted where its hot files are only read (`uffd-4k`, gVisor, and beside a
/// hugetlbfs hot tier): small pages, so a file's zero pages take no RAM.
pub const SHM_READ: [&str; 1] = ["size=50%"];
/// What makes it so again once servers mapped its files. Half of the RAM may be too little for what is
/// there now.
const SHM_READ_AGAIN: [&str; 2] = ["size=50%,huge=never", "huge=never"];
/// Where servers map its hot files themselves (`file-4k`); the first the kernel takes.
///
/// `within_size` puts a file into 2 MiB pages as far as it is long, and a hot file has its length before
/// it is written. `always` would give 2 MiB to each of the small files that a build stages there too.
///
/// Its size is all of the RAM, because a server that reads a hole of the file fills it: on a full tmpfs
/// that is a `SIGBUS`, the server's end. What may go there is admitted against the RAM instead
/// ([`crate::room::of_holes`]).
pub const SHM_MAPPED: [&str; 2] = ["size=100%,huge=within_size", "size=100%"];

/// The change a mounted `/run/propel/shm` needs, whose options are `options` ([`Mount::options`]), to be
/// one whose files servers map (`mapped`) or don't: what to remount it with, the first the kernel takes. An
/// older engine mounted it, or this one for another backing. The files on it stay, in the pages they have.
/// Its `huge=` alone tells, since its size is always given with that.
pub fn shm_change(options: &str, mapped: bool) -> Option<[&'static str; 2]> {
    // The kernel leaves `never` out.
    let huge = options.split(',').find_map(|o| o.strip_prefix("huge="));
    match (mapped, huge.unwrap_or("never")) {
        (true, "within_size") | (false, "never") => None,
        (true, _) => Some(SHM_MAPPED),
        (false, _) => Some(SHM_READ_AGAIN),
    }
}

/// How much of the snapshots in `store`'s tmpfs hot tier is in 2 MiB pages, for `doctor`, which isn't
/// the daemon.
pub fn mapped_share(store: &crate::store::Store) -> std::io::Result<Share> {
    let mut all = Share::default();
    #[cfg(target_os = "linux")]
    for path in super::children(&store.shm_hot_dir()) {
        // Not one that is still being written, which may shrink again.
        if !crate::store::data::is_hot(&super::file_name(&path)) {
            continue;
        }
        match std::fs::File::open(&path) {
            Ok(f) => all = all + huge::measure(&f)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (store, &mut all);
    Ok(all)
}

/// Calls `try_one` with each of `attempts` in turn until one succeeds; returns its index, or the
/// last error (an empty list: `InvalidInput`).
pub fn first_accepted(
    attempts: &[&str],
    mut try_one: impl FnMut(&str) -> std::io::Result<()>,
) -> std::io::Result<usize> {
    let mut last = std::io::Error::from(std::io::ErrorKind::InvalidInput);
    for (i, a) in attempts.iter().enumerate() {
        match try_one(a) {
            Ok(()) => return Ok(i),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// Whether a hot file is present with the snapshot's memory size.
pub fn present(path: &Path, bytes: u64) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() == bytes)
}

/// A mountinfo path field decoded: the kernel writes space, tab, newline and backslash as
/// `\040`, `\011`, `\012` and `\134`.
fn unescape_mountinfo(field: &str) -> String {
    let b = field.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let oct = b
            .get(i + 1..i + 4)
            .filter(|d| b[i] == b'\\' && d.iter().all(|c| (b'0'..=b'7').contains(c)));
        match oct {
            Some(d) => {
                out.push(d.iter().fold(0u8, |acc, c| acc.wrapping_mul(8) + (c - b'0')));
                i += 4;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The source the daemon's own mounts (the hot tier's hugetlbfs and tmpfs) carry, by which
/// `uninstall --purge` tells them from anyone else's.
pub const MOUNT_SOURCE: &str = "propel";

/// Whether `/proc/self/mountinfo` shows a `fstype` filesystem mounted exactly at `path` (which
/// must be canonical: mountinfo records the resolved path).
pub fn mounted(mountinfo: &str, path: &Path, fstype: &str) -> bool {
    mounts(mountinfo)
        .iter()
        .any(|m| m.point == path && m.fstype == fstype)
}

/// One mount as `/proc/self/mountinfo` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    /// Where it is mounted (decoded).
    pub point: std::path::PathBuf,
    pub fstype: String,
    /// What was mounted: [`MOUNT_SOURCE`] for the daemon's own hugetlbfs and tmpfs mounts.
    pub source: String,
    /// The filesystem's own options (`rw,size=8388608k,huge=within_size`).
    pub options: String,
}

/// Every mount `/proc/self/mountinfo` lists, in its order (a mount after its parent); a line
/// that isn't one is skipped.
pub fn mounts(mountinfo: &str) -> Vec<Mount> {
    mountinfo
        .lines()
        .filter_map(|l| {
            // `id parent maj:min root mountpoint opts [optional…] - fstype source superopts`
            let (left, right) = l.split_once(" - ")?;
            let point = left.split(' ').nth(4)?;
            let mut right = right.split(' ');
            Some(Mount {
                point: std::path::PathBuf::from(unescape_mountinfo(point)),
                fstype: right.next()?.to_owned(),
                source: unescape_mountinfo(right.next()?),
                options: right.next().unwrap_or_default().to_owned(),
            })
        })
        .collect()
}

/// A staging file that is being allocated ([`HotEnv::stage_ahead`]). Dropped, it waits for the end of
/// that, so whoever removes its directory next removes the file too.
#[derive(Debug)]
pub struct Staging(Option<StagingWork>);

#[derive(Debug)]
enum StagingWork {
    Done(Result<Option<Hold>>),
    Running(std::thread::JoinHandle<Result<Option<Hold>>>),
}

/// What is left of `room` once the staging file it is for was allocated (or not): an allocated
/// file holds its RAM itself (shmem, gone from `MemAvailable`), and counting both would refuse
/// others what is free.
fn room_left(allocated: Result<bool>, room: Option<Hold>) -> Result<Option<Hold>> {
    let allocated = allocated?;
    Ok(room.filter(|_| !allocated))
}

impl Staging {
    /// [`preallocate`]s the file on a thread of its own, `room` held for it until it is allocated, and
    /// [`prepare`]s it if it `becomes_hot`.
    pub fn start(path: &Path, bytes: u64, room: Option<Hold>, becomes_hot: bool) -> Staging {
        let path = path.to_path_buf();
        Staging(Some(StagingWork::Running(std::thread::spawn(move || {
            let left = room_left(preallocate(&path, bytes), room)?;
            if becomes_hot {
                prepare(&path);
            }
            Ok(left)
        }))))
    }

    /// One whose allocation is over, with `room` held for it until then.
    pub fn over(allocated: Result<bool>, room: Option<Hold>) -> Staging {
        Staging(Some(StagingWork::Done(room_left(allocated, room))))
    }

    /// Waits until the file is there; its room, if that still has to be held: the file isn't
    /// allocated, so it takes its RAM only as it is written.
    pub fn finish(mut self) -> Result<Option<Hold>> {
        self.wait()
    }

    fn wait(&mut self) -> Result<Option<Hold>> {
        match self.0.take() {
            None => Ok(None),
            Some(StagingWork::Done(r)) => r,
            Some(StagingWork::Running(t)) => t
                .join()
                .unwrap_or_else(|_| Err(PropelError::internal("allocating the staging file panicked"))),
        }
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = self.wait();
    }
}

/// The host side of a hot tier: its filesystems, the room a hot file takes and giving it back.
pub trait HotEnv {
    /// Mounts the filesystems `kind` lives on (and the shm staging area). A mount hides whatever
    /// was written to its directory before, so this runs before anything is written there.
    fn mount(&self, kind: &HotKind) -> Result<()>;
    /// Fails unless `kind`'s filesystems are [`HotEnv::mount`]ed.
    fn check(&self, kind: &HotKind) -> Result<()>;
    /// Creates the zero-filled hot file `path` of `bytes`, making room for it first (the 2 MiB
    /// pool), atomically with respect to every other Propel process. `over` is the room of a VM
    /// that is gone, whose memory this file takes over: taken only as the file takes its own, so
    /// that no request admitted between the two gets it, and left to the caller on a refusal, to
    /// ask again with.
    fn create(&self, kind: &HotKind, path: &Path, bytes: u64, over: &mut Option<Hold>) -> Result<HotFile>;
    /// The new hot file of `kind` at `path`, snapshot `id`'s, is written, and nothing maps it yet: says how
    /// much of it is in the pages its servers do best on ([`huge`]), once it has asked for the rest. Not
    /// where somebody `waits`: that may take half a second and more. Never fails: servers run on any.
    fn settle(&self, kind: &HotKind, path: &Path, id: &str, waits: bool) {
        let _ = (kind, path, id, waits);
    }
    /// A hot file of `kind` and `bytes` was removed: hand back what nothing uses now.
    fn release(&self, kind: &HotKind, bytes: u64);
    /// Whether what the 2 MiB pool can't grow for though the memory is there gets small pages instead
    /// ([`BackingDecision::fallback`](crate::backing::BackingDecision::fallback)).
    fn falls_back(&self) -> bool {
        false
    }
    /// What comes back once the idle hot file that `hot` records goes.
    fn given_back_by(&self, hot: &crate::manifest::HotTier) -> u64 {
        super::given_back_by(hot)
    }
    /// Allocates the staging file a VM's memory is about to be dumped to (`bytes`, the guest's
    /// memory: [`preallocate`]) in `to`. In RAM its room is held already, and the file, once
    /// allocated (`true`), holds that itself; on disk this is what admits it, idle hot tiers
    /// evicted for it. Nothing by default (tests, a store outside the real run dir: the dump makes
    /// the file).
    fn stage(&self, to: &StagingDir, bytes: u64) -> Result<bool> {
        let _ = (to, bytes);
        Ok(false)
    }
    /// Gets the file that [`HotEnv::stage`] allocated in `to`, for a dump that becomes a hot file, into the
    /// pages servers do best on: before it is written, while nobody waits. What was held for its RAM is let
    /// go first, or that counted twice for as long as this takes.
    fn prepare(&self, to: &StagingDir) {
        let _ = to;
    }
    /// Both while the caller goes on: 2 GiB of 2 MiB pages take the kernel over a
    /// second when it has to compact memory for them. `room` is what was held for the file. One that
    /// doesn't become a hot file (`becomes_hot`) isn't [`HotEnv::prepare`]d: no server ever maps it.
    fn stage_ahead(&self, to: &StagingDir, bytes: u64, room: Option<Hold>, becomes_hot: bool) -> Staging {
        let _ = becomes_hot;
        Staging::over(self.stage(to, bytes), room)
    }
    /// Holds RAM for `what` (a build's 4 KiB boot and its tmpfs staging copy) against every other
    /// admission: `parts` bytes, admitted together, each until its hold (in their order) drops.
    /// On a shortfall the 2 MiB pool hands back what nothing holds, then idle hot tiers are
    /// evicted; with room to spare the pool is left as it is, for the hot tier that follows.
    /// `capacity_exhausted` before the VM is forked, never an OOM after. No holds by default
    /// (tests, a store outside the real run dir).
    fn room(&self, parts: &[u64], what: crate::instance::RamUse) -> Result<Vec<Hold>> {
        let _ = (parts, what);
        Ok(Vec::new())
    }
}

/// A [`HotEnv`] that does nothing: the tier directories are plain directories (tests, or a store
/// whose run dir is not the real `/run/propel`).
#[derive(Debug, Clone, Copy, Default)]
pub struct PlainDirs;

impl HotEnv for PlainDirs {
    fn mount(&self, _: &HotKind) -> Result<()> {
        Ok(())
    }
    fn check(&self, _: &HotKind) -> Result<()> {
        Ok(())
    }
    fn create(&self, kind: &HotKind, path: &Path, bytes: u64, _: &mut Option<Hold>) -> Result<HotFile> {
        HotFile::create(kind, path, bytes)
    }
    fn release(&self, _: &HotKind, _: u64) {}
}

/// The real host. On Linux (root) `/run/propel/shm` and `/run/propel/hugetlbfs` are mounted before
/// first use, and the 2 MiB pool grows for each hugetlbfs hot file and shrinks back when one is
/// removed. Every step holds `/run/propel/hot.lock`, so concurrent builds never race a mount or
/// both count the same free pages. On macOS there is nothing to mount or to grow.
#[cfg(unix)]
#[derive(Debug, Clone)]
pub struct SystemHot {
    pub store: crate::store::Store,
    /// A tmpfs hot file is admitted against RAM ([`admit_hot`]) like a guest: the daemon's
    /// always is (a 4 KiB host's hot tier and gVisor's every restore's are RAM); `false` only
    /// where no hot file is created (`serve`'s start-up eviction).
    pub admit_ram: bool,
    /// Short of room, evict idle hot tiers and try again (everything but the start's pre-warm,
    /// which only takes room that is free).
    pub evict: bool,
    /// A hot file that goes takes only its own pages out of the pool: the others nothing holds
    /// stay for the next instance (the daemon's own cleanup). `false`: all of them go back.
    pub lingering: bool,
    /// [`HotEnv::falls_back`].
    pub falls_back: bool,
}

/// What a hot file of `kind` and `bytes` takes: `(2 MiB pages, RAM bytes)`.
pub fn hot_room(kind: &HotKind, bytes: u64) -> (u64, u64) {
    match kind {
        HotKind::Hugetlbfs => (crate::hugepool::pages_for_bytes(bytes), 0),
        _ => (0, bytes),
    }
}

/// Admits a hot file of `kind` and `bytes` on `sys` beside what live instances still hold
/// (`live()`, as in [`crate::instance::admit_on`]): a hugetlbfs one grows the pool for its pages
/// (live instances' unconsumed promises stay usable, spec §3.3, T5; 4 KiB guests' promised RAM
/// is never grown into), a tmpfs one is RAM (gVisor admits it like a sandbox).
pub fn admit_hot(
    sys: &dyn crate::hugepool::PoolSys,
    live: &dyn Fn() -> (u64, u64),
    kind: &HotKind,
    bytes: u64,
) -> Result<()> {
    if *kind == HotKind::Hugetlbfs {
        let need = crate::hugepool::pages_for_bytes(bytes);
        crate::hugepool::ensure_usable(
            sys,
            &|| need + live().0,
            &|| live().1,
            crate::backing::POOL_SLACK_PAGES,
        )
    } else {
        let (pages, ram) = live();
        crate::instance::admit_ram(sys, pages, ram, bytes, crate::instance::RamUse::TmpfsHot)
    }
}

/// Whether RAM (`meminfo`) admits a tmpfs hot file of `bytes` beside live instances' unconsumed
/// promises `outstanding` (the same rule as a sandbox's, [`crate::instance::ram_admits`]).
pub fn tmpfs_admits(meminfo: &str, outstanding: u64, bytes: u64) -> Result<()> {
    let avail = crate::instance::mem_available(meminfo)
        .ok_or_else(|| PropelError::Internal("/proc/meminfo has no MemAvailable".into()))?;
    crate::instance::ram_admits(avail, outstanding, bytes, crate::instance::RamUse::TmpfsHot)
}

#[cfg(unix)]
impl SystemHot {
    /// The hot tier of a daemon that decided on `backing`.
    pub fn of_daemon(store: &crate::store::Store, backing: &crate::backing::BackingDecision) -> SystemHot {
        SystemHot {
            store: store.clone(),
            // A tmpfs hot file is RAM on either backend: admitted like a guest, never overcommitted.
            admit_ram: true,
            evict: true,
            lingering: false,
            falls_back: backing.fallback.is_some(),
        }
    }

    /// [`HotEnv::room`], short of room evicting with `evict` (the daemon's own eviction, which
    /// finishes pending disk tiers first) until it frees nothing more.
    pub fn room_evicting(
        &self,
        parts: &[u64],
        what: crate::instance::RamUse,
        evict: &mut dyn FnMut(&PropelError) -> bool,
    ) -> Result<Vec<Hold>> {
        let holds: Vec<_> = parts
            .iter()
            .map(|&bytes| crate::instance::Reservation::Ram { bytes, fc_pid: None }.into())
            .collect();
        let placeholders = crate::instance::with_eviction(
            || crate::instance::host::check_room(&self.store.run, 0, parts.iter().sum(), what, &holds),
            evict,
        )?;
        Ok(parts
            .iter()
            .zip(placeholders)
            .map(|(&ram, p)| {
                let filler = Filler::new(p.filler(&self.store.run));
                Hold::new(ram, p).filled_by(filler)
            })
            .collect())
    }

    /// [`HotEnv::stage`], short of disk space evicting with `evict` until it frees nothing more.
    pub fn stage_evicting(
        &self,
        to: &StagingDir,
        bytes: u64,
        evict: &mut dyn FnMut(&PropelError) -> bool,
    ) -> Result<bool> {
        let file = to.mem();
        if !to.is_on_disk() {
            return preallocate(&file, bytes);
        }
        let take = || {
            DiskDump::space(to.path(), bytes)?;
            preallocate(&file, bytes)
        };
        crate::instance::with_eviction(take, evict)
    }

    /// [`HotEnv::create`], short of room evicting with `evict` (the daemon's own eviction, which
    /// finishes pending disk tiers first) until it frees nothing more.
    pub fn create_evicting(
        &self,
        kind: &HotKind,
        path: &Path,
        bytes: u64,
        over: &mut Option<Hold>,
        evict: &mut dyn FnMut(&PropelError) -> bool,
    ) -> Result<HotFile> {
        self.check(kind)?;
        if *kind != HotKind::Hugetlbfs && !self.admit_ram {
            return HotFile::create(kind, path, bytes);
        }
        let instances = self.store.instances();
        // Propel's own cache never refuses a hot tier (a build's, a re-warm's, a checkpoint's):
        // short of room, the least recently used idle hot tier whose disk tier is ready goes and it tries
        // again. Evicted outside `hot.lock` (its release takes it); a tier whose lock its caller
        // holds (the one being re-warmed or converted) is never the one that goes.
        let attempt = || {
            // Held until the file exists (a mapping's pages then count as reserved).
            let _l = self.host_lock()?;
            admit_hot(
                &self.pool(),
                &|| {
                    let (pages, ram) = crate::instance::host::outstanding_here(&instances, &[]);
                    (pages, ram.saturating_sub(over.as_ref().map_or(0, Hold::ram)))
                },
                kind,
                bytes,
            )?;
            let f = HotFile::create(kind, path, bytes)?;
            *over = None;
            if *kind == HotKind::Hugetlbfs {
                // Its shared mapping reserved its pages already.
                return Ok(f);
            }
            // Sparse until filled: under the same lock, what it lacks is promised to it until then.
            let filling = crate::instance::Claim::filling(&super::file_name(path));
            let p = crate::instance::host::hold_room_locked(&self.store.run, filling)?;
            Ok(f.holding(Hold::new(0, p)))
        };
        crate::instance::with_eviction(attempt, evict)
    }

    fn host_lock(&self) -> Result<(crate::fsx::FileLock, crate::behind::UpFront)> {
        let up_front = crate::behind::up_front();
        Ok((crate::fsx::lock_file(&self.store.hot_lock())?, up_front))
    }

    fn pool(&self) -> crate::hugepool::Pool {
        crate::hugepool::Pool::host(&self.store.run)
    }
}

#[cfg(unix)]
impl HotEnv for SystemHot {
    #[cfg(target_os = "linux")]
    fn mount(&self, kind: &HotKind) -> Result<()> {
        let _l = self.host_lock()?;
        linux::ensure_runtime_mounts(&self.store, *kind == HotKind::Hugetlbfs, mapped())
    }
    #[cfg(target_os = "linux")]
    fn settle(&self, kind: &HotKind, path: &Path, id: &str, waits: bool) {
        if !mapped() || *kind != HotKind::Tmpfs {
            return;
        }
        match std::fs::File::open(path).and_then(|f| huge::settle(&f, !waits)) {
            Ok(s) if s.before == s.after => {
                crate::logln!("propel-engine serve: {id}: its memory has {}", s.after)
            }
            Ok(s) => crate::logln!(
                "propel-engine serve: {id}: its memory has {} ({} before the kernel was asked again, {:.0} ms)",
                s.after,
                s.before,
                crate::boot::ms(s.took)
            ),
            Err(e) => {
                crate::logln!("propel-engine serve: {id}: which pages its memory is in isn't known: {e}");
            }
        }
    }
    #[cfg(target_os = "linux")]
    fn check(&self, kind: &HotKind) -> Result<()> {
        linux::require_runtime_mounts(&self.store, *kind == HotKind::Hugetlbfs)
    }
    #[cfg(not(target_os = "linux"))]
    fn mount(&self, _: &HotKind) -> Result<()> {
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    fn check(&self, _: &HotKind) -> Result<()> {
        Ok(())
    }
    fn create(&self, kind: &HotKind, path: &Path, bytes: u64, over: &mut Option<Hold>) -> Result<HotFile> {
        let evict = self.evict;
        self.create_evicting(kind, path, bytes, over, &mut |e| {
            evict && crate::snapshots::evict_one_for(&self.store, &[], self, e).is_some()
        })
    }
    fn room(&self, parts: &[u64], what: crate::instance::RamUse) -> Result<Vec<Hold>> {
        self.room_evicting(parts, what, &mut |e| {
            self.evict && crate::snapshots::evict_one_for(&self.store, &[], self, e).is_some()
        })
    }
    /// Whatever kind was released, pages the pool grew that no hot file or live instance needs
    /// go back (at most the file's, `lingering`).
    fn release(&self, kind: &HotKind, bytes: u64) {
        let most = if self.lingering {
            hot_room(kind, bytes).0
        } else {
            u64::MAX
        };
        crate::instance::host::release_up_to(&self.store.run, most);
    }
    fn falls_back(&self) -> bool {
        self.falls_back
    }
    fn stage(&self, to: &StagingDir, bytes: u64) -> Result<bool> {
        self.stage_evicting(to, bytes, &mut |e| {
            self.evict && crate::snapshots::evict_one_for(&self.store, &[], self, e).is_some()
        })
    }
    fn prepare(&self, to: &StagingDir) {
        if !to.is_on_disk() {
            prepare(&to.mem());
        }
    }
    fn stage_ahead(&self, to: &StagingDir, bytes: u64, room: Option<Hold>, becomes_hot: bool) -> Staging {
        Staging::start(&to.mem(), bytes, room, becomes_hot)
    }
}

#[cfg(target_os = "linux")]
pub mod linux {
    //! The hugetlbfs mapping, the 2 MiB pool and the `/run/propel` mounts (root).

    use super::{SHM_MAPPED, SHM_READ, first_accepted, mounted, mounts, shm_change};
    use crate::{PropelError, Result};
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A shared, writable mapping of a whole file.
    #[derive(Debug)]
    pub struct Mapping {
        ptr: *mut u8,
        len: usize,
        file: std::fs::File,
    }

    // SAFETY: the mapping is owned, and unmapped once. What is written through its pointer goes
    // through a `HotWriter`, which borrows its file mutably and whose threads keep to disjoint
    // ranges.
    unsafe impl Send for Mapping {}

    impl Mapping {
        pub fn shared(f: std::fs::File, len: usize) -> std::io::Result<Mapping> {
            use std::os::fd::AsRawFd;
            // SAFETY: a fresh shared mapping of a file we own, of its full length.
            let p = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    f.as_raw_fd(),
                    0,
                )
            };
            if p == libc::MAP_FAILED {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Mapping {
                ptr: p.cast(),
                len,
                file: f,
            })
        }

        pub fn slice_mut(&mut self) -> &mut [u8] {
            // SAFETY: `ptr` maps `len` bytes for as long as `self` lives.
            unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
        }

        /// The mapping's first byte (writes through it go to disjoint ranges only).
        pub fn as_ptr(&self) -> *mut u8 {
            self.ptr
        }

        /// The file it maps (a `pread` of a hugetlbfs hole reads zeros without allocating it).
        pub fn file(&self) -> &std::fs::File {
            &self.file
        }
    }

    impl Drop for Mapping {
        fn drop(&mut self) {
            // SAFETY: unmapping exactly what `shared` mapped.
            unsafe { libc::munmap(self.ptr.cast(), self.len) };
        }
    }

    fn mountinfo() -> String {
        std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default()
    }

    /// `path` resolved (it may be reached through a symlink such as `/var/run`): mountinfo
    /// records the resolved path.
    fn canonical(path: &Path) -> Result<std::path::PathBuf> {
        std::fs::create_dir_all(path).map_err(|e| PropelError::io("create", path, e))?;
        std::fs::canonicalize(path).map_err(|e| PropelError::io("resolve", path, e))
    }

    /// Mounts `fstype` at `path` unless it is already mounted there.
    pub fn ensure_mount(path: &Path, fstype: &str, data: &str) -> Result<()> {
        ensure_mount_first(path, fstype, &[data]).map(drop)
    }

    /// `mount(2)` of a `fstype` named `propel` at `path` with `data`.
    fn mount(path: &Path, fstype: &str, data: &str) -> std::io::Result<()> {
        mount_as(path, fstype, data, 0)
    }

    /// The same with `flags` too (`MS_REMOUNT`: only what `data` names changes).
    fn mount_as(path: &Path, fstype: &str, data: &str, flags: libc::c_ulong) -> std::io::Result<()> {
        let c = |s: &str| std::ffi::CString::new(s).expect("no NUL");
        let (src, target, ty, data) = (
            c(super::MOUNT_SOURCE),
            c(&path.to_string_lossy()),
            c(fstype),
            c(data),
        );
        // SAFETY: plain mount(2) with NUL-terminated strings.
        let rc = unsafe {
            libc::mount(
                src.as_ptr(),
                target.as_ptr(),
                ty.as_ptr(),
                flags | libc::MS_NOSUID | libc::MS_NODEV,
                data.as_ptr().cast(),
            )
        };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    /// Mounts `fstype` at `path` (unless it is mounted there already, `Ok(None)`) with the first
    /// of `attempts` the kernel takes; `Ok(Some(i))`: the `i`-th was taken.
    pub fn ensure_mount_first(path: &Path, fstype: &str, attempts: &[&str]) -> Result<Option<usize>> {
        let path = &canonical(path)?;
        if mounted(&mountinfo(), path, fstype) {
            return Ok(None);
        }
        first_accepted(attempts, |data| mount(path, fstype, data))
            .map(Some)
            .map_err(|e| PropelError::io(&format!("mount {fstype} at"), path, e))
    }

    /// The mount at `path`, `/run/propel/shm`: the last one is on top.
    pub(super) fn shm_mount(path: &Path) -> Option<super::Mount> {
        let path = std::fs::canonicalize(path).ok()?;
        mounts(&mountinfo())
            .into_iter()
            .rfind(|m| m.point == path && m.fstype == "tmpfs")
    }

    /// Changes the mount at `path` to the first of `options` that the kernel takes: its index.
    pub(super) fn remount_shm(path: &Path, options: &[&str]) -> Result<usize> {
        first_accepted(options, |data| mount_as(path, "tmpfs", data, libc::MS_REMOUNT))
            .map_err(|e| PropelError::io("remount tmpfs at", path, e))
    }

    /// Mounts `/run/propel/shm` for hot files that servers map (`mapped`) or that are only read, or
    /// changes the mount that is there ([`shm_change`]).
    fn ensure_shm(path: &Path, mapped: bool) -> Result<()> {
        /// This kernel took the second best for files that servers map. It has no better one, and was told.
        static PLAIN: AtomicBool = AtomicBool::new(false);
        let options: &[&str] = if mapped { &SHM_MAPPED } else { &SHM_READ };
        let attempts: Vec<String> = options.iter().map(|o| format!("mode=0755,{o}")).collect();
        let attempts: Vec<&str> = attempts.iter().map(String::as_str).collect();
        let mut taken = ensure_mount_first(path, "tmpfs", &attempts)?;
        if taken.is_none() {
            let change = shm_mount(path).and_then(|m| shm_change(&m.options, mapped));
            let Some(change) = change.filter(|_| !(mapped && PLAIN.load(Ordering::Relaxed))) else {
                return Ok(());
            };
            taken = Some(remount_shm(path, &change)?);
        }
        if mapped && taken == Some(1) && !PLAIN.swap(true, Ordering::Relaxed) {
            crate::logln!(
                "propel: {} is plain tmpfs: this kernel has no huge=within_size, so servers map the \
                 snapshots' memory 4 KiB at a time",
                path.display()
            );
        }
        Ok(())
    }

    /// `/run/propel/shm` (a tmpfs: staging and its hot tier, whose files servers map if `mapped`),
    /// `/run/propel/hugetlbfs` (pagesize 2M) and `/run/propel/dump` (a tmpfs with 2 MiB pages,
    /// [`super::DUMP_MOUNT`], for the dumps copied into it: plain tmpfs where the kernel has no `huge=`).
    pub fn ensure_runtime_mounts(store: &crate::store::Store, hugetlb: bool, mapped: bool) -> Result<()> {
        ensure_shm(&store.shm(), mapped)?;
        if hugetlb {
            ensure_mount(&store.hugetlbfs(), "hugetlbfs", "pagesize=2M,mode=0755")?;
            if ensure_mount_first(&store.dump_dir(), "tmpfs", &super::DUMP_MOUNT)? == Some(1) {
                crate::logln!(
                    "propel: {} is plain tmpfs: this kernel has no huge=always (no transparent hugepages)",
                    store.dump_dir().display()
                );
            }
        }
        Ok(())
    }

    /// Fails unless [`ensure_runtime_mounts`] ran: mounting now would hide files already written.
    pub fn require_runtime_mounts(store: &crate::store::Store, hugetlb: bool) -> Result<()> {
        let info = mountinfo();
        let mut want = vec![(store.shm(), "tmpfs")];
        if hugetlb {
            want.push((store.hugetlbfs(), "hugetlbfs"));
            // A checkpoint's dump goes there: never into `/run` itself, which a dump overflows.
            want.push((store.dump_dir(), "tmpfs"));
        }
        let missing = |(p, t): &(std::path::PathBuf, &str)| {
            std::fs::canonicalize(p).map_or(true, |c| !mounted(&info, &c, t))
        };
        match want.into_iter().find(missing) {
            None => Ok(()),
            Some((p, t)) => Err(PropelError::internal(format!(
                "{} is not a {t} mount (mount the hot tier first)",
                p.display()
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(d: &Path) -> PathBuf {
        // Page 0 data, page 1 zero, page 2 data, then a short non-zero tail.
        let mut v = vec![0u8; (3 * PAGE + 100) as usize];
        v[7] = 1;
        v[(2 * PAGE + 5) as usize] = 9;
        v[(3 * PAGE + 99) as usize] = 3;
        let p = d.join("mem");
        std::fs::write(&p, v).unwrap();
        p
    }

    #[test]
    fn a_tmpfs_install_renames_and_counts_nonzero_pages() {
        let d = tempfile::tempdir().unwrap();
        let src = image(d.path());
        let want = std::fs::read(&src).unwrap();
        let dst = d.path().join("hot/snp.mem");
        let r = install(&PlainDirs, &HotKind::Tmpfs, Dump::in_ram(&src), &dst).unwrap();
        assert_eq!(r.bytes, want.len() as u64);
        assert_eq!(r.nonzero_bytes, 2 * PAGE + 100);
        assert!(!src.exists(), "staging is consumed");
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            let taken = std::fs::metadata(&dst).unwrap().blocks() * 512;
            assert!(taken < 3 * PAGE, "{taken}: its page of zeros is given back");
        }
        assert_eq!(std::fs::read(&dst).unwrap(), want);
        assert!(present(&dst, want.len() as u64));
        assert!(!present(&dst, 1));
        assert!(!present(&d.path().join("none"), 0));
    }

    #[test]
    fn a_gvisor_tmpfs_hot_file_needs_room_in_ram() {
        let mib = 1u64 << 20;
        let meminfo =
            |avail_mib: u64| format!("MemTotal: 8000000 kB\nMemAvailable: {} kB\n", avail_mib << 10);
        // The file, live instances' unconsumed promises and the 512 MiB headroom.
        tmpfs_admits(&meminfo(2560), 512 * mib, 1536 * mib).unwrap();
        let e = tmpfs_admits(&meminfo(2559), 512 * mib, 1536 * mib).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::CapacityExhausted, "{e}");
        let e = tmpfs_admits("MemTotal: 1 kB\n", 0, 1).unwrap_err();
        assert!(e.to_string().contains("MemAvailable"), "{e}");
    }

    #[test]
    fn hot_files_are_zero_filled_and_bounded() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("x/hot.mem");
        let mut h = HotFile::create(&HotKind::Tmpfs, &p, 10).unwrap();
        h.write_at(2, b"ab").unwrap();
        assert!(h.write_at(9, b"ab").unwrap_err().to_string().contains("beyond"));
        assert_eq!(h.path(), p);
        h.finish().unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"\0\0ab\0\0\0\0\0\0");
        // Re-creating replaces it.
        HotFile::create(&HotKind::Tmpfs, &p, 3).unwrap().finish().unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"\0\0\0");
        let other = HotKind::from("ramfs");
        let e = HotFile::create(&other, &d.path().join("y"), 3).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::EnvUnsupported);
        assert!(scan_pages(&d.path().join("missing"), |_, _| Ok(())).is_err());
        assert!(
            install(
                &PlainDirs,
                &HotKind::Tmpfs,
                Dump::in_ram(&d.path().join("missing")),
                &p
            )
            .is_err()
        );
    }

    #[test]
    fn a_staging_file_is_there_once_finished_and_never_outlives_its_drop() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("mem");
        // Its room is held until the file holds its memory itself (always so on Linux).
        let held = std::sync::Arc::new(());
        let room = || Some(Hold::new(0, held.clone()));
        let left = Staging::start(&p, PAGE, room(), true).finish().unwrap();
        assert!(left.is_none() || !ahead::TAKES);
        assert_eq!(
            std::sync::Arc::strong_count(&held),
            1 + usize::from(left.is_some())
        );
        assert_eq!(std::fs::metadata(&p).unwrap().len(), ahead_len(PAGE));
        drop(left);
        // A failure is reported where it is waited for.
        let missing = d.path().join("none/mem");
        assert!(Staging::start(&missing, PAGE, room(), true).finish().is_err());
        assert_eq!(std::sync::Arc::strong_count(&held), 1);
        // A build that fails meanwhile: nothing is written once the drop is over.
        let dir = d.path().join("op");
        std::fs::create_dir(&dir).unwrap();
        drop(Staging::start(&dir.join("mem"), PAGE, None, true));
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(!dir.exists());
        // Where nothing is allocated ahead, the dump needs its room still.
        let left = PlainDirs
            .stage_ahead(&StagingDir::new(d.path()), PAGE, room(), true)
            .finish()
            .unwrap();
        assert!(left.is_some());
    }

    /// `pages` [`PAGE`]s (the last one short by `short` bytes): page `p` all zeros where `fill(p)`
    /// is 0, else every 4 KiB block starting with it.
    fn mem(pages: u64, short: u64, fill: impl Fn(u64) -> u8) -> Vec<u8> {
        let mut v = vec![0u8; (pages * PAGE - short) as usize];
        for (p, page) in v.chunks_mut(PAGE as usize).enumerate() {
            for b in page.chunks_mut(ZERO_RUN as usize) {
                b[0] = fill(p as u64);
            }
        }
        v
    }

    /// A dump of `now` staged on disk at `path`, as a VM writes it: into the file allocated.
    fn on_disk(path: &Path, now: &[u8]) -> DiskDump {
        use std::io::Write;
        let d = DiskDump::allocate(path, now.len() as u64).unwrap();
        let mut f = std::fs::OpenOptions::new().write(true).open(d.path()).unwrap();
        f.write_all(now).unwrap();
        d
    }

    /// The bytes of `v`'s pages that aren't zero.
    fn nonzero(v: &[u8]) -> u64 {
        v.chunks(PAGE as usize)
            .filter(|p| !is_zero(p))
            .map(|p| p.len() as u64)
            .sum()
    }

    /// Refills a hot file holding `was` (a tmpfs one: the same code as hugetlbfs but for how a
    /// page is written) from a dump of `now`, in RAM and on disk alike; what it did, and whether
    /// `touched` was set.
    fn refilled(was: &[u8], now: &[u8], own: Option<&[bool]>) -> (Refilled, bool, Vec<u8>) {
        let one = |disk: bool| {
            let d = tempfile::tempdir().unwrap();
            let (hot, dump) = (d.path().join("hot.mem"), d.path().join("dump"));
            std::fs::write(&hot, was).unwrap();
            let staged = disk.then(|| on_disk(&dump, now));
            if !disk {
                std::fs::write(&dump, now).unwrap();
            }
            let from = staged.as_ref().map_or(Dump::in_ram(&dump), Dump::Disk);
            let h = HotFile::open_existing(&HotKind::Tmpfs, &hot, was.len() as u64).unwrap();
            let touched = AtomicBool::new(false);
            let r = refill(h, from, own, nonzero(was), &touched).unwrap();
            assert!(!dump.exists(), "the dump is consumed");
            (r, touched.into_inner(), std::fs::read(&hot).unwrap())
        };
        let (ram, disk) = (one(false), one(true));
        assert!(ram == disk, "{:?} {:?}", ram.0, disk.0);
        ram
    }

    #[test]
    fn a_dump_on_disk_fills_a_fresh_hot_file() {
        let d = tempfile::tempdir().unwrap();
        let now = mem(2 * COPY_THREADS as u64 + 3, 100, |p| (p % 3) as u8);
        let dump = on_disk(&d.path().join("dump"), &now);
        let to = d.path().join("hot/a.mem");
        let hot = HotFile::create(&HotKind::Tmpfs, &to, now.len() as u64).unwrap();
        let counted = fill(hot, Dump::Disk(&dump)).unwrap();
        assert_eq!(counted, (now.len() as u64, nonzero(&now)));
        assert!(std::fs::read(&to).unwrap() == now);
        assert!(!dump.path().exists(), "the dump is consumed");
    }

    #[test]
    fn a_refill_writes_only_the_pages_that_differ() {
        // 0 same, 1 changed, 2 zero both, 3 zeroed by the guest, 4 was zero, 5.. same, a short
        // changed tail: more pages than threads, so each page is done once by some thread.
        let pages = 2 * COPY_THREADS as u64 + 6;
        let was = mem(pages, 100, |p| match p {
            2 | 4 => 0,
            _ => 1,
        });
        let now = mem(pages, 100, |p| match p {
            2 | 3 => 0,
            1 => 9,
            p if p == pages - 1 => 8,
            _ => 1,
        });
        let (r, touched, after) = refilled(&was, &now, None);
        assert!(after == now, "the hot file reads as the dump");
        assert!(touched);
        assert_eq!(
            r,
            Refilled {
                bytes: now.len() as u64,
                nonzero_bytes: now.len() as u64 - 2 * PAGE,
                changed_bytes: 4 * PAGE - 100,
            }
        );
    }

    #[test]
    fn a_refill_with_nothing_changed_never_writes() {
        let was = mem(5, 0, |p| p as u8);
        let (r, touched, after) = refilled(&was, &was, None);
        assert!(!touched, "untouched, the file can still go back to its parent");
        assert_eq!(r.changed_bytes, 0);
        assert_eq!(r.nonzero_bytes, 4 * PAGE);
        assert!(after == was);
        // Nothing at all.
        let (r, touched, _) = refilled(&[], &[], None);
        assert_eq!((r, touched), (Refilled::default(), false));
    }

    #[test]
    fn a_refill_skips_the_pages_the_vm_saw_through_the_file() {
        // The dump's page 2 differs, but the VM had none of its own there: never read (what
        // shows it was skipped; in a real dump it is the file's page).
        let was = mem(4, 0, |p| p as u8);
        let now = mem(4, 0, |p| 10 + p as u8);
        let own = [true, false, false, true];
        let (r, _, after) = refilled(&was, &now, Some(&own));
        let page = |v: &[u8], p: usize| v[p * PAGE as usize];
        assert_eq!(
            (0..4).map(|p| page(&after, p)).collect::<Vec<_>>(),
            [10, 1, 2, 13]
        );
        assert_eq!(r.changed_bytes, 2 * PAGE);
        assert_eq!(
            r.nonzero_bytes,
            4 * PAGE,
            "skipped pages count as they did in the parent's"
        );
        // Pages beyond an answer that is too short are compared.
        let (_, _, after) = refilled(&was, &now, Some(&own[..1]));
        assert!(after == now);
    }

    #[test]
    fn a_refill_refuses_a_dump_or_a_file_of_another_size() {
        let d = tempfile::tempdir().unwrap();
        let (hot, dump) = (d.path().join("hot.mem"), d.path().join("dump"));
        std::fs::write(&hot, mem(2, 0, |_| 1)).unwrap();
        std::fs::write(&dump, mem(3, 0, |_| 2)).unwrap();
        let e = HotFile::open_existing(&HotKind::Tmpfs, &hot, 3 * PAGE).unwrap_err();
        assert!(e.to_string().contains("not the"), "{e}");
        assert!(HotFile::open_existing(&HotKind::Tmpfs, &d.path().join("none"), 0).is_err());
        assert!(!d.path().join("none").exists(), "nothing is created");
        let h = HotFile::open_existing(&HotKind::Tmpfs, &hot, 2 * PAGE).unwrap();
        let touched = AtomicBool::new(false);
        let e = refill(h, Dump::in_ram(&dump), None, 2 * PAGE, &touched).unwrap_err();
        assert!(e.to_string().contains("the dump"), "{e}");
        assert!(!touched.into_inner());
        assert!(dump.exists() && std::fs::read(&hot).unwrap() == mem(2, 0, |_| 1));
    }

    #[test]
    fn a_dump_needs_the_space_it_takes() {
        let d = tempfile::tempdir().unwrap();
        dump_space(d.path(), 1).unwrap();
        if let Some(room) = fs_space(d.path()) {
            // Never down to the last block: what else writes there keeps its room.
            let all = room.free.saturating_sub(DUMP_HEADROOM / 2);
            let none = d.path().join("dump");
            let e = DiskDump::allocate(&none, all).unwrap_err();
            assert_eq!(e.code(), propel_proto::ErrorCode::CapacityExhausted);
            assert!(!none.exists());
            let e = dump_space(d.path(), u64::MAX).unwrap_err();
            assert_eq!(e.code(), propel_proto::ErrorCode::CapacityExhausted);
            let s = e.to_string();
            assert!(s.contains(DUMP_SPACE) && s.contains("MiB"), "{s}");
        }
        let docs = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/api-v1.md");
        let docs = std::fs::read_to_string(docs).unwrap();
        assert!(docs.contains(&format!("`{DUMP_SPACE}`")), "what clients go by");
        // Where it can't tell, it is admitted: the allocation decides.
        dump_space(&d.path().join("missing"), u64::MAX).unwrap();
    }

    #[test]
    fn whoever_removes_a_file_for_its_room_waits_until_it_is_there() {
        let d = tempfile::tempdir().unwrap();
        let waits = |dir: &Path, bytes| {
            let room = RoomBack::before(dir);
            let t = Instant::now();
            room.wait(bytes);
            t.elapsed() >= RoomBack::QUIET
        };
        // For what never comes it stops waiting, where it can say how much is free.
        assert_eq!(waits(d.path(), u64::MAX), fs_space(d.path()).is_some());
        waits(d.path(), 0);
        waits(&d.path().join("missing"), 1);
    }

    #[test]
    fn a_processes_mappings_of_a_file_are_found_by_device_and_inode() {
        // hugetlbfs is an anonymous device (major 0); the path moved when the file was renamed,
        // and the kernel prints the new one (or "(deleted)"): never what is matched.
        let maps = "\
7f0000000000-7f0040000000 rw-p 00000000 00:2f 1234                       /run/propel/hugetlbfs/snp_new.mem
7f0040000000-7f0080000000 rw-p 40000000 00:2f 1234                       /run/propel/hugetlbfs/snp new.mem (deleted)
7f0080000000-7f0080200000 rw-p 00000000 00:2f 99                         /run/propel/hugetlbfs/snp_old.mem
7f0090000000-7f0090001000 rw-p 00000000 00:30 1234                       /dev/shm/x
7f00a0000000-7f00a0001000 rw-p 00000000 00:00 0
garbage
";
        assert_eq!(
            file_mappings(maps, (0, 0x2f), 1234),
            [
                (0x7f00_0000_0000, 0x7f00_4000_0000, 0),
                (0x7f00_4000_0000, 0x7f00_8000_0000, 0x4000_0000)
            ]
        );
        assert!(file_mappings(maps, (0, 0x2f), 7).is_empty());
    }

    #[test]
    fn a_page_is_the_vms_own_unless_it_is_the_files() {
        assert!(!pagemap_own(PM_PRESENT | PM_FILE | 0x1234), "the file's page");
        assert!(pagemap_own(PM_PRESENT | 0x1234), "copied on write");
        // Absent, or being moved by the kernel (read as absent): compared, never skipped.
        assert!(pagemap_own(0) && pagemap_own(PM_FILE));
    }

    #[test]
    fn the_vms_own_pages_are_those_its_mappings_show() {
        let copied = PM_PRESENT;
        let file = PM_PRESENT | PM_FILE;
        let base = 0x1000_0000;
        // One mapping of the whole file, its last page short; page 1 copied, page 2 absent.
        let len = 4 * PAGE - 100;
        let at = |addr: u64| {
            assert_eq!((addr - base) % PAGE, 0);
            Some(match (addr - base) / PAGE {
                1 => copied,
                2 => 0,
                _ => file,
            })
        };
        let whole = [(base, base + 4 * PAGE, 0)];
        assert_eq!(own_pages(len, &whole, at).unwrap(), [false, true, true, false]);
        // Unmapped parts (a balloon's hole, replaced by anonymous memory) may hold anything, and
        // so may a page only part of which is mapped.
        let parts = [
            (base, base + PAGE, 0),
            (base + 3 * PAGE - 4096, base + 4 * PAGE, 3 * PAGE - 4096),
        ];
        let at = |addr: u64| {
            assert!(addr == base || addr == base + 3 * PAGE, "{addr:x}");
            Some(file)
        };
        assert_eq!(own_pages(len, &parts, at).unwrap(), [false, true, true, false]);
        // Mapped twice: a copy in either is its own.
        let twice = [(base, base + PAGE, 0), (base + PAGE, base + 2 * PAGE, 0)];
        let at = |addr: u64| Some(if addr == base { copied } else { file });
        assert_eq!(own_pages(PAGE, &twice, at).unwrap(), [true]);
        // No mapping, or one entry unreadable: no answer, so everything is compared.
        assert_eq!(own_pages(len, &[], |_| Some(file)), None);
        assert_eq!(own_pages(len, &whole, |_| None), None);
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn hugetlbfs_needs_linux() {
        let d = tempfile::tempdir().unwrap();
        let e = HotFile::create(&HotKind::Hugetlbfs, &d.path().join("h"), PAGE).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::EnvUnsupported);
    }

    /// A shared mapping of a regular file stands in for hugetlbfs (same code path).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_mapped_install_copies_nonzero_pages_through_the_mapping() {
        let d = tempfile::tempdir().unwrap();
        let mut v = std::fs::read(image(d.path())).unwrap();
        v.truncate((3 * PAGE) as usize);
        let src = d.path().join("mem2");
        std::fs::write(&src, &v).unwrap();
        let dst = d.path().join("huge/snp.mem");
        let r = install(&PlainDirs, &HotKind::Hugetlbfs, Dump::in_ram(&src), &dst).unwrap();
        assert_eq!((r.bytes, r.nonzero_bytes), (3 * PAGE, 2 * PAGE));
        assert_eq!(std::fs::read(&dst).unwrap(), v);
        assert!(!src.exists());
        let e = HotFile::create(&HotKind::Hugetlbfs, &d.path().join("odd"), 5).unwrap_err();
        assert!(e.to_string().contains("multiple of 2 MiB"), "{e}");
    }

    /// A private, writable mapping of a file of `len` bytes: what Firecracker has of a hot file.
    #[cfg(target_os = "linux")]
    struct Private(*mut u8, usize);

    #[cfg(target_os = "linux")]
    impl Private {
        fn of(path: &Path, len: usize) -> Private {
            use std::os::fd::AsRawFd;
            let f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .unwrap();
            // SAFETY: a fresh private mapping of a file of that length.
            let p = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_NORESERVE,
                    f.as_raw_fd(),
                    0,
                )
            };
            assert_ne!(p, libc::MAP_FAILED, "{}", std::io::Error::last_os_error());
            Private(p.cast(), len)
        }
        fn read(&self, off: u64) -> u8 {
            assert!((off as usize) < self.1);
            // SAFETY: inside the mapping (checked above).
            unsafe { std::ptr::read_volatile(self.0.add(off as usize)) }
        }
        fn write(&self, off: u64, b: u8) {
            assert!((off as usize) < self.1);
            // SAFETY: inside the mapping (checked above).
            unsafe { std::ptr::write_volatile(self.0.add(off as usize), b) }
        }
        /// All of it, as a snapshot's dump reads it.
        fn dump(&self) -> Vec<u8> {
            // SAFETY: the whole mapping, which nothing writes meanwhile.
            unsafe { std::slice::from_raw_parts(self.0, self.1) }.to_vec()
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for Private {
        fn drop(&mut self) {
            // SAFETY: unmapping exactly what `of` mapped.
            unsafe { libc::munmap(self.0.cast(), self.1) };
        }
    }

    /// A VM's memory over a parent's hot file, as a checkpoint hands it over: the file renamed
    /// while it is mapped (the mapping and its own pages stay), what the VM wrote, read once it
    /// is dumped, the file refilled with the VM gone: exactly the dump.
    #[cfg(target_os = "linux")]
    fn hand_over(from: &Path, to: &Path, dump: &Path) -> Refilled {
        let was = mem(6, 0, |p| if p == 3 || p == 5 { 0 } else { 1 + p as u8 });
        let mut h = HotFile::create(&HotKind::Hugetlbfs, from, was.len() as u64).unwrap();
        std::fs::write(dump, &was).unwrap();
        h.fill_from(dump).unwrap();
        h.finish().unwrap();
        let vm = Private::of(from, was.len());
        assert_eq!((vm.read(0), vm.read(PAGE)), (1, 2));
        vm.write(PAGE, 77);
        std::fs::rename(from, to).unwrap();
        // Still its memory: what it wrote, what it hasn't read yet, and a write after the move.
        assert_eq!((vm.read(PAGE), vm.read(2 * PAGE)), (77, 3));
        vm.write(3 * PAGE + 9, 5);
        assert!(
            std::fs::read(to).unwrap() == was,
            "its writes never reach the file"
        );
        let now = vm.dump();
        let own = own_pages_of(std::process::id(), to).expect("found by inode after the rename");
        assert!(own[1] && own[3], "written: its own, {own:?}");
        assert!(!own[0] && !own[2], "only read: the file's, {own:?}");
        drop(vm);
        std::fs::write(dump, &now).unwrap();
        let h = HotFile::open_existing(&HotKind::Hugetlbfs, to, now.len() as u64).unwrap();
        let r = refill(
            h,
            Dump::in_ram(dump),
            Some(&own),
            nonzero(&was),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(
            std::fs::read(to).unwrap() == now,
            "the hot file reads as the dump"
        );
        r
    }

    /// A regular file stands in for the hugetlbfs one (same code path).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_mapped_hot_file_is_handed_over_and_refilled() {
        let d = tempfile::tempdir().unwrap();
        let r = hand_over(
            &d.path().join("huge/snp_a.mem"),
            &d.path().join("huge/snp_b.mem"),
            &d.path().join("dump"),
        );
        assert_eq!(
            r,
            Refilled {
                bytes: 6 * PAGE,
                nonzero_bytes: 5 * PAGE,
                changed_bytes: 2 * PAGE,
            }
        );
    }

    /// On hugetlbfs, with a pool that holds the file and the VM's own pages and no more: the
    /// refill takes no page of its own (the file's holes are reserved since it was created), and
    /// a hole the dump leaves zero stays one.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs root and a 2 MiB hugepage pool"]
    fn a_hugetlbfs_hot_file_is_handed_over_and_refilled_on_the_real_host() {
        let d = tempfile::tempdir().unwrap();
        let store = crate::store::Store::new(&d.path().join("home"), &d.path().join("run"));
        let env = SystemHot {
            store: store.clone(),
            admit_ram: false,
            evict: true,
            lingering: false,
            falls_back: false,
        };
        env.mount(&HotKind::Hugetlbfs).unwrap();
        let nr = format!("{}/nr_hugepages", crate::probe::HUGEPAGES_2M_SYSFS);
        let read = |f: &str| -> u64 {
            std::fs::read_to_string(format!("{}/{f}", crate::probe::HUGEPAGES_2M_SYSFS))
                .unwrap()
                .trim()
                .parse()
                .unwrap()
        };
        let before = read("nr_hugepages");
        // Six for the file; three more the VM has of its own (two written, one a hole read).
        std::fs::write(&nr, (before + 9).to_string()).unwrap();
        assert!(
            read("free_hugepages") - read("resv_hugepages") >= 9,
            "no 2 MiB pages to grow"
        );
        let to = store.hugetlb_hot("snp_B");
        let r = hand_over(&store.hugetlb_hot("snp_A"), &to, &d.path().join("dump"));
        assert_eq!((r.nonzero_bytes, r.changed_bytes), (5 * PAGE, 2 * PAGE));
        {
            use std::os::unix::fs::MetadataExt;
            let md = std::fs::metadata(&to).unwrap();
            assert_eq!(md.blocks() * 512, 5 * PAGE, "the page still zero is still a hole");
        }
        std::fs::remove_file(&to).unwrap();
        std::fs::write(&nr, before.to_string()).unwrap();
        assert_eq!(read("nr_hugepages"), before);
        for m in [store.hugetlbfs(), store.shm(), store.dump_dir()] {
            let c = std::ffi::CString::new(m.to_string_lossy().as_bytes()).unwrap();
            // SAFETY: a NUL-terminated path this test mounted.
            unsafe { libc::umount2(c.as_ptr(), libc::MNT_DETACH) };
        }
    }

    /// By which it leaves other snapshots' small hot tiers alone ([`HotEnv::falls_back`]).
    #[cfg(unix)]
    #[test]
    fn a_daemons_hot_tier_knows_whether_there_are_small_pages_to_go_to() {
        use crate::backing::BackingDecision;
        use propel_proto::api::MemoryBacking::{Hugetlb2m, Uffd4k};
        let store = crate::store::Store::new(Path::new("/var/lib/propel"), Path::new("/run/propel"));
        let only = BackingDecision::only(Hugetlb2m, "");
        assert!(!SystemHot::of_daemon(&store, &only).falls_back());
        let auto = BackingDecision {
            fallback: Some(Uffd4k),
            ..only
        };
        assert!(SystemHot::of_daemon(&store, &auto).falls_back());
    }

    /// The real thing: both tier filesystems mounted under a temp run dir, the 2 MiB pool grown
    /// for the file, a hugetlbfs copy through the shared mapping, and the pool handed back.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs root and a 2 MiB hugepage pool"]
    fn a_hugetlbfs_hot_tier_on_the_real_host() {
        let d = tempfile::tempdir().unwrap();
        let store = crate::store::Store::new(&d.path().join("home"), &d.path().join("run"));
        let env = SystemHot {
            store: store.clone(),
            admit_ram: false,
            evict: true,
            lingering: false,
            falls_back: false,
        };
        let pool = || {
            let r = |f: &str| {
                std::fs::read_to_string(format!("{}/{f}", crate::probe::HUGEPAGES_2M_SYSFS))
                    .unwrap()
                    .trim()
                    .parse::<u64>()
                    .unwrap()
            };
            (r("nr_hugepages"), r("free_hugepages"))
        };
        let before = pool();
        let src = d.path().join("mem");
        let mut v = vec![0u8; (3 * PAGE) as usize];
        v[1] = 1;
        v[(2 * PAGE + 9) as usize] = 2;
        std::fs::write(&src, &v).unwrap();
        let e = env.check(&HotKind::Hugetlbfs).unwrap_err();
        assert!(e.to_string().contains("not a tmpfs mount"), "{e}");
        env.mount(&HotKind::Hugetlbfs).unwrap();
        let info = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
        let canon = |p: PathBuf| std::fs::canonicalize(p).unwrap();
        assert!(mounted(&info, &canon(store.shm()), "tmpfs"));
        assert!(mounted(&info, &canon(store.hugetlbfs()), "hugetlbfs"));
        // Mounting again is a no-op: it doesn't hide what's already there.
        let staged = store.shm().join("staged");
        std::fs::write(&staged, b"x").unwrap();
        env.mount(&HotKind::Hugetlbfs).unwrap();
        assert!(staged.exists());
        std::fs::remove_file(&staged).unwrap();
        let dst = store.hugetlb_hot("snp_TEST");
        let r = install(&env, &HotKind::Hugetlbfs, Dump::in_ram(&src), &dst).unwrap();
        assert_eq!((r.bytes, r.nonzero_bytes), (3 * PAGE, 2 * PAGE));
        assert_eq!(
            std::fs::read(&dst).unwrap(),
            v,
            "hugetlbfs reads back byte for byte"
        );
        // The zero page was never faulted: it stays reserved for the file, so it isn't free for
        // the next one. A second hot file fits only if the pool counts it as taken.
        let resv = || {
            std::fs::read_to_string(format!("{}/resv_hugepages", crate::probe::HUGEPAGES_2M_SYSFS))
                .unwrap()
                .trim()
                .parse::<u64>()
                .unwrap()
        };
        assert!(resv() >= 1, "the unwritten page is reserved");
        std::fs::write(&src, &v).unwrap(); // `install` consumed it
        let dst2 = store.hugetlb_hot("snp_TEST2");
        install(&env, &HotKind::Hugetlbfs, Dump::in_ram(&src), &dst2).unwrap();
        for d in [&dst, &dst2] {
            std::fs::remove_file(d).unwrap();
            env.release(&HotKind::Hugetlbfs, v.len() as u64);
        }
        assert_eq!(pool().0, before.0, "the pool is back to its baseline");
        // The dump tmpfs: 2 MiB pages (or plain tmpfs without THP), a dump preallocated there.
        let info = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
        assert!(mounted(&info, &canon(store.dump_dir()), "tmpfs"));
        let dump = store.dump_staging("op_T").join("mem");
        std::fs::create_dir_all(dump.parent().unwrap()).unwrap();
        assert!(preallocate(&dump, 4 * PAGE).unwrap(), "tmpfs allocates ahead");
        // More than the mount holds (`size=50%`): refused up front, the file gone.
        let e = preallocate(&dump, 1 << 50).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::CapacityExhausted, "{e}");
        assert!(!dump.exists());
        std::fs::remove_dir_all(dump.parent().unwrap()).unwrap();
        for m in [store.hugetlbfs(), store.shm(), store.dump_dir()] {
            let c = std::ffi::CString::new(m.to_string_lossy().as_bytes()).unwrap();
            // SAFETY: unmounting what this test mounted.
            assert_eq!(unsafe { libc::umount(c.as_ptr()) }, 0);
        }
    }

    /// The real tmpfs through a daemon's lives with another backing each: servers map its files, or don't.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs root and a kernel with huge pages on tmpfs"]
    fn a_tmpfs_hot_tier_that_servers_map_on_the_real_host() {
        crate::testkit::given_huge_pages(4, tmpfs_hot_tier_that_servers_map);
    }

    /// The error is that a file wasn't given its 2 MiB pages.
    #[cfg(target_os = "linux")]
    fn tmpfs_hot_tier_that_servers_map() -> Result<(), String> {
        struct Undo(PathBuf);
        impl Drop for Undo {
            fn drop(&mut self) {
                set_mapped(false);
                let c = std::ffi::CString::new(self.0.to_string_lossy().as_bytes()).unwrap();
                // SAFETY: a NUL-terminated path this test mounted.
                unsafe { libc::umount2(c.as_ptr(), libc::MNT_DETACH) };
            }
        }
        let d = tempfile::tempdir().unwrap();
        let store = crate::store::Store::new(&d.path().join("home"), &d.path().join("run"));
        let _undo = Undo(store.shm());
        let env = SystemHot {
            store: store.clone(),
            admit_ram: true,
            evict: false,
            lingering: false,
            falls_back: false,
        };
        let options = || linux::shm_mount(&store.shm()).unwrap().options;
        let taken = |p: &Path| taken(&std::fs::metadata(p).unwrap());
        let id = |c: &str| format!("snp_{}", c.repeat(26));
        // Data in the first and the fourth of five blocks, in pieces a guest's memory comes in.
        let write = |id: &str| {
            let p = store.shm_hot(id);
            let mut h = env.create(&HotKind::Tmpfs, &p, 5 * PAGE, &mut None).unwrap();
            h.write_at(0, &[1; 4096]).unwrap();
            h.write_at(9 * 4096, &[2; 4096]).unwrap();
            h.write_at(4 * PAGE - 4096, &[3; 4096]).unwrap();
            h.finish().unwrap();
            p
        };

        let is_huge = |what: &str, taken: u64, want: u64| {
            assert!(taken <= want, "{what}: {taken} of {want}");
            (taken == want)
                .then_some(())
                .ok_or(format!("{what}: {taken} of {want}"))
        };

        // Files that are only read: small pages, and of each no more than its data.
        env.mount(&HotKind::Tmpfs).unwrap();
        assert!(!options().contains("huge="), "{}", options());
        let old = write(&id("A"));
        assert_eq!(taken(&old), 3 * 4096);
        let bytes = std::fs::read(&old).unwrap();

        // The next daemon's servers map them: what is mounted already changes, and its files stay.
        set_mapped(true);
        env.mount(&HotKind::Tmpfs).unwrap();
        assert!(options().contains("huge=within_size"), "{}", options());
        assert_eq!(std::fs::read(&old).unwrap(), bytes);
        let p = write(&id("B"));
        is_huge("whole blocks, and holes between them", taken(&p), 2 * PAGE)?;
        assert_eq!(std::fs::read(&p).unwrap(), bytes);
        // What is missing of one is promised while it is written, no more and no less, and then nothing:
        // nobody is there to fill it.
        let promised = || crate::instance::host::outstanding_here(&store.instances(), &[]);
        assert_eq!(promised(), (0, 0));
        let big = store.shm_hot(&id("E"));
        let mut h = env.create(&HotKind::Tmpfs, &big, 1 << 30, &mut None).unwrap();
        assert_eq!(promised(), (0, 1 << 30));
        h.write_at(3 * PAGE, &[1; 4096]).unwrap();
        is_huge("what was promised", (1 << 30) - promised().1, PAGE)?;
        h.finish().unwrap();
        assert_eq!(promised(), (0, 0));
        std::fs::remove_file(&big).unwrap();
        for (p, id) in [(&old, id("A")), (&p, id("B"))] {
            env.settle(&HotKind::Tmpfs, p, &id, false);
            assert_eq!(std::fs::read(p).unwrap(), bytes);
        }
        let share = mapped_share(&store).unwrap();
        assert_eq!(share.blocks, 4);
        is_huge("those of the hot files", u64::from(share.is_whole()), 1)?;
        // A dump's file is asked into 2 MiB pages before it is written, so what is written is in them. (By a
        // mount that gives it none: here there may be plenty.)
        linux::remount_shm(&store.shm(), &["huge=never"]).unwrap();
        let to = StagingDir::beside(&HotKind::Tmpfs, store.mem_staging(&HotKind::Tmpfs, "op_T"));
        std::fs::create_dir_all(to.path()).unwrap();
        assert!(env.stage(&to, 4 * PAGE).unwrap());
        env.prepare(&to);
        is_huge("a dump's file", taken(&to.mem()), 4 * PAGE)?;
        // Data in the second and the fourth of four blocks.
        let dump = std::fs::OpenOptions::new().write(true).open(to.mem()).unwrap();
        for at in [PAGE, 3 * PAGE + 4096] {
            std::os::unix::fs::FileExt::write_all_at(&dump, &[5; 4096], at).unwrap();
        }
        // It becomes the hot file, without its zeros, and nobody asked for more in the pause.
        let hot = store.shm_hot(&id("D"));
        let r = install(&env, &HotKind::Tmpfs, Dump::in_ram(&to.mem()), &hot).unwrap();
        assert_eq!((r.bytes, r.nonzero_bytes), (4 * PAGE, 2 * PAGE));
        is_huge("the file it becomes", taken(&hot), 2 * PAGE)?;
        let share = huge::measure(&std::fs::File::open(&hot).unwrap()).unwrap();
        assert_eq!(share.blocks, 2);
        is_huge("those of that file", u64::from(share.is_whole()), 1)?;
        std::fs::remove_dir_all(to.path()).unwrap();
        std::fs::remove_file(&hot).unwrap();
        env.mount(&HotKind::Tmpfs).unwrap();
        // All of the RAM, not the half that a tmpfs has unasked: a server that fills a hole of its file dies
        // on a full one.
        let mib_of = |text: &str, key: &str| {
            let at = text.find(key).unwrap() + key.len();
            let kib = text[at..]
                .trim_start()
                .split(|c: char| !c.is_ascii_digit())
                .next();
            kib.unwrap().parse::<u64>().unwrap() >> 10
        };
        let ram = mib_of(&std::fs::read_to_string("/proc/meminfo").unwrap(), "MemTotal:");
        let size = mib_of(&options(), "size=");
        assert!(size * 10 >= ram * 9, "{size} of {ram} MiB: {}", options());
        // What a build stages beside them takes no more than it did.
        let small = store.shm().join("small");
        std::fs::write(&small, b"x").unwrap();
        assert_eq!(taken(&small), 4096);
        // Mounted otherwise by hand, it is changed too; as it should be, it is left alone.
        linux::remount_shm(&store.shm(), &["huge=always"]).unwrap();
        env.mount(&HotKind::Tmpfs).unwrap();
        env.mount(&HotKind::Tmpfs).unwrap();
        assert!(options().contains("huge=within_size"), "{}", options());

        // And back.
        set_mapped(false);
        env.mount(&HotKind::Tmpfs).unwrap();
        assert!(!options().contains("huge="), "{}", options());
        assert_eq!(std::fs::read(&p).unwrap(), bytes);
        assert_eq!(taken(&write(&id("C"))), 3 * 4096);
        assert_eq!(promised(), (0, 0));
        Ok(())
    }

    #[test]
    fn a_mount_changes_only_when_the_backing_did() {
        let small = "rw,size=8167292k,mode=755,inode64";
        let within = "rw,size=16334584k,mode=755,huge=within_size,inode64";
        let always = "rw,size=8167292k,mode=755,huge=always,inode64";
        assert_eq!(shm_change(small, false), None);
        assert_eq!(shm_change(within, true), None);
        for other in [small, always] {
            let [first, plain] = shm_change(other, true).unwrap();
            assert_eq!(first, "size=100%,huge=within_size");
            assert!(
                !plain.contains("huge="),
                "a kernel without it takes the size alone"
            );
        }
        for other in [within, always] {
            let [first, kept] = shm_change(other, false).unwrap();
            assert_eq!(first, "size=50%,huge=never");
            assert_eq!(kept, "huge=never", "with more on it than half the RAM");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_hot_file_lacks_its_holes() {
        let d = tempfile::tempdir().unwrap();
        let hot = crate::store::Store::new(Path::new(""), d.path()).shm_hot_dir();
        let of = |name: &str| len_and_holes(d.path(), name);
        assert_eq!(of("none.mem"), None);
        std::fs::create_dir_all(&hot).unwrap();
        let f = std::fs::File::create(hot.join("a.mem")).unwrap();
        f.set_len(4 * PAGE).unwrap();
        assert_eq!(of("a.mem"), Some((4 * PAGE, 4 * PAGE)));
        // One full, and more than its length on this filesystem: it lacks nothing.
        std::fs::write(hot.join("b.mem"), [1; 5]).unwrap();
        assert!(taken(&std::fs::metadata(hot.join("b.mem")).unwrap()) >= 5);
        assert_eq!(of("b.mem"), Some((5, 0)));
    }

    #[cfg(unix)]
    /// A sparse file: data, a hole, data again (one byte at the end of its page), a hole.
    fn sparse(d: &Path, pages: u64) -> (PathBuf, Vec<u8>) {
        use std::os::unix::fs::FileExt;
        let p = d.join("sparse");
        let f = std::fs::File::create(&p).unwrap();
        f.set_len(pages * PAGE).unwrap();
        f.write_all_at(&[1; 10], 3).unwrap();
        f.write_all_at(&[2], 5 * PAGE - 1).unwrap();
        let mut v = vec![0u8; (pages * PAGE) as usize];
        v[3..13].fill(1);
        v[(5 * PAGE - 1) as usize] = 2;
        (p, v)
    }

    #[cfg(unix)]
    #[test]
    fn the_gaps_are_what_was_not_written() {
        assert_eq!(gaps(100, vec![]), [(0, 100)]);
        assert_eq!(
            gaps(100, vec![(60, 70), (0, 20), (20, 30), (65, 68)]),
            [(30, 60), (70, 100)]
        );
        assert_eq!(gaps(100, vec![(0, 100)]), []);
        assert_eq!(gaps(0, vec![]), []);
    }

    /// Without being told, APFS makes this one 256 MiB.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_file_on_disk_takes_only_the_room_of_what_it_holds() {
        use std::os::unix::fs::MetadataExt;
        let d = tempfile::tempdir().unwrap();
        let len = 256 << 20;
        let mut h = HotFile::create(&HotKind::Disk, &d.path().join("h"), len).unwrap();
        let data = vec![7; 64 << 10];
        for at in (0..len).step_by(8 << 20) {
            h.write_at(at, &data).unwrap();
        }
        let p = h.finish().unwrap();
        let f = std::fs::File::open(&p).unwrap();
        // SAFETY: an open file. (The unit tests' `fsync` does nothing.)
        assert_eq!(unsafe { libc::fsync(std::os::fd::AsRawFd::as_raw_fd(&f)) }, 0);
        let m = f.metadata().unwrap();
        assert_eq!(m.len(), len);
        assert!(m.blocks() * 512 < 4 << 20, "{} blocks", m.blocks());
    }

    #[cfg(unix)]
    #[test]
    fn holes_are_skipped_unread() {
        let d = tempfile::tempdir().unwrap();
        let (p, _) = sparse(d.path(), 8);
        let f = std::fs::File::open(&p).unwrap();
        let pages = extent_pages(&data_extents(&f, 8 * PAGE));
        // Linux filesystems report the holes; elsewhere every page is scanned.
        assert!(pages.contains(&0) && pages.contains(&4), "{pages:?}");
        assert!(
            pages.windows(2).all(|w| w[0] < w[1]),
            "ascending, no repeats: {pages:?}"
        );
        #[cfg(target_os = "linux")]
        if pages.len() < 8 {
            assert!(!pages.contains(&7), "the trailing hole: {pages:?}");
        }
        // A file that is all hole has no data pages (or, without SEEK_DATA, all of them).
        let empty = d.path().join("hole");
        let h = std::fs::File::create(&empty).unwrap();
        h.set_len(3 * PAGE).unwrap();
        let n = extent_pages(&data_extents(&h, 3 * PAGE)).len();
        assert!(n == 0 || n == 3, "{n}");
        assert!(data_extents(&h, 0).is_empty());
        // A short tail page counts.
        let tail = d.path().join("tail");
        std::fs::write(&tail, vec![5u8; (PAGE + 7) as usize]).unwrap();
        let t = std::fs::File::open(&tail).unwrap();
        assert_eq!(extent_pages(&data_extents(&t, PAGE + 7)), vec![0, 1]);
    }

    #[test]
    fn a_parallel_scan_sees_every_nonzero_page_once() {
        let d = tempfile::tempdir().unwrap();
        // 64 pages, every third one non-zero in a different byte.
        let n = 64u64;
        let mut v = vec![0u8; (n * PAGE) as usize];
        for i in (0..n).step_by(3) {
            v[(i * PAGE + i * 977 % PAGE) as usize] = i as u8 + 1;
        }
        let src = d.path().join("mem");
        std::fs::write(&src, &v).unwrap();
        let seen = Mutex::new(Vec::new());
        let (len, nz) = scan_pages(&src, |off, data| {
            assert_eq!(data.len() as u64, PAGE);
            assert!(!is_zero(data));
            seen.lock().unwrap().push(off);
            Ok(())
        })
        .unwrap();
        let mut seen = seen.into_inner().unwrap();
        seen.sort_unstable();
        let want: Vec<u64> = (0..n).step_by(3).map(|i| i * PAGE).collect();
        assert_eq!(seen, want);
        assert_eq!((len, nz), (n * PAGE, want.len() as u64 * PAGE));
        // Byte for byte through the mapped writer (a regular file stands in for hugetlbfs).
        let dst = d.path().join("out/hot.mem");
        let r = install(&PlainDirs, &HotKind::Hugetlbfs, Dump::in_ram(&src), &dst);
        #[cfg(target_os = "linux")]
        {
            let r = r.unwrap();
            assert_eq!((r.bytes, r.nonzero_bytes), (len, nz));
            assert!(r.alloc_ms >= 0.0 && r.alloc_ms <= r.ms);
            assert!(std::fs::read(&dst).unwrap() == v, "byte-identical");
        }
        #[cfg(not(target_os = "linux"))]
        assert!(r.is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_sparse_staging_file_installs_byte_for_byte() {
        let d = tempfile::tempdir().unwrap();
        let (src, v) = sparse(d.path(), 8);
        let mut h = HotFile::create(&HotKind::Tmpfs, &d.path().join("t/hot.mem"), 8 * PAGE).unwrap();
        let (len, nz) = h.fill_from(&src).unwrap();
        assert_eq!((len, nz), (8 * PAGE, 2 * PAGE));
        assert!(std::fs::read(h.finish().unwrap()).unwrap() == v);
    }

    #[test]
    fn the_first_error_stops_the_scan() {
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("mem");
        std::fs::write(&src, vec![1u8; (40 * PAGE) as usize]).unwrap();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let e = scan_pages(&src, |off, _| {
            calls.fetch_add(1, Ordering::Relaxed);
            Err(PropelError::Internal(format!("no room at {off}")))
        })
        .unwrap_err();
        assert!(e.to_string().contains("no room at"), "{e}");
        // Each thread stops after (at most) the page it was on.
        assert!(calls.into_inner() <= COPY_THREADS);
        // An empty file has nothing to scan (and isn't mapped).
        let empty = d.path().join("empty");
        std::fs::write(&empty, b"").unwrap();
        assert_eq!(scan_pages(&empty, |_, _| panic!("no pages")).unwrap(), (0, 0));
        // A writer refuses to write past the file, from any thread.
        let mut h = HotFile::create(&HotKind::Tmpfs, &d.path().join("small"), PAGE).unwrap();
        let e = h.fill_from(&src).unwrap_err();
        assert!(e.to_string().contains("beyond"), "{e}");
        // An offset whose end overflows is beyond the file too, not a wrapped write.
        let e = h.writer().write_at(u64::MAX, b"ab").unwrap_err();
        assert!(e.to_string().contains("beyond"), "{e}");
    }

    #[cfg(unix)]
    /// Holes inside a page that holds data are never read: through a tmpfs mapping, reading one
    /// would allocate it. Each data extent is passed alone, and the copy is still exact.
    #[test]
    fn holes_inside_a_page_are_not_read() {
        use std::os::unix::fs::{FileExt, MetadataExt};
        // tmpfs where the host has one (where a read fault allocates), a temp dir otherwise.
        let d = tempfile::tempdir_in("/dev/shm")
            .or_else(|_| tempfile::tempdir())
            .unwrap();
        let p = d.path().join("mem");
        let f = std::fs::File::create(&p).unwrap();
        f.set_len(2 * PAGE).unwrap();
        f.write_all_at(&[1; 3], 5).unwrap();
        f.write_all_at(&[2], PAGE - 1).unwrap();
        f.write_all_at(&[3; 4096], PAGE + 8192).unwrap();
        drop(f);
        let blocks = || std::fs::metadata(&p).unwrap().blocks();
        let before = blocks();
        let seen = Mutex::new(Vec::new());
        let (len, nz) = scan_pages(&p, |off, data| {
            seen.lock().unwrap().push((off, data.len()));
            Ok(())
        })
        .unwrap();
        assert_eq!((len, nz), (2 * PAGE, 2 * PAGE));
        assert_eq!(blocks(), before, "the scan allocated a hole");
        let mut seen = seen.into_inner().unwrap();
        seen.sort_unstable();
        let f = std::fs::File::open(&p).unwrap();
        if data_extents(&f, len).len() > 1 {
            // The filesystem reports holes: only the data extents were passed.
            assert!(
                seen.len() >= 3 && seen.iter().all(|&(_, n)| n < PAGE as usize),
                "{seen:?}"
            );
        }
        let mut want = vec![0u8; (2 * PAGE) as usize];
        want[5..8].fill(1);
        want[(PAGE - 1) as usize] = 2;
        want[(PAGE + 8192) as usize..(PAGE + 8192 + 4096) as usize].fill(3);
        let out = d.path().join("hot.mem");
        let mut h = HotFile::create(&HotKind::Tmpfs, &out, 2 * PAGE).unwrap();
        h.fill_from(&p).unwrap();
        assert!(std::fs::read(h.finish().unwrap()).unwrap() == want);
        // All hole: nothing is passed and nothing counts.
        let hole = d.path().join("hole");
        std::fs::File::create(&hole).unwrap().set_len(3 * PAGE).unwrap();
        assert_eq!(
            scan_pages(&hole, |_, _| panic!("a hole has no data")).unwrap(),
            (3 * PAGE, 0)
        );
    }

    /// A descriptor `lseek` can't search (a pipe) reports the whole file as data.
    #[cfg(target_os = "linux")]
    #[test]
    fn extents_fall_back_to_the_whole_file() {
        let mut fds = [0; 2];
        // SAFETY: a fresh pipe; both ends are owned by the `File`s below.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        use std::os::fd::FromRawFd;
        // SAFETY: the descriptors were just created and nothing else owns them.
        let (r, _w) = unsafe {
            (
                std::fs::File::from_raw_fd(fds[0]),
                std::fs::File::from_raw_fd(fds[1]),
            )
        };
        assert_eq!(data_extents(&r, 3 * PAGE + 1), vec![(0, 3 * PAGE + 1)]);
        assert_eq!(extent_pages(&data_extents(&r, 3 * PAGE + 1)), vec![0, 1, 2, 3]);
        assert!(data_extents(&r, 0).is_empty());
        // Extents sharing a page list it once.
        assert_eq!(extent_pages(&[(0, 10), (20, 30), (PAGE, PAGE + 1)]), vec![0, 1]);
    }

    #[test]
    fn mounts_lists_each_decoded() {
        let mi = "22 1 0:5 / /run rw shared:5 - tmpfs tmpfs rw\n\
                  40 22 0:40 / /run/propel/hot\\040x rw - hugetlbfs propel rw\n\
                  bogus\n\
                  41 22 0:41 / /short rw -\n";
        let m = |point: &str, fstype: &str, source: &str, options: &str| Mount {
            point: point.into(),
            fstype: fstype.into(),
            source: source.into(),
            options: options.into(),
        };
        assert_eq!(
            mounts(mi),
            [
                m("/run", "tmpfs", "tmpfs", "rw"),
                m("/run/propel/hot x", "hugetlbfs", "propel", "rw")
            ]
        );
    }

    #[test]
    fn mountinfo_lookup() {
        let info = "22 1 0:21 / /run rw,nosuid shared:5 - tmpfs tmpfs rw,size=1632280k\n\
                    40 22 0:35 / /run/propel/shm rw,nosuid,nodev - tmpfs propel rw,size=8G\n\
                    41 22 0:36 / /run/propel/hugetlbfs rw - hugetlbfs propel rw,pagesize=2M\n";
        assert!(mounted(info, Path::new("/run/propel/shm"), "tmpfs"));
        assert!(mounted(info, Path::new("/run/propel/hugetlbfs"), "hugetlbfs"));
        assert!(!mounted(info, Path::new("/run/propel/hugetlbfs"), "tmpfs"));
        assert!(!mounted(info, Path::new("/run/propel"), "tmpfs"));
        assert!(!mounted("garbage", Path::new("/run"), "tmpfs"));
        // Paths with spaces are escaped in mountinfo.
        let esc = "50 22 0:40 / /srv/my\\040run/shm rw - tmpfs propel rw\n";
        assert!(mounted(esc, Path::new("/srv/my run/shm"), "tmpfs"));
        assert_eq!(unescape_mountinfo(r"a\134b\011c\x"), "a\\b\tc\\x");
    }

    #[test]
    fn a_hot_files_hold_lasts_until_it_is_finished_or_dropped() {
        struct Flag(std::sync::Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Flag {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let d = tempfile::tempdir().unwrap();
        for finish in [true, false] {
            let gone = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let mut h = HotFile::create(&HotKind::Tmpfs, &d.path().join(format!("h{finish}")), 4)
                .unwrap()
                .holding(Hold::new(0, Flag(gone.clone())));
            h.write_at(0, b"ab").unwrap();
            assert!(
                !gone.load(std::sync::atomic::Ordering::SeqCst),
                "held while it fills"
            );
            if finish {
                h.finish().unwrap();
            } else {
                drop(h);
            }
            assert!(gone.load(std::sync::atomic::Ordering::SeqCst));
        }
    }

    #[test]
    fn nonzero_runs_are_aligned_to_the_file_and_coalesced() {
        let z = ZERO_RUN as usize;
        let mut v = vec![0u8; 4 * z];
        v[1] = 1; // block 0
        v[z + 5] = 1; // block 1: coalesced with 0
        v[3 * z + 9] = 1; // block 3
        assert_eq!(nonzero_runs(0, &v), vec![(0, 2 * z), (3 * z, 4 * z)]);
        // At an unaligned file offset the edges are partial blocks of the file's.
        let w = vec![1u8; 10];
        assert_eq!(nonzero_runs(ZERO_RUN - 4, &w), vec![(0, 10)]);
        let mut w = vec![0u8; 10];
        w[9] = 1;
        assert_eq!(nonzero_runs(ZERO_RUN - 4, &w), vec![(4, 10)]);
        assert!(nonzero_runs(7, &[0u8; 9000]).is_empty());
        assert!(nonzero_runs(0, &[]).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_tmpfs_hot_file_leaves_its_zero_blocks_unwritten() {
        let shm = tempfile::tempdir_in("/dev/shm");
        let on_shm = shm.is_ok();
        let d = shm.or_else(|_| tempfile::tempdir()).unwrap();
        let p = d.path().join("hot.mem");
        let mut h = HotFile::create(&HotKind::Tmpfs, &p, 2 * PAGE).unwrap();
        // One 2 MiB page: a single non-zero byte in its first 4 KiB, the rest zero.
        let mut page = vec![0u8; PAGE as usize];
        page[100] = 7;
        h.write_at(0, &page).unwrap();
        let f = h.finish().unwrap();
        // Linux's tmpfs allocates by 4 KiB: it holds one block, not the whole 2 MiB. Only there:
        // a fallback directory (APFS on macOS, any other filesystem) may allocate around a
        // sparse write, which says nothing about what was written.
        if cfg!(target_os = "linux") && on_shm {
            use std::os::unix::fs::MetadataExt;
            let blocks = std::fs::metadata(&f).unwrap().blocks() * 512;
            assert!(blocks < PAGE, "{blocks} bytes allocated for 4 KiB of data");
        }
        let back = std::fs::read(&f).unwrap();
        assert_eq!(back[100], 7);
        assert!(back.iter().enumerate().all(|(i, &b)| i == 100 || b == 0));
    }

    /// A descriptor still open elsewhere (a process being started) doesn't keep its pages.
    #[test]
    fn an_unfinished_hot_file_is_emptied_and_removed() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("hot.mem");
        let made = || {
            std::fs::write(&p, [1u8; 4096]).unwrap();
            std::fs::File::open(&p).unwrap()
        };
        let open = made();
        drop(Unfinished::new(&p));
        assert!(!p.exists());
        assert_eq!(open.metadata().unwrap().len(), 0);
        let open = made();
        Unfinished::new(&p).disarm();
        assert!(p.exists());
        assert_eq!(open.metadata().unwrap().len(), 4096);
    }

    fn packed(d: &Path, img: &[u8]) -> (crate::chunks::ChunkIndex, std::fs::File) {
        let body = d.join("mem.chunks");
        let mut out = Vec::new();
        let ix = crate::chunks::write_chunks(std::io::Cursor::new(img), PAGE, &mut out).unwrap();
        std::fs::write(&body, out).unwrap();
        (ix, std::fs::File::open(body).unwrap())
    }

    /// Pages with data at both ends, zero pages between, a short tail.
    fn memory(pages: u64) -> Vec<u8> {
        let mut v = vec![0u8; (pages * PAGE + 4096) as usize];
        for p in (0..pages).step_by(2) {
            let at = (p * PAGE) as usize;
            v[at + (p as usize * 31) % 4096] = p as u8 + 1;
            v[at + PAGE as usize - 1] = 0xee;
        }
        let n = v.len();
        v[n - 1] = 9;
        v
    }

    #[test]
    fn chunks_rehydrate_in_parallel_byte_for_byte() {
        let d = tempfile::tempdir().unwrap();
        let img = memory(13);
        let (ix, src) = packed(d.path(), &img);
        let kinds: Vec<HotKind> = if cfg!(target_os = "linux") {
            // A regular file's shared mapping stands in for hugetlbfs (same code path).
            vec![HotKind::Tmpfs, HotKind::Hugetlbfs]
        } else {
            vec![HotKind::Tmpfs]
        };
        for kind in kinds {
            let p = d.path().join(format!("hot-{}", kind.as_str()));
            let len = if kind == HotKind::Hugetlbfs {
                (img.len() as u64).div_ceil(PAGE) * PAGE
            } else {
                img.len() as u64
            };
            let mut h = HotFile::create(&kind, &p, len).unwrap();
            let n = h.fill_chunks(&ix, &src, &AtomicBool::new(false)).unwrap();
            assert_eq!(n, ix.pages.len() as u64);
            let back = std::fs::read(h.finish().unwrap()).unwrap();
            assert!(back[..img.len()] == img[..], "{kind:?}: byte for byte");
        }
    }

    #[test]
    fn a_rehydrate_stops_on_a_corrupt_chunk_or_a_cancel() {
        let d = tempfile::tempdir().unwrap();
        let img = memory(9);
        let (ix, _) = packed(d.path(), &img);
        let mut body = std::fs::read(d.path().join("mem.chunks")).unwrap();
        body[ix.pages[2].off as usize + 3] ^= 0x40;
        std::fs::write(d.path().join("bad"), &body).unwrap();
        let bad = std::fs::File::open(d.path().join("bad")).unwrap();
        let mut h = HotFile::create(&HotKind::Tmpfs, &d.path().join("h1"), img.len() as u64).unwrap();
        let e = h.fill_chunks(&ix, &bad, &AtomicBool::new(false)).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::RestoreFailed, "{e}");
        assert!(e.to_string().contains("chunk 4"), "names the chunk: {e}");
        let good = std::fs::File::open(d.path().join("mem.chunks")).unwrap();
        let mut h = HotFile::create(&HotKind::Tmpfs, &d.path().join("h2"), img.len() as u64).unwrap();
        let e = h.fill_chunks(&ix, &good, &AtomicBool::new(true)).unwrap_err();
        assert!(e.to_string().contains("cancelled"), "{e}");
        // A hot file too small for the image is refused, not overrun.
        let mut h = HotFile::create(&HotKind::Tmpfs, &d.path().join("h3"), PAGE).unwrap();
        let e = h.fill_chunks(&ix, &good, &AtomicBool::new(false)).unwrap_err();
        assert!(e.to_string().contains("beyond"), "{e}");
    }

    #[test]
    fn a_dump_is_preallocated_at_its_size() {
        let d = tempfile::tempdir_in("/dev/shm")
            .or_else(|_| tempfile::tempdir())
            .unwrap();
        let p = d.path().join("mem");
        std::fs::write(&p, b"stale").unwrap();
        let allocated = preallocate(&p, 3 * PAGE).unwrap();
        assert_eq!(
            std::fs::metadata(&p).unwrap().len(),
            ahead_len(3 * PAGE),
            "replaced"
        );
        #[cfg(unix)]
        if allocated {
            use std::os::unix::fs::MetadataExt;
            assert!(std::fs::metadata(&p).unwrap().blocks() * 512 >= 3 * PAGE);
        }
        #[cfg(target_os = "macos")]
        assert!(allocated);
        #[cfg(not(unix))]
        assert!(!allocated);
        assert!(std::fs::read(&p).unwrap().iter().all(|&b| b == 0));
        assert!(!preallocate(&d.path().join("empty"), 0).unwrap());
        assert!(preallocate(&d.path().join("no/such/dir/mem"), PAGE).is_err());
    }

    /// Who reads the refusal is to make room where it is short.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_dump_that_a_tmpfs_has_no_room_for_is_short_of_ram() {
        let Ok(d) = tempfile::tempdir_in("/dev/shm") else {
            return;
        };
        assert!(in_ram(d.path()) && !in_ram(Path::new("/proc")));
        let e = preallocate(&d.path().join("mem"), 1 << 50).unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::CapacityExhausted, "{e}");
        assert!(e.to_string().contains(DUMP_RAM), "{e}");
    }

    /// Where the dump goes to the store's disk, its space is what admits it.
    #[cfg(unix)]
    #[test]
    fn a_dump_short_of_disk_space_has_idle_hot_tiers_evicted() {
        let d = tempfile::tempdir().unwrap();
        let env = SystemHot {
            store: crate::store::Store::new(d.path(), &d.path().join("run")),
            admit_ram: true,
            evict: true,
            lingering: false,
            falls_back: false,
        };
        let to = StagingDir::beside(&HotKind::Disk, d.path());
        let mut asked = 0;
        let e = env
            .stage_evicting(&to, 1 << 50, &mut |short| {
                assert!(crate::snapshots::shortfall_mib(short).is_some_and(|m| m > 1 << 20));
                asked += 1;
                asked < 3
            })
            .unwrap_err();
        assert_eq!(asked, 3, "until nothing more goes");
        assert!(e.to_string().contains(DUMP_SPACE), "{e}");
        assert!(!to.mem().exists());
        // By itself it finds none to evict here.
        assert!(env.stage(&to, 1 << 50).is_err());
        assert!(env.stage(&to, PAGE).unwrap());
    }

    #[test]
    fn the_dump_mount_falls_back_to_plain_tmpfs() {
        // The kernel takes huge=always: the first.
        let mut seen = Vec::new();
        let i = first_accepted(&DUMP_MOUNT, |o| {
            seen.push(o.to_owned());
            Ok(())
        })
        .unwrap();
        assert_eq!((i, seen.len()), (0, 1));
        assert!(DUMP_MOUNT[0].contains("huge=always") && !DUMP_MOUNT[1].contains("huge"));
        // A kernel without THP refuses `huge=` (EINVAL): plain tmpfs.
        let i = first_accepted(&DUMP_MOUNT, |o| {
            if o.contains("huge=") {
                Err(std::io::Error::from_raw_os_error(22))
            } else {
                Ok(())
            }
        })
        .unwrap();
        assert_eq!(i, 1);
        // Nothing taken: the last error.
        let e = first_accepted(&DUMP_MOUNT, |_| Err(std::io::Error::other("no mounts here"))).unwrap_err();
        assert!(e.to_string().contains("no mounts here"));
        assert_eq!(
            first_accepted(&[], |_| Ok(())).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
    }
}
