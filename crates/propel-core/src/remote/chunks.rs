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
//! `remote_fetch_failed` naming the chunk. If the guest waits for it, be it since its load began or since
//! some time later, the UFFD handler stops: the supervisor kills the VM (`crashed`, or `stopped` for a
//! volume, whose next wake cold-boots). A chunk that was loaded ahead and that nobody waits for is left for
//! when the guest asks, and then gets its requests anew. Before each request the handler is asked whether
//! the chunk is still wanted ([`PageSource::read_while`]): one that is loaded ahead isn't once fewer
//! helpers are, and none is once the VM ends. So that waits for the requests under way, 2 s at most.
//!
//! **What counts is the guest's wait** ([`Pace`]): it stalls once it has waited for a chunk that is being
//! loaded for longer than its distance explains, until that is there, retries and backoffs included. Of loads
//! that stall together only the time counts, once: ten that hang for a second are one second. Chunks loaded
//! ahead that it doesn't wait for never count, however long they take.
//!
//! What distance explains is [`FAR`] times the store's quickest answer, but at least [`STALL`] (100 ms), all
//! there is for a store near by, and at most [`FAR_MAX`]. That answer is the least time any GET's took to
//! begin, so it only ever falls: a full link or a store that gets slower delays answers, but doesn't raise
//! it. (Not a HEAD's: some stores answer that from an index, far sooner than they begin to read an object.)
//! Until the first GET is answered nothing is known of the store, and it is taken to be near.
//!
//! The stalls are put down to one of two causes, never to both:
//!
//! - **Too much at once.** A load is a wait for the network, so [`HELPERS`] threads load ahead
//!   ([`PageSource::helpers`]), and as many faults and one more are answered at the same time. Where that is
//!   more than the link carries (a slow one, or many servers waking at the same time) each load takes that
//!   much longer, those the guest waits for too, and it would end a server that is served well one chunk at a
//!   time. So for each [`HALVED_AFTER`] that it stalls while other chunks are being loaded too, whoever for,
//!   only half as many go on, down to one fault at a time and nothing ahead.
//! - **A degraded store**, which is all other stalls. They are taken from the instance's stall budget
//!   (`stall_budget`, 10 s in all). A healthy store's loads spend none of it, near or far, however many a
//!   wake needs, if the link carries them. Below about 50 Mbit/s it doesn't: a chunk that has the link to
//!   itself takes longer than a near store's distance explains.
//!
//! Beside other loads it is the store, too, if the chunk is late by itself: one that began later was there in
//! time, and no other is late. Then a request hangs, and the helpers go on. It takes both signs, as on a full
//! link a small chunk is in time, too. Even so a full link looks like that at times, which took a wake 0.1 to
//! 0.8 s of the budget in a simulation, 1.7 s at most. A store so far away that its limit is [`FAR_MAX`] is
//! the exception: from there a large chunk on a new connection takes about as long as a request may, and its
//! next request finds a kept one only if there are fewer helpers.
//!
//! So a guest stalls for 10 s in all through its store, and for up to 2.5 s more, and the end of the requests
//! under way, until it has the link to itself.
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
//! held during a request, a file access or a decompression. A fault takes a kept connection or opens one,
//! and one helper loads nothing else ([`crate::uffd::ahead`]), so it never waits behind chunks that are
//! loaded ahead, except for its own.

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
/// Half of them stop each time the guest has stalled for this long while more than one chunk was loaded.
const HALVED_AFTER: Duration = Duration::from_millis(500);
/// How many times as long as its quickest answer took to begin a load may take on a new connection, which is
/// what one gets after a while without any: about seven round trips for TCP, TLS, the request and the
/// answer's slow start, nine for the largest chunks.
const FAR: u32 = 8;
/// No longer wait than this is put down to distance: less than a request may take, so one that hangs counts.
const FAR_MAX: Duration = Duration::from_millis(1500);
/// Decompressors kept for the next loads: what a guest that runs asks for now and then needs. A wake's
/// others, one per load at once, are made in no time next to a request, and their memory is given back.
const SPARE: usize = 2;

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
    /// The instance's stalls in all: the time during which its guest had waited for a chunk for longer than
    /// the store's distance explains (see the module doc), retries and backoffs included.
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

/// How an instance's loads go: what its guest waits for, how long that stalled and why (see the module
/// doc), and so how many threads may load ahead.
#[derive(Debug, Default)]
struct Pace(Mutex<Paced>);

#[derive(Debug, Default)]
struct Paced {
    under_way: Vec<UnderWay>,
    /// How many have begun.
    begun: u64,
    /// The least time any answer took to begin, so far: it only ever falls.
    quickest: Option<Duration>,
    /// Of all loads that took no longer than distance explains, the one that began last.
    in_time: Option<u64>,
    /// The stalls that are put down to too much at once, which is what the helpers are halved by, and all
    /// others, which are what the budget is for.
    crowded: Duration,
    spent: Duration,
    /// Both are counted up to here.
    until: Option<Instant>,
}

#[derive(Debug)]
struct UnderWay {
    /// Which it is, of all that have begun.
    id: u64,
    chunk: u64,
    began: Instant,
    /// Since when the guest waits for it, if it does.
    awaited: Option<Instant>,
}

/// A load under way, until it is dropped.
struct Load<'a> {
    pace: &'a Pace,
    id: u64,
}

impl Pace {
    /// Counted up to now, as whatever is about to change (who waits, what is under way) decides how the
    /// time from here on counts.
    fn counted(&self) -> MutexGuard<'_, Paced> {
        let mut p = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        p.count(Instant::now());
        p
    }

    /// `ahead`: the guest doesn't wait for `chunk`.
    fn begin(&self, chunk: u64, ahead: bool) -> Load<'_> {
        let mut p = self.counted();
        let id = p.begun;
        p.begun += 1;
        let began = Instant::now();
        let awaited = (!ahead).then_some(began);
        p.under_way.push(UnderWay {
            id,
            chunk,
            began,
            awaited,
        });
        Load { pace: self, id }
    }

    /// The guest waits for `chunk` from now on. One that isn't under way just begins or just ended.
    fn guest_waits(&self, chunk: u64) {
        let mut p = self.counted();
        let now = p.until;
        for l in p.under_way.iter_mut().filter(|l| l.chunk == chunk) {
            l.awaited = l.awaited.or(now);
        }
    }

    /// An answer took `d` to begin.
    fn answered(&self, d: Duration) {
        let mut p = self.counted();
        p.quickest = Some(p.quickest.map_or(d, |q| q.min(d)));
    }

    /// What is taken from the stall budget.
    fn spent(&self) -> Duration {
        self.counted().spent
    }

    fn helpers(&self) -> usize {
        self.counted().helpers()
    }
}

impl Paced {
    fn helpers(&self) -> usize {
        let halvings = self.crowded.as_millis() / HALVED_AFTER.as_millis();
        HELPERS >> halvings.min(31)
    }

    /// How long distance explains.
    fn limit(&self) -> Duration {
        self.quickest
            .map_or(STALL, |q| q.saturating_mul(FAR).clamp(STALL, FAR_MAX))
    }

    /// Whether `l` has taken for longer than that.
    fn late(&self, l: &UnderWay) -> bool {
        self.until
            .is_some_and(|now| now.saturating_duration_since(l.began) > self.limit())
    }

    /// Counts the stalls up to `now`. As whatever changes them counts first, it was all the same since
    /// `until`, and of all the loads the guest waits for the one it has waited for the longest is what counts.
    fn count(&mut self, now: Instant) {
        let until = self.until.replace(now);
        let awaited = |l: &UnderWay| Some((l.awaited?, l.id));
        let Some((since, id)) = self.under_way.iter().filter_map(awaited).min() else {
            return;
        };
        let limit = self.limit();
        let from = until.map_or(since + limit, |u| u.max(since + limit));
        let stalled = now.saturating_duration_since(from);
        let alone = limit < FAR_MAX
            && self.in_time > Some(id)
            && !self.under_way.iter().any(|l| l.id != id && self.late(l));
        // Without helpers there is one at a time, but for those still under way. A store that never answered
        // isn't known to be crowded.
        let crowd = self.quickest.is_some() && self.under_way.len() > 1 && self.helpers() > 0 && !alone;
        *(if crowd { &mut self.crowded } else { &mut self.spent }) += stalled;
    }
}

impl Load<'_> {
    /// Its chunk is there.
    fn came(self) {
        let mut p = self.pace.counted();
        let it = p.under_way.iter().find(|l| l.id == self.id);
        if it.is_some_and(|l| !p.late(l)) {
            p.in_time = p.in_time.max(Some(self.id));
        }
    }
}

impl Drop for Load<'_> {
    fn drop(&mut self) {
        self.pace.counted().under_way.retain(|l| l.id != self.id);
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
    pace: Pace,
    spill: Option<Spill>,
    /// Decompressors no thread uses just now, [`SPARE`] at most.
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
            pace: Pace::default(),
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

    /// Fills `out` with page `idx`, all of it. `false`: it isn't `wanted` any more.
    fn load(&self, idx: u64, out: &mut [u8], ahead: bool, wanted: &dyn Fn() -> bool) -> Result<bool> {
        let Some(e) = self.index.frame(idx) else {
            out.fill(0);
            return Ok(true);
        };
        let Some(frame) = self.frame(e, ahead, wanted)? else {
            return Ok(false);
        };
        let decoders = || self.zstd.lock().unwrap_or_else(PoisonError::into_inner);
        let spare = decoders().pop();
        let mut zstd = spare
            .map_or_else(Decompressor::new, Ok)
            .map_err(PropelError::internal)?;
        let why = match zstd.decompress_to_buffer(&frame, out) {
            Ok(n) if n == out.len() => {
                let mut spare = decoders();
                if spare.len() < SPARE {
                    spare.push(zstd);
                }
                return Ok(true);
            }
            Ok(n) => format!("decompressed to {n} bytes, expected {}", out.len()),
            Err(e) => format!("zstd: {e}"),
        };
        Err(self.failed(e, &why))
    }

    /// The frame of `e`, verified: the spill's, or else the store's, which is kept there.
    fn frame(&self, e: &ChunkEntry, ahead: bool, wanted: &dyn Fn() -> bool) -> Result<Option<Vec<u8>>> {
        if let Some(kept) = self.spill.as_ref().and_then(|s| s.get(e)) {
            return Ok(Some(kept));
        }
        let frame = self.fetch(e, ahead, wanted)?;
        if let (Some(s), Some(b)) = (&self.spill, &frame) {
            s.put(e, b);
        }
        Ok(frame)
    }

    fn failed(&self, e: &ChunkEntry, why: &str) -> PropelError {
        let at = format!("chunk {} ({} bytes {}+{})", e.idx, self.key, e.off, e.len);
        fetch_failed(format!("{at}: {why}"), Some(e.idx))
    }

    /// The frame of `e` from the store, verified, within the policy and what is left of the stall
    /// budget, for as long as it is `wanted`.
    fn fetch(&self, e: &ChunkEntry, ahead: bool, wanted: &dyn Fn() -> bool) -> Result<Option<Vec<u8>>> {
        let (p, tm) = (&self.policy, &self.telemetry);
        let began = Instant::now();
        let load = self.pace.begin(e.idx, ahead);
        let mut attempts = 0;
        let mut corrupt = 0;
        let result = loop {
            if !wanted() {
                return Ok(None);
            }
            if self.pace.spent() >= p.stall_budget {
                break Err(format!(
                    "the instance's {} ms stall budget is spent",
                    p.stall_budget.as_millis()
                ));
            }
            if attempts > 0 {
                tm.retry();
            }
            attempts += 1;
            tm.request();
            let got = self.get.get_range_timed(&self.key, e.off, e.len);
            if let Ok((_, begun)) = &got {
                self.pace.answered(*begun);
            }
            let why = match got {
                Ok((b, _)) if b.len() as u64 == e.len && Sha256Hex::of(&b) == e.sha256 => {
                    tm.read(e.len);
                    load.came();
                    break Ok(Some(b));
                }
                Ok((b, _)) => {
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
            std::thread::sleep(p.backoff(attempts));
        };
        tm.wait(began.elapsed());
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
pub(super) fn with_retries<T>(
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
        self.read_while(off, dst, false, &|| true).map(drop)
    }

    fn read_while(&self, off: u64, dst: &mut [u8], ahead: bool, wanted: &dyn Fn() -> bool) -> Result<bool> {
        crate::pagesource::check_range(self, off, dst.len())?;
        read_chunked(&self.index, &self.cache, off, dst, |idx, out| {
            self.load(idx, out, ahead, wanted)
        })
    }

    fn guest_waits(&self, off: u64) {
        self.pace.guest_waits(off / self.index.page_bytes);
    }

    fn block_size(&self) -> u64 {
        self.index.page_bytes
    }

    fn stored(&self, off: u64) -> bool {
        self.index.position(off / self.index.page_bytes).is_some()
    }

    fn helpers(&self) -> usize {
        self.pace.helpers()
    }

    fn over_network(&self) -> bool {
        true
    }

    fn chunk_stats(&self, login: Option<Instant>) -> Option<(ChunkTier, ChunkStats)> {
        Some((ChunkTier::Remote, self.telemetry.stats(login)))
    }
}

#[cfg(test)]
mod tests;
