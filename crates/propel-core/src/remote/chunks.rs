//! [`RemoteChunks`]: a snapshot's memory paged in from an object store (spec §3.1).
//!
//! The index (`mem.index.json`) is local — `pull` fetched it, pinned by `index_sha256` — and
//! each stored 2 MiB page is one Range GET of its zstd frame in `mem.chunks`, checked against
//! the index's sha256 **before** it is decompressed, then kept in the same LRU discipline as the
//! disk tier ([`crate::pagesource::PageCache`]). Omitted (all-zero) pages cost no request.
//!
//! **Bounded retries** ([`FetchPolicy`]): a chunk gets at most `attempts` requests; a frame
//! that fails its sha256 is retried once from the origin, then fails for good; transport errors
//! back off exponentially (`backoff_min` → `backoff_max`). Past any limit the read fails with
//! `remote_fetch_failed` naming the chunk. If the guest asked for it, the UFFD handler stops: the
//! supervisor kills the VM (`crashed`, or `stopped` for a volume, whose next wake cold-boots). A chunk
//! that was only loaded ahead is left for when the guest asks.
//!
//! **The stall budget** (`stall_budget`) is how long a degraded store may keep an instance waiting in
//! all. A load stalls from [`STALL`] (100 ms) after its start on, its retries and backoffs included, and
//! what counts is the time during which at least one load is stalling ([`Stalls`]): ten that hang
//! together for a second are one second. A healthy store's loads (a few ms each) never spend any,
//! however many a wake needs. Loads ahead count like the others, as the guest may be waiting for them;
//! that they don't use the budget up is the next paragraph's.
//!
//! **Loading ahead** ([`PageSource::helpers`]): a load is a wait for the network, so [`HELPERS`] threads
//! do it at once. Where that is more than the link carries (a slow one, or many servers waking at the
//! same time) each load takes that much longer, stalls, and would end a server that is served well one
//! chunk at a time. So for each [`HALVED_AFTER`] of stalls only half as many go on, down to none: the
//! guest's own faults then have the link, and most of the budget, for themselves.
//!
//! **One fetch per chunk:** the UFFD handler serves a whole chunk per fault
//! ([`PageSource::block_size`] is `page_bytes`) and places each once, so each chunk is normally fetched,
//! verified and decompressed once (served at 64 KiB, a CI runner's local disk wake loaded ~800 chunks
//! 7899 times). A part of a chunk read later (a fault queued before its block was copied) comes from
//! the LRU, or else, as a whole chunk tried again after `EAGAIN` does, from a [`Spill`]: each verified
//! frame is kept in a sparse, already-unlinked file on the store's disk at its `mem.chunks` offset and
//! re-read from there (re-verified, then decompressed): no second request, no RAM held, and nothing
//! left behind by a crash.
//!
//! **Concurrency:** reads of different chunks share nothing but the store's keep-alive pool: no lock is
//! held during a request, a file access or a decompression. A fault is served by a thread of its own and
//! takes a kept connection or opens one, so it never waits behind chunks that are loaded ahead.

use super::{ObjectStore, RangeGet, StoreError};
use crate::chunks::{ChunkEntry, ChunkIndex};
use crate::digest::Sha256Hex;
use crate::pagesource::{
    CHUNK_CACHE_PAGES, ChunkTier, PageCache, PageSource, STALL, Telemetry, read_chunked,
};
use crate::{PropelError, Result};
use propel_proto::api::ChunkStats;
use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use zstd::bulk::Decompressor;

/// Threads that load chunks ahead of the guest's faults.
pub const HELPERS: usize = 16;
/// Half of them stop each time the loads have stalled for this long.
const HALVED_AFTER: Duration = Duration::from_millis(500);

/// How hard a remote chunk is tried (spec §3.1 defaults).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FetchPolicy {
    /// Requests per chunk, the first included.
    pub attempts: u32,
    /// Requests per chunk whose frames fail their sha256 (the first, then one from the origin).
    pub corrupt_attempts: u32,
    /// One request's whole budget.
    pub timeout: Duration,
    /// The first retry's backoff, doubled per retry up to `backoff_max`.
    pub backoff_min: Duration,
    pub backoff_max: Duration,
    /// The instance's stalls in all: the time during which a chunk load was past [`STALL`], retries and
    /// backoffs included.
    pub stall_budget: Duration,
}

impl Default for FetchPolicy {
    fn default() -> Self {
        FetchPolicy {
            attempts: 3,
            corrupt_attempts: 2,
            timeout: Duration::from_secs(2),
            backoff_min: Duration::from_millis(50),
            backoff_max: Duration::from_millis(400),
            stall_budget: Duration::from_secs(10),
        }
    }
}

impl FetchPolicy {
    /// The backoff before retry `n` (1-based).
    pub fn backoff(&self, n: u32) -> Duration {
        self.backoff_min
            .saturating_mul(1 << (n.saturating_sub(1)).min(16))
            .min(self.backoff_max)
    }
}

/// How long the loads of an instance have stalled: the time during which at least one of them was.
#[derive(Debug, Default)]
struct Stalls(Mutex<Counted>);

#[derive(Debug, Default)]
struct Counted {
    /// When each load under way began, the oldest first.
    loads: Vec<Instant>,
    spent: Duration,
    /// `spent` is the count up to here.
    until: Option<Instant>,
}

/// A load under way, until it is dropped.
struct Load<'a> {
    stalls: &'a Stalls,
    since: Instant,
}

impl Stalls {
    fn counted(&self) -> MutexGuard<'_, Counted> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn load(&self) -> Load<'_> {
        let mut c = self.counted();
        let since = Instant::now();
        c.loads.push(since);
        Load { stalls: self, since }
    }

    fn spent(&self) -> Duration {
        self.counted().count(Instant::now())
    }
}

impl Counted {
    /// Counts up to `now`. As every load's end counts too, those under way are all that can have stalled
    /// since the last time, and the oldest of them for the longest.
    fn count(&mut self, now: Instant) -> Duration {
        if let Some(&oldest) = self.loads.first() {
            let from = self.until.map_or(oldest + STALL, |u| u.max(oldest + STALL));
            self.spent += now.saturating_duration_since(from);
        }
        self.until = Some(now);
        self.spent
    }
}

impl Drop for Load<'_> {
    fn drop(&mut self) {
        let mut c = self.stalls.counted();
        c.count(Instant::now());
        if let Some(i) = c.loads.iter().position(|t| *t == self.since) {
            c.loads.remove(i);
        }
    }
}

/// A remote `propel.chunks/v1` image as a [`PageSource`].
pub struct RemoteChunks {
    index: ChunkIndex,
    /// `mem.chunks`' key.
    key: String,
    get: Arc<dyn RangeGet>,
    policy: FetchPolicy,
    telemetry: Telemetry,
    stalls: Stalls,
    spill: Option<Spill>,
    /// Decompressors no thread uses just now.
    zstd: Mutex<Vec<Decompressor<'static>>>,
    cache: Mutex<PageCache>,
}

impl std::fmt::Debug for RemoteChunks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteChunks")
            .field("key", &self.key)
            .field("total", &self.index.total_bytes)
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

fn fetch_failed(message: String, chunk: Option<u64>) -> PropelError {
    PropelError::RemoteFetchFailed { message, chunk }
}

impl RemoteChunks {
    /// Pages `index`'s image in from `key` (`mem.chunks`) through `get`.
    pub fn new(
        index: ChunkIndex,
        key: String,
        get: Arc<dyn RangeGet>,
        policy: FetchPolicy,
    ) -> Result<RemoteChunks> {
        index
            .validate()
            .map_err(|e| fetch_failed(format!("{key}: {e}"), None))?;
        Ok(RemoteChunks {
            index,
            key,
            get,
            policy,
            telemetry: Telemetry::default(),
            stalls: Stalls::default(),
            spill: None,
            zstd: Mutex::default(),
            cache: Mutex::new(PageCache::new(CHUNK_CACHE_PAGES)),
        })
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    /// Keeps fetched frames in `spill`, so each chunk is fetched once.
    pub fn with_spill(mut self, spill: Spill) -> RemoteChunks {
        self.spill = Some(spill);
        self
    }

    /// Fills `out` with page `idx`, all of it.
    fn load(&self, idx: u64, out: &mut [u8]) -> Result<()> {
        let Some(e) = self.index.frame(idx) else {
            out.fill(0);
            return Ok(());
        };
        let frame = self.frame(e)?;
        let decoders = || self.zstd.lock().unwrap_or_else(PoisonError::into_inner);
        let spare = decoders().pop();
        let mut zstd = spare
            .map_or_else(Decompressor::new, Ok)
            .map_err(PropelError::internal)?;
        let why = match zstd.decompress_to_buffer(&frame, out) {
            Ok(n) if n == out.len() => {
                decoders().push(zstd);
                return Ok(());
            }
            Ok(n) => format!("decompressed to {n} bytes, expected {}", out.len()),
            Err(e) => format!("zstd: {e}"),
        };
        Err(self.failed(e, &why))
    }

    /// The frame of `e`, verified: the spill's, or else the store's, which is kept there.
    fn frame(&self, e: &ChunkEntry) -> Result<Vec<u8>> {
        if let Some(kept) = self.spill.as_ref().and_then(|s| s.get(e)) {
            return Ok(kept);
        }
        let frame = self.fetch(e)?;
        if let Some(s) = &self.spill {
            s.put(e, &frame);
        }
        Ok(frame)
    }

    fn failed(&self, e: &ChunkEntry, why: &str) -> PropelError {
        let at = format!("chunk {} ({} bytes {}+{})", e.idx, self.key, e.off, e.len);
        fetch_failed(format!("{at}: {why}"), Some(e.idx))
    }

    /// The frame of `e` from the store, verified, within the policy and what is left of the stall
    /// budget.
    fn fetch(&self, e: &ChunkEntry) -> Result<Vec<u8>> {
        let (p, tm) = (&self.policy, &self.telemetry);
        let load = self.stalls.load();
        let mut attempts = 0;
        let mut corrupt = 0;
        let result = loop {
            if self.stalls.spent() >= p.stall_budget {
                break Err(format!(
                    "the instance's {} ms stall budget is spent",
                    p.stall_budget.as_millis()
                ));
            }
            attempts += 1;
            tm.request();
            let why = match self.get.get_range(&self.key, e.off, e.len) {
                Ok(b) if b.len() as u64 == e.len && Sha256Hex::of(&b) == e.sha256 => {
                    tm.read(e.len);
                    break Ok(b);
                }
                Ok(b) => {
                    tm.failure();
                    corrupt += 1;
                    let why = if b.len() as u64 == e.len {
                        format!("sha256 {}, the index says {}", Sha256Hex::of(&b), e.sha256)
                    } else {
                        format!("{} bytes, the index says {}", b.len(), e.len)
                    };
                    if corrupt >= p.corrupt_attempts {
                        break Err(why);
                    }
                    why
                }
                Err(e) => {
                    tm.failure();
                    if !e.retryable() {
                        break Err(e.to_string());
                    }
                    e.to_string()
                }
            };
            if attempts >= p.attempts {
                break Err(why);
            }
            tm.retry();
            std::thread::sleep(p.backoff(attempts));
        };
        tm.wait(load.since.elapsed());
        result.map_err(|why| self.failed(e, &format!("{why} after {attempts} request(s)")))
    }
}

/// Frames fetched so far, at their `mem.chunks` offsets in a sparse file that is unlinked as
/// soon as it is open (only the handle names it). A frame whose write failed is not kept, and
/// one that reads back short or fails its sha256 is forgotten: either is fetched again, never
/// served unverified.
#[derive(Debug)]
pub struct Spill {
    file: std::fs::File,
    have: Mutex<HashSet<u64>>,
}

impl Spill {
    /// A spill file in `dir` (created, then removed with the file still open).
    pub fn create(dir: &std::path::Path) -> Result<Spill> {
        std::fs::create_dir_all(dir).map_err(|e| PropelError::io("create", dir, e))?;
        let _dir = crate::fsx::RemoveOnDrop::new(dir);
        let path = dir.join("mem.chunks.spill");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| PropelError::io("create", &path, e))?;
        Ok(Spill {
            file,
            have: Mutex::default(),
        })
    }

    fn have(&self) -> MutexGuard<'_, HashSet<u64>> {
        self.have.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The frame of `e`, when kept and still what the index says.
    fn get(&self, e: &ChunkEntry) -> Option<Vec<u8>> {
        if !self.have().contains(&e.idx) {
            return None;
        }
        let mut b = vec![0u8; e.len as usize];
        match crate::fsx::read_exact_at(&self.file, &mut b, e.off) {
            Ok(()) if Sha256Hex::of(&b) == e.sha256 => Some(b),
            _ => {
                self.have().remove(&e.idx);
                None
            }
        }
    }

    fn put(&self, e: &ChunkEntry, b: &[u8]) {
        if crate::fsx::write_all_at(&self.file, b, e.off).is_ok() {
            self.have().insert(e.idx);
        }
    }
}

/// A lazy restore's page source for snapshot `m` (its remote tier ready), opened **before** the
/// VM is forked so a store that can't serve it fails the spawn or wake with nothing started:
/// the index is read locally (a pull left it there; re-fetched when missing or corrupt) and
/// checked against `index_sha256`, and `mem.chunks` must answer a HEAD with its recorded size.
/// Every failure is `remote_fetch_failed` (no chunk).
pub fn open(
    store: &crate::store::Store,
    m: &crate::manifest::Manifest,
    os: Arc<dyn ObjectStore>,
    policy: FetchPolicy,
) -> Result<RemoteChunks> {
    let tier = crate::eligibility::remote_ready(m)
        .ok_or_else(|| PropelError::Internal(format!("snapshot {} has no ready remote tier", m.id)))?;
    let failed = |why: String| fetch_failed(format!("snapshot {}: {why}", m.id), None);
    let local = store.snapshot_dir(&m.id).join(crate::store::MEM_INDEX);
    let mem = m.artifacts.mem.bytes;
    let index = match super::pull::read_index(&local, tier, mem) {
        Ok(i) => i,
        Err(why) => {
            crate::logln!("propel-engine serve: {}: {why}; fetching the index again", m.id);
            let key = format!("{}/{}", tier.key_prefix, crate::store::MEM_INDEX);
            let raw = with_retries(&policy, || os.get(&key)).map_err(|e| failed(e.to_string()))?;
            crate::fsx::write_atomic(&local, &raw, 0o644)?;
            super::pull::read_index(&local, tier, mem).map_err(failed)?
        }
    };
    let key = format!("{}/{}", tier.key_prefix, crate::store::MEM_CHUNKS);
    match with_retries(&policy, || os.head(&key)) {
        Ok(Some(n)) if n == tier.bytes => {}
        Ok(Some(n)) => {
            return Err(failed(format!(
                "{key} has {n} bytes; the manifest says {}",
                tier.bytes
            )));
        }
        Ok(None) => return Err(failed(format!("{key}: no such object"))),
        Err(e) => return Err(failed(e.to_string())),
    }
    let get: Arc<dyn RangeGet> = os;
    let src = RemoteChunks::new(index, key, get, policy)?;
    Ok(
        match Spill::create(&store.snapshot_staging(&crate::store::op_id())) {
            Ok(spill) => src.with_spill(spill),
            Err(e) => {
                crate::logln!(
                    "propel-engine serve: {}: no spill file ({e}): a re-read chunk is fetched again",
                    m.id
                );
                src
            }
        },
    )
}

/// `f` up to the policy's attempts, backing off between retryable failures.
fn with_retries<T>(
    p: &FetchPolicy,
    mut f: impl FnMut() -> std::result::Result<T, StoreError>,
) -> std::result::Result<T, StoreError> {
    let mut n = 0;
    loop {
        n += 1;
        match f() {
            Err(e) if e.retryable() && n < p.attempts => std::thread::sleep(p.backoff(n)),
            r => return r,
        }
    }
}

impl PageSource for RemoteChunks {
    fn len(&self) -> u64 {
        self.index.total_bytes
    }

    fn read_at(&self, off: u64, dst: &mut [u8]) -> Result<()> {
        crate::pagesource::check_range(self, off, dst.len())?;
        read_chunked(&self.index, &self.cache, off, dst, |idx, out| self.load(idx, out))
    }

    fn block_size(&self) -> u64 {
        self.index.page_bytes
    }

    fn stored(&self, off: u64) -> bool {
        self.index.position(off / self.index.page_bytes).is_some()
    }

    fn helpers(&self) -> usize {
        let halvings = self.stalls.spent().as_millis() / HALVED_AFTER.as_millis();
        HELPERS >> halvings.min(31)
    }

    fn chunk_stats(&self, login: Option<Instant>) -> Option<(ChunkTier, ChunkStats)> {
        Some((ChunkTier::Remote, self.telemetry.stats(login)))
    }
}

#[cfg(test)]
mod tests;
