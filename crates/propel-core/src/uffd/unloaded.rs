//! What a dumped guest never had of its memory ([`Unloaded`]).
//!
//! A dump reads the guest's whole memory, also what it never asked for since its restore. All of that would
//! be loaded for it: hundreds of MiB, just when a host that is short of memory saves a server to get some
//! back, and promised to nobody. But the VM ends with its dump, and those blocks are in the snapshot it was
//! restored from as they always were. So the dump is given the kernel's zero page for them, which takes
//! nothing ([`super::linux::UffdServer::dumping`]), and once the VM and its memory are gone they are copied
//! from there into the file.
//!
//! From then on what the server had is in that file alone, and a dump that lacks a block is worth nothing. So a
//! store that is slow or gone for a moment must not end it: nobody waits for one block more than for another,
//! and none of it is taken from the instance's stall budget ([`crate::remote::chunks`]). Fewer threads go on
//! once a load fails, and the last one asks again until nothing came for [`PATIENCE`].

use super::HUGE;
use crate::boot::stop_requested;
use crate::pagesource::PageSource;
use crate::{PropelError, Result};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

/// So many threads load from a store at most. A request may take 2 s, and this is what a link of 25 Mbit/s
/// carries in that time. More are hardly faster on a quick one: 3.8 s with 17, and 4.2 s with these, for
/// 440 MB at 1 Gbit/s.
const FROM_A_STORE: usize = 4;
/// How long a store that fails is asked again, since it last gave something.
const PATIENCE: Duration = Duration::from_secs(60);
/// How long it is left alone before each time.
const PAUSE: Duration = Duration::from_secs(1);
/// How often the caller's flags are looked at meanwhile.
const LOOK: Duration = Duration::from_millis(20);

/// The blocks of a guest's memory that its dump has as zeros, and where their contents are.
#[derive(Debug)]
pub struct Unloaded {
    source: Arc<dyn PageSource>,
    /// Offsets and lengths in the memory's file.
    blocks: Vec<(u64, u64)>,
}

impl Unloaded {
    pub fn new(source: Arc<dyn PageSource>, blocks: Vec<(u64, u64)>) -> Unloaded {
        Unloaded { source, blocks }
    }

    pub fn bytes(&self) -> u64 {
        self.blocks.iter().map(|b| b.1).sum()
    }

    /// The blocks, joined where they touch and cut at every 2 MiB: a chunked source's pages.
    fn pieces(&self) -> Vec<(u64, usize)> {
        let mut blocks = self.blocks.clone();
        blocks.sort_unstable();
        let mut joined: Vec<(u64, u64)> = Vec::new();
        for (off, len) in blocks {
            match joined.last_mut() {
                Some((o, l)) if *o + *l == off => *l += len,
                _ => joined.push((off, len)),
            }
        }
        let mut pieces = Vec::new();
        for (mut off, len) in joined {
            let end = off + len;
            while off < end {
                let next = ((off / HUGE + 1) * HUGE).min(end);
                pieces.push((off, (next - off) as usize));
                off = next;
            }
        }
        pieces
    }

    /// Copies them into the dump at `mem`, which has zeros there. A kill or the daemon's stop
    /// ([`stop_requested`], this thread's) ends that as it does the dump itself: if it is `on_disk`, where all
    /// of it takes long. Else it is finished, but a store that fails then isn't asked again.
    pub fn copy_into(&self, mem: &Path, on_disk: bool) -> Result<()> {
        self.copy(mem, on_disk, PATIENCE, PAUSE)
    }

    fn copy(&self, mem: &Path, on_disk: bool, patience: Duration, pause: Duration) -> Result<()> {
        let mut pieces = self.pieces();
        // The next one is the last of them.
        pieces.reverse();
        if pieces.is_empty() {
            return Ok(());
        }
        let file = File::options()
            .write(true)
            .open(mem)
            .map_err(|e| PropelError::io("open", mem, e))?;
        let from_a_store = self.source.over_network();
        let most = if from_a_store { FROM_A_STORE } else { usize::MAX };
        let threads = (self.source.helpers() + 1).min(most).min(pieces.len());
        let copy = Copy {
            source: &*self.source,
            to: (&file, mem),
            patience: if from_a_store { patience } else { Duration::ZERO },
            pause,
            left: Mutex::new(Left {
                pieces,
                threads,
                came: Instant::now(),
                failed: None,
            }),
            over: AtomicBool::new(false),
            in_a_hurry: AtomicBool::new(false),
        };
        std::thread::scope(|s| {
            let (at_work, ended) = mpsc::channel::<()>();
            for _ in 0..threads {
                let (copy, at_work) = (&copy, at_work.clone());
                s.spawn(move || {
                    let _at_work = at_work;
                    copy.run();
                });
            }
            drop(at_work);
            // The flags are this thread's, so the others can't look at them.
            while ended.recv_timeout(LOOK) == Err(mpsc::RecvTimeoutError::Timeout) {
                if stop_requested() {
                    copy.in_a_hurry.store(true, Ordering::Relaxed);
                    copy.over.fetch_or(on_disk, Ordering::Relaxed);
                }
            }
        });
        let left = copy.left.into_inner().unwrap_or_else(PoisonError::into_inner);
        match left.failed {
            Some(e) => Err(e),
            None if left.pieces.is_empty() => Ok(()),
            None => Err(crate::boot::stopped("during the dump")),
        }
    }
}

/// A copy of [`Unloaded`] under way.
struct Copy<'a> {
    source: &'a dyn PageSource,
    to: (&'a File, &'a Path),
    /// How long the source is asked again since it last gave something, and the pause before each time.
    patience: Duration,
    pause: Duration,
    left: Mutex<Left>,
    /// Nobody wants it any more, or it failed.
    over: AtomicBool,
    /// It is finished if that takes no waiting.
    in_a_hurry: AtomicBool,
}

struct Left {
    pieces: Vec<(u64, usize)>,
    /// How many threads are at work: each that isn't will find no piece any more.
    threads: usize,
    /// When a piece last came.
    came: Instant,
    failed: Option<PropelError>,
}

impl Copy<'_> {
    fn left(&self) -> MutexGuard<'_, Left> {
        self.left.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wanted(&self) -> bool {
        !self.over.load(Ordering::Relaxed)
    }

    /// One thread's work.
    fn run(&self) {
        let mut buf = Vec::new();
        loop {
            let mut left = self.left();
            let next = if self.wanted() { left.pieces.pop() } else { None };
            let Some(piece) = next else {
                left.threads -= 1;
                return;
            };
            drop(left);
            match self.piece(piece, &mut buf) {
                Ok(true) => self.left().came = Instant::now(),
                Ok(false) => self.left().pieces.push(piece),
                Err(e) => {
                    if !self.goes_on_after(e, piece) {
                        return;
                    }
                }
            }
        }
    }

    /// Whether this thread goes on, now that `piece` failed with `e`. Another one takes it then, if there is
    /// one: too much at once may be why it failed. The last thread waits a little.
    fn goes_on_after(&self, e: PropelError, piece: (u64, usize)) -> bool {
        let mut left = self.left();
        left.pieces.push(piece);
        let may_come = matches!(e, PropelError::RemoteFetchFailed { .. })
            && !self.in_a_hurry.load(Ordering::Relaxed)
            && left.came.elapsed() < self.patience;
        if !may_come {
            left.threads -= 1;
            // The others give up because of the first.
            left.failed.get_or_insert(e);
            self.over.store(true, Ordering::Relaxed);
            return false;
        }
        if left.threads > 1 {
            left.threads -= 1;
            return false;
        }
        drop(left);
        crate::logln!("uffd: a dump lacks a page that the guest never had, which is asked for again: {e}");
        std::thread::sleep(self.pause);
        true
    }

    /// `false`: it isn't wanted any more.
    fn piece(&self, (off, len): (u64, usize), buf: &mut Vec<u8>) -> Result<bool> {
        let data = match self.source.mapped(off, len) {
            Some(d) => d,
            None => {
                buf.resize(len.max(buf.len()), 0);
                let wanted = || self.wanted();
                if !self.source.read_while(off, &mut buf[..len], true, &wanted)? {
                    return Ok(false);
                }
                &buf[..len]
            }
        };
        let (file, path) = self.to;
        if !crate::chunks::is_zero(data) {
            file.write_all_at(data, off)
                .map_err(|e| PropelError::io("write", path, e))?;
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boot::with_cancel;
    use crate::pagesource::ChunkSource;
    use crate::remote::chunks::{FetchPolicy, RemoteChunks};
    use crate::remote::mem::MemStore;
    use crate::remote::{RangeGet, StoreError};
    use std::io::Write;
    use std::sync::atomic::AtomicUsize;

    const CHUNK: usize = 2 << 20;

    /// An image of 3½ chunks, the second all zero, and its chunked source.
    fn image() -> (Vec<u8>, Arc<dyn PageSource>) {
        let img: Vec<u8> = (0..3 * CHUNK + CHUNK / 2)
            .map(|i| if i / CHUNK == 1 { 0 } else { (i % 251) as u8 + 1 })
            .collect();
        let mut out = Vec::new();
        let index = crate::chunks::write_chunks(&img[..], CHUNK as u64, &mut out).unwrap();
        (img, Arc::new(ChunkSource::new(index, out).unwrap()))
    }

    #[test]
    fn what_the_guest_never_had_is_copied_into_its_dump() {
        let (img, source) = image();
        let block = 64 << 10;
        // The first chunk's second half, in two blocks, the second chunk, and the rest from the third on.
        let lent = [
            (CHUNK - block, block),
            (CHUNK / 2, CHUNK / 2 - block),
            (CHUNK, CHUNK),
            (2 * CHUNK, CHUNK),
            (3 * CHUNK, CHUNK / 2),
        ];
        let blocks = lent.map(|(o, l)| (o as u64, l as u64)).to_vec();
        let u = Unloaded::new(source, blocks);
        assert_eq!(u.bytes(), 3 * CHUNK as u64);
        let cut: Vec<_> = u.pieces().iter().map(|p| (p.0 as usize, p.1)).collect();
        let whole = [
            (CHUNK / 2, CHUNK / 2),
            (CHUNK, CHUNK),
            (2 * CHUNK, CHUNK),
            (3 * CHUNK, CHUNK / 2),
        ];
        assert_eq!(cut, whole);

        // What the guest had, it changed.
        let mut dump = vec![0; img.len()];
        dump[..CHUNK / 2].fill(0xAB);
        let mut f = tempfile::NamedTempFile::new().unwrap();
        f.write_all(&dump).unwrap();
        u.copy_into(f.path(), false).unwrap();
        dump[CHUNK / 2..].copy_from_slice(&img[CHUNK / 2..]);
        assert!(std::fs::read(f.path()).unwrap() == dump);
    }

    #[test]
    fn a_dump_without_them_is_no_dump() {
        let (_, source) = image();
        let f = tempfile::NamedTempFile::new().unwrap();
        let of = |off, len| Unloaded::new(source.clone(), vec![(off, len)]);
        of(0, 0).copy_into(Path::new("/nonexistent"), false).unwrap();
        // Beyond the image: what the source says.
        let e = of(8 * HUGE, HUGE).copy_into(f.path(), false).unwrap_err();
        assert!(e.to_string().contains("beyond"), "{e}");
        let e = of(0, HUGE)
            .copy_into(Path::new("/nonexistent"), false)
            .unwrap_err();
        assert!(e.to_string().contains("nonexistent"), "{e}");
    }

    const PIECES: usize = 12;

    /// A server of which nothing was loaded, its snapshot in the store behind `get`, and an empty dump.
    struct Remote {
        img: Vec<u8>,
        u: Unloaded,
        dump: tempfile::NamedTempFile,
    }

    impl Remote {
        fn new(policy: FetchPolicy, get: impl FnOnce(Vec<u8>) -> Arc<dyn RangeGet>) -> Remote {
            let img: Vec<u8> = (0..PIECES * CHUNK).map(|i| (i / CHUNK) as u8 + 1).collect();
            let mut out = Vec::new();
            let index = crate::chunks::write_chunks(&img[..], CHUNK as u64, &mut out).unwrap();
            let source = RemoteChunks::new(index, "mem.chunks".into(), get(out), policy).unwrap();
            let dump = tempfile::NamedTempFile::new().unwrap();
            dump.as_file().set_len(img.len() as u64).unwrap();
            Remote {
                u: Unloaded::new(Arc::new(source), vec![(0, img.len() as u64)]),
                img,
                dump,
            }
        }

        /// One whose store is `m`.
        fn of(m: &Arc<MemStore>) -> Remote {
            let policy = FetchPolicy {
                backoff_min: Duration::ZERO,
                backoff_max: Duration::ZERO,
                ..FetchPolicy::default()
            };
            Remote::new(policy, |chunks| {
                m.insert("mem.chunks", &chunks, jiff::Timestamp::now());
                m.clone()
            })
        }

        fn copy(&self, on_disk: bool, patience: Duration) -> Result<()> {
            let pause = Duration::from_millis(5);
            self.u.copy(self.dump.path(), on_disk, patience, pause)
        }

        fn is_whole(&self) -> bool {
            std::fs::read(self.dump.path()).unwrap() == self.img
        }
    }

    /// A store behind a link that all requests share.
    #[derive(Debug)]
    struct SlowLink {
        chunks: Vec<u8>,
        /// What a request takes that has the link to itself, and what one may take.
        alone: Duration,
        timeout: Duration,
        /// How many requests there are now, how many there were at once at most, and how many took too long.
        now: AtomicUsize,
        most: AtomicUsize,
        late: AtomicUsize,
    }

    impl RangeGet for SlowLink {
        fn get_range(&self, key: &str, off: u64, len: u64) -> std::result::Result<Vec<u8>, StoreError> {
            let n = self.now.fetch_add(1, Ordering::SeqCst) + 1;
            self.most.fetch_max(n, Ordering::SeqCst);
            let began = Instant::now();
            let (mut until, mut carried) = (began, 0.0);
            while carried < 1.0 && until - began < self.timeout {
                std::thread::sleep(Duration::from_millis(2));
                let took = until.elapsed();
                until += took;
                let shared = self.now.load(Ordering::SeqCst) as f64;
                carried += took.as_secs_f64() / self.alone.as_secs_f64() / shared;
            }
            self.now.fetch_sub(1, Ordering::SeqCst);
            if carried < 1.0 {
                self.late.fetch_add(1, Ordering::SeqCst);
                return Err(StoreError::Transport {
                    key: key.into(),
                    message: "timed out".into(),
                });
            }
            Ok(self.chunks[off as usize..][..len as usize].to_vec())
        }
    }

    #[test]
    fn a_slow_link_takes_longer_and_no_more() {
        // Each piece alone takes longer than a store near by may take for one that a guest waits for, and of
        // that the instance has next to nothing left. Four at once take longer than a request may.
        let policy = FetchPolicy {
            timeout: Duration::from_millis(400),
            stall_budget: Duration::from_millis(1),
            attempts: 2,
            backoff_min: Duration::ZERO,
            backoff_max: Duration::ZERO,
            ..FetchPolicy::default()
        };
        let mut link = None;
        let r = Remote::new(policy, |chunks| {
            let it = Arc::new(SlowLink {
                chunks,
                alone: Duration::from_millis(150),
                timeout: policy.timeout,
                now: AtomicUsize::new(0),
                most: AtomicUsize::new(0),
                late: AtomicUsize::new(0),
            });
            link = Some(it.clone());
            it
        });
        r.copy(false, PATIENCE).unwrap();
        assert!(r.is_whole());
        let link = link.unwrap();
        assert_eq!(link.most.load(Ordering::SeqCst), FROM_A_STORE);
        assert!(
            link.late.load(Ordering::SeqCst) > 0,
            "it is too slow for that many"
        );
    }

    #[test]
    fn a_store_that_is_gone_for_a_moment_is_asked_again() {
        let m = Arc::new(MemStore::new());
        let r = Remote::of(&m);
        m.set_outage(true);
        std::thread::scope(|s| {
            s.spawn(|| {
                // All threads found it gone, and the last one more than once (at once, but for a mistake).
                let until = Instant::now() + Duration::from_secs(20);
                while m.log().len() < 10 * FROM_A_STORE && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(1));
                }
                m.set_outage(false);
            });
            r.copy(true, PATIENCE).unwrap();
        });
        assert!(r.is_whole());

        // One that stays away ends it, and says what is missing.
        let m = Arc::new(MemStore::new());
        let r = Remote::of(&m);
        m.set_outage(true);
        let (patience, began) = (Duration::from_millis(50), Instant::now());
        let e = r.copy(false, patience).unwrap_err();
        assert!(matches!(e, PropelError::RemoteFetchFailed { .. }), "{e:?}");
        assert!(began.elapsed() >= patience, "it gave up early");
        // The file isn't what is asked for again.
        let e = Unloaded::new(r.u.source.clone(), vec![(0, HUGE)])
            .copy(Path::new("/nonexistent"), false, PATIENCE, PAUSE)
            .unwrap_err();
        assert!(e.to_string().contains("nonexistent"), "{e}");
    }

    #[test]
    fn a_kill_ends_the_copy_where_it_ends_the_dump() {
        let m = Arc::new(MemStore::new());
        let r = Remote::of(&m);
        // The instance's flag, and within it that of its hibernate, which nobody called off.
        let killed = Arc::new(AtomicBool::new(false));
        let copy = |on_disk| {
            with_cancel(killed.clone(), || {
                with_cancel(Arc::default(), || r.copy(on_disk, PATIENCE))
            })
        };
        // On its way to a disk, which takes long.
        m.set_delay(Duration::from_millis(200));
        std::thread::scope(|s| {
            s.spawn(|| {
                while m.log().is_empty() {
                    std::thread::sleep(Duration::from_millis(1));
                }
                killed.store(true, Ordering::SeqCst);
            });
            let e = copy(true).unwrap_err();
            assert!(e.to_string().contains("during the dump"), "{e}");
        });
        assert!(
            m.log().len() < PIECES,
            "not all of it was asked for: {}",
            m.log().len()
        );
        // In memory it is finished, unless it would have to wait for the store.
        m.set_delay(Duration::ZERO);
        copy(false).unwrap();
        assert!(r.is_whole());
        m.set_outage(true);
        let began = Instant::now();
        let e = copy(false).unwrap_err();
        assert!(matches!(e, PropelError::RemoteFetchFailed { .. }), "{e:?}");
        assert!(began.elapsed() < PATIENCE / 2, "{:?}", began.elapsed());
    }
}
