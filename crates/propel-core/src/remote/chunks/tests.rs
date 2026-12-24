use super::*;
use crate::remote::mem::MemStore;
use crate::remote::testkit::{self, PAGE};
use propel_proto::ErrorCode;
use std::sync::Condvar;

const KEY: &str = "pre/snapshots/sha256-ab/snp_x/mem.chunks";

/// The policy, without the waits.
fn quick() -> FetchPolicy {
    FetchPolicy {
        backoff_min: Duration::ZERO,
        backoff_max: Duration::ZERO,
        ..FetchPolicy::default()
    }
}

fn remote(policy: FetchPolicy) -> (Arc<MemStore>, RemoteChunks) {
    let (index, chunks) = testkit::chunks();
    let m = Arc::new(MemStore::new());
    m.insert(KEY, &chunks, jiff::Timestamp::now());
    let get: Arc<dyn RangeGet> = m.clone();
    (m, RemoteChunks::new(index, KEY.into(), get, policy).unwrap())
}

fn read_all(src: &RemoteChunks) -> Result<Vec<u8>> {
    let mut out = vec![0u8; src.len() as usize];
    // Reads that straddle the fixture's 4 KiB pages.
    for (i, c) in out.chunks_mut(3000).enumerate() {
        src.read_at(i as u64 * 3000, c)?;
    }
    Ok(out)
}

fn ranges(m: &MemStore) -> Vec<(u64, u64)> {
    m.log().iter().filter_map(|l| l.range).collect()
}

#[test]
fn the_default_policy_is_the_specs() {
    let p = FetchPolicy::default();
    assert_eq!((p.attempts, p.corrupt_attempts), (3, 2));
    assert_eq!(p.timeout, Duration::from_secs(2));
    assert_eq!(p.stall_budget, Duration::from_secs(10));
    let b: Vec<u128> = (1..=6).map(|n| p.backoff(n).as_millis()).collect();
    assert_eq!(b, [50, 100, 200, 400, 400, 400], "50 → 400 ms, doubling");
    assert_eq!(p.backoff(0).as_millis(), 50);
    assert_eq!(p.backoff(u32::MAX).as_millis(), 400);
}

#[test]
fn pages_in_the_image_byte_for_byte_one_range_per_stored_page() {
    let (m, src) = remote(quick());
    assert_eq!(src.len(), testkit::image().len() as u64);
    assert_eq!(src.key(), KEY);
    assert_eq!(read_all(&src).unwrap(), testkit::image());
    let (index, _) = testkit::chunks();
    let want: Vec<(u64, u64)> = index.pages.iter().map(|e| (e.off, e.len)).collect();
    assert_eq!(ranges(&m), want, "each stored page once; zero pages cost nothing");
    let (tier, st) = src.chunk_stats(None).unwrap();
    assert_eq!(tier, ChunkTier::Remote);
    assert_eq!(st.requests, 3);
    assert_eq!(st.bytes_total, index.stored_bytes());
    assert_eq!((st.retries, st.chunk_failures), (0, 0));
    assert!(st.fault_wait_ms_p50.is_some() && st.fault_wait_ms_p99.is_some());
    assert_eq!(st.bytes_before_login, None, "no login yet, no cut");
    // Read again: served from the page cache.
    m.clear_log();
    let mut b = vec![0; 10];
    src.read_at(2 * PAGE + 10, &mut b).unwrap();
    assert!(m.log().is_empty());
}

#[test]
fn bytes_before_login_are_cut_at_the_first_join() {
    let (_m, src) = remote(quick());
    let mut b = vec![0; 8];
    src.read_at(0, &mut b).unwrap();
    let login = Instant::now();
    std::thread::sleep(Duration::from_millis(2));
    src.read_at(2 * PAGE, &mut b).unwrap();
    let (_, st) = src.chunk_stats(Some(login)).unwrap();
    let (index, _) = testkit::chunks();
    assert_eq!(st.bytes_before_login, Some(index.pages[0].len));
    assert_eq!(st.bytes_total, index.pages[0].len + index.pages[1].len);
}

#[test]
fn a_transient_failure_is_retried() {
    let (m, src) = remote(quick());
    m.fail_next(2);
    let mut b = vec![0; 16];
    src.read_at(0, &mut b).unwrap();
    assert_eq!(b, testkit::image()[..16]);
    let (_, st) = src.chunk_stats(None).unwrap();
    assert_eq!((st.requests, st.retries, st.chunk_failures), (3, 2, 2));
}

#[test]
fn a_store_that_keeps_failing_fails_the_chunk_after_three_requests() {
    let (m, src) = remote(quick());
    m.set_outage(true);
    let e = src.read_at(2 * PAGE, &mut [0; 4]).unwrap_err();
    assert_eq!(e.code(), ErrorCode::RemoteFetchFailed);
    assert!(
        matches!(e, PropelError::RemoteFetchFailed { chunk: Some(2), .. }),
        "{e:?}"
    );
    assert!(e.to_string().contains("after 3 request(s)"), "{e}");
    assert!(e.to_string().contains(KEY), "{e}");
    assert_eq!(m.log().len(), 3);
    // Nothing was cached: the store back, the page is served.
    m.set_outage(false);
    src.read_at(2 * PAGE, &mut [0; 4]).unwrap();
}

#[test]
fn a_corrupt_frame_is_retried_once_from_the_origin_then_fails() {
    let (m, src) = remote(quick());
    m.corrupt(KEY);
    let e = src.read_at(0, &mut [0; 4]).unwrap_err();
    assert!(
        matches!(e, PropelError::RemoteFetchFailed { chunk: Some(0), .. }),
        "{e:?}"
    );
    assert!(e.to_string().contains("the index says"), "{e}");
    assert!(e.to_string().contains("after 2 request(s)"), "{e}");
    let (_, st) = src.chunk_stats(None).unwrap();
    assert_eq!((st.requests, st.retries, st.chunk_failures), (2, 1, 2));
    assert_eq!(st.bytes_total, 0, "nothing corrupt counts as read");
}

#[test]
fn a_short_frame_is_corrupt_too() {
    let (m, src) = remote(quick());
    m.tamper(KEY, |b| b.truncate(10));
    let e = src.read_at(0, &mut [0; 4]).unwrap_err();
    assert_eq!(e.code(), ErrorCode::RemoteFetchFailed, "{e}");
}

#[test]
fn a_missing_object_is_not_retried() {
    let (index, _) = testkit::chunks();
    let m = Arc::new(MemStore::new());
    let src = RemoteChunks::new(index, KEY.into(), m.clone(), quick()).unwrap();
    let e = src.read_at(0, &mut [0; 4]).unwrap_err();
    assert!(e.to_string().contains("no such object after 1 request(s)"), "{e}");
    assert_eq!(m.log().len(), 1);
}

#[test]
fn the_stall_budget_ends_an_instance_whose_store_is_too_slow() {
    let (m, src) = remote(FetchPolicy {
        stall_budget: Duration::from_millis(800),
        ..quick()
    });
    // Each load stalls 450 ms past `STALL`. Wide margins: a slow CI runner may overshoot
    // the first delay by up to 350 ms and still let the second load start within budget.
    m.set_delay(STALL + Duration::from_millis(450));
    // Checked before each request: the second starts within budget (and finishes past it).
    src.read_at(0, &mut [0; 4]).unwrap();
    src.read_at(2 * PAGE, &mut [0; 4]).unwrap();
    let e = src.read_at(4 * PAGE, &mut [0; 4]).unwrap_err();
    assert!(e.to_string().contains("stall budget is spent"), "{e}");
    assert!(e.to_string().contains("after 0 request(s)"), "{e}");
    assert!(matches!(e, PropelError::RemoteFetchFailed { chunk: Some(4), .. }));
    let (_, st) = src.chunk_stats(None).unwrap();
    assert_eq!((st.requests, st.stalls_over_100ms), (2, 2));
    // Spent for good: zero pages still read (no request), stored ones don't.
    src.read_at(PAGE, &mut [0; 4]).unwrap();
    assert!(src.read_at(4 * PAGE, &mut [0; 4]).is_err());
}

#[test]
fn loads_under_the_stall_threshold_never_spend_the_budget() {
    // However many a wake needs: only a load's wait beyond `STALL` counts.
    let (m, src) = remote(FetchPolicy {
        stall_budget: Duration::from_millis(1),
        ..quick()
    });
    m.set_delay(Duration::from_millis(5));
    for _ in 0..3 {
        for p in [0, 2, 3, 4] {
            src.read_at(p * PAGE, &mut [0; 4]).unwrap();
        }
    }
    let (_, st) = src.chunk_stats(None).unwrap();
    assert_eq!(st.stalls_over_100ms, 0);
}

#[test]
fn loads_that_stall_together_count_once() {
    let ms = Duration::from_millis;
    let t = Instant::now();
    let mut c = Counted::default();
    assert_eq!(c.count(t), ms(0), "no loads");
    // Two that overlap: the first stalls from 100 ms on, the second from 150 ms on.
    c.loads = vec![t, t + ms(50)];
    assert_eq!(c.count(t + ms(90)), ms(0));
    assert_eq!(c.count(t + ms(300)), ms(200));
    assert_eq!(c.count(t + ms(300)), ms(200), "no time passed");
    // The first ends: the second is stalling already.
    c.loads.remove(0);
    assert_eq!(c.count(t + ms(400)), ms(300));
    // One that begins now has its own `STALL` first.
    c.loads = vec![t + ms(400)];
    assert_eq!(c.count(t + ms(450)), ms(300));
    assert_eq!(c.count(t + ms(520)), ms(320));
}

#[test]
fn a_store_that_is_slow_for_many_loads_at_once_spends_the_budget_once() {
    let (m, src, _) = many_pages();
    // 16 loads stall for 400 ms each: 6.4 s one by one. Together they leave most of 3 s even on a
    // slow CI runner.
    let src = RemoteChunks {
        policy: FetchPolicy {
            stall_budget: Duration::from_secs(3),
            ..quick()
        },
        ..src
    };
    m.set_delay(STALL + Duration::from_millis(400));
    std::thread::scope(|s| {
        for p in 0..16 {
            let src = &src;
            s.spawn(move || src.read_at(p * PAGE, &mut [0; 4]).unwrap());
        }
    });
    assert_eq!(src.chunk_stats(None).unwrap().1.stalls_over_100ms, 16);
    assert!(src.stalls.spent() >= Duration::from_millis(400));
    assert!(src.stalls.counted().loads.is_empty());
    src.read_at(20 * PAGE, &mut [0; 4]).unwrap();
}

#[test]
fn half_the_helpers_stop_for_each_half_second_of_stalls() {
    let (_m, src) = remote(quick());
    let after = |ms| {
        src.stalls.counted().spent = Duration::from_millis(ms);
        src.helpers()
    };
    assert_eq!([0, 499, 500, 1000, 1500, 2000].map(after), [16, 16, 8, 4, 2, 1]);
    assert_eq!([2500, 10_000, 1 << 40].map(after), [0, 0, 0]);
}

#[test]
fn a_frame_that_doesnt_decompress_to_its_page_fails() {
    // A valid zstd frame of the wrong size, its sha256 in the index: verified, then refused.
    let (mut index, _) = testkit::chunks();
    let frame = zstd::bulk::compress(&[1u8; 100], 1).unwrap();
    index.pages.truncate(1);
    index.pages[0].len = frame.len() as u64;
    index.pages[0].sha256 = Sha256Hex::of(&frame);
    let m = Arc::new(MemStore::new());
    m.insert(KEY, &frame, jiff::Timestamp::now());
    let src = RemoteChunks::new(index, KEY.into(), m.clone(), quick()).unwrap();
    let e = src.read_at(0, &mut [0; 4]).unwrap_err();
    assert!(e.to_string().contains("decompressed to"), "{e}");
    // Not zstd at all.
    let (mut index, _) = testkit::chunks();
    index.pages.truncate(1);
    index.pages[0].len = 5;
    index.pages[0].sha256 = Sha256Hex::of(b"hello");
    m.insert(KEY, b"hello", jiff::Timestamp::now());
    let src = RemoteChunks::new(index, KEY.into(), m, quick()).unwrap();
    let e = src.read_at(0, &mut [0; 4]).unwrap_err();
    assert!(e.to_string().contains("zstd"), "{e}");
}

#[test]
fn reads_beyond_the_image_and_invalid_indexes_are_refused() {
    let (_m, src) = remote(quick());
    let e = src.read_at(src.len() - 2, &mut [0; 4]).unwrap_err();
    assert_eq!(e.code(), ErrorCode::RestoreFailed, "{e}");
    assert!(src.read_at(u64::MAX, &mut [0; 4]).is_err());
    let (mut index, _) = testkit::chunks();
    index.page_bytes = 0;
    let e = RemoteChunks::new(index, KEY.into(), Arc::new(MemStore::new()), quick()).unwrap_err();
    assert_eq!(e.code(), ErrorCode::RemoteFetchFailed);
    assert!(format!("{src:?}").contains(KEY));
}

/// A store holding [`testkit::commit`]'s snapshot pushed, the local manifest with its remote
/// tier.
fn pushed() -> (
    tempfile::TempDir,
    crate::store::Store,
    Arc<MemStore>,
    crate::manifest::Manifest,
) {
    let (d, s) = testkit::store();
    testkit::commit(&s);
    let m = Arc::new(MemStore::new());
    let (pm, _) = crate::remote::push::push(
        &s,
        &testkit::cfg(),
        &*m,
        testkit::ID,
        &std::sync::atomic::AtomicBool::new(false),
    )
    .unwrap();
    (d, s, m, pm)
}

#[test]
fn open_checks_the_local_index_and_the_remote_chunks_before_anything_forks() {
    let (_d, s, m, pm) = pushed();
    let src = open(&s, &pm, m.clone(), quick()).unwrap();
    assert_eq!(read_all(&src).unwrap(), testkit::image());
    let heads = m.log().iter().filter(|l| l.method == "HEAD").count();
    assert!(heads >= 1);

    // mem.chunks gone or a different size: refused, no chunk named.
    let key = format!(
        "{}/mem.chunks",
        pm.artifacts.mem.tiers.remote.as_ref().unwrap().key_prefix
    );
    let body = m.object(&key).unwrap();
    m.tamper(&key, |b| b.push(0));
    let e = open(&s, &pm, m.clone(), quick()).unwrap_err();
    assert!(
        matches!(&e, PropelError::RemoteFetchFailed { chunk: None, message } if message.contains("bytes; the manifest says")),
        "{e:?}"
    );
    m.tamper(&key, |b| *b = body.clone());
    m.set_outage(true);
    let e = open(&s, &pm, m.clone(), quick()).unwrap_err();
    assert_eq!(e.code(), ErrorCode::RemoteFetchFailed);
    m.set_outage(false);
    m.delete(&key).unwrap();
    let e = open(&s, &pm, m.clone(), quick()).unwrap_err();
    assert!(e.to_string().contains("no such object"), "{e}");
}

#[test]
fn open_fetches_a_missing_or_corrupt_local_index_again() {
    let (_d, s, m, pm) = pushed();
    let local = s.snapshot_dir(testkit::ID).join(crate::store::MEM_INDEX);
    std::fs::remove_file(&local).unwrap();
    open(&s, &pm, m.clone(), quick()).unwrap();
    assert!(local.exists(), "written back");
    std::fs::write(&local, b"{}").unwrap();
    open(&s, &pm, m.clone(), quick()).unwrap();
    // The remote one corrupt too: refused.
    std::fs::remove_file(&local).unwrap();
    let key = format!(
        "{}/mem.index.json",
        pm.artifacts.mem.tiers.remote.as_ref().unwrap().key_prefix
    );
    m.tamper(&key, |b| b[0] ^= 1);
    let e = open(&s, &pm, m.clone(), quick()).unwrap_err();
    assert!(e.to_string().contains("pins"), "{e}");
    m.delete(&key).unwrap();
    assert_eq!(
        open(&s, &pm, m, quick()).unwrap_err().code(),
        ErrorCode::RemoteFetchFailed
    );
}

#[test]
fn open_needs_a_ready_remote_tier() {
    let (_d, s) = testkit::store();
    let m = testkit::commit(&s);
    let e = open(&s, &m, Arc::new(MemStore::new()), quick()).unwrap_err();
    assert_eq!(e.code(), ErrorCode::Internal);
}

#[test]
fn with_retries_retries_only_what_may_succeed() {
    let p = quick();
    let mut n = 0;
    let r: std::result::Result<(), StoreError> = with_retries(&p, || {
        n += 1;
        Err(StoreError::Transport {
            key: "k".into(),
            message: "x".into(),
        })
    });
    assert!(r.is_err());
    assert_eq!(n, 3);
    let mut n = 0;
    let _ = with_retries(&p, || {
        n += 1;
        Err::<(), _>(StoreError::NotFound("k".into()))
    });
    assert_eq!(n, 1);
}

/// 40 distinct data pages: more than the LRU's [`CHUNK_CACHE_PAGES`].
fn many_pages() -> (Arc<MemStore>, RemoteChunks, Vec<u8>) {
    let pages = CHUNK_CACHE_PAGES as u64 + 24;
    let mut img = vec![0u8; (pages * PAGE) as usize];
    for (i, b) in img.iter_mut().enumerate() {
        *b = ((i as u64 / PAGE) as u8).wrapping_mul(7) | 1;
    }
    let mut out = Vec::new();
    let index = crate::chunks::write_chunks(&img[..], PAGE, &mut out).unwrap();
    let m = Arc::new(MemStore::new());
    m.insert(KEY, &out, jiff::Timestamp::now());
    let get: Arc<dyn RangeGet> = m.clone();
    (
        m,
        RemoteChunks::new(index, KEY.into(), get, quick()).unwrap(),
        img,
    )
}

fn gets(m: &MemStore) -> usize {
    m.log().iter().filter(|l| l.method == "GET").count()
}

#[test]
fn each_chunk_is_fetched_once_with_a_spill() {
    let (m, src, img) = many_pages();
    let d = tempfile::tempdir().unwrap();
    let src = src.with_spill(Spill::create(&d.path().join("op")).unwrap());
    assert!(!d.path().join("op").exists(), "unlinked once open");
    let pages = img.len() as u64 / PAGE;
    // Two passes: the second's pages left the LRU long ago.
    for _ in 0..2 {
        for p in 0..pages {
            let mut b = [0u8; 8];
            src.read_at(p * PAGE + 8, &mut b).unwrap();
            assert_eq!(&b[..], &img[(p * PAGE + 8) as usize..][..8]);
        }
    }
    assert_eq!(gets(&m), pages as usize);
    let (_, st) = src.chunk_stats(None).unwrap();
    assert_eq!(st.requests, pages, "spill reads are no requests");

    // Without one, the second pass fetches everything again.
    let (m, src, _) = many_pages();
    for _ in 0..2 {
        for p in 0..pages {
            src.read_at(p * PAGE, &mut [0; 4]).unwrap();
        }
    }
    assert_eq!(gets(&m), 2 * pages as usize);
}

#[cfg(unix)]
#[test]
fn a_spilled_frame_that_changed_is_fetched_again() {
    let (m, src, img) = many_pages();
    let d = tempfile::tempdir().unwrap();
    let spill = Spill::create(&d.path().join("op")).unwrap();
    let file = spill.file.try_clone().unwrap();
    let src = src.with_spill(spill);
    let pages = img.len() as u64 / PAGE;
    for p in 0..pages {
        src.read_at(p * PAGE, &mut [0; 4]).unwrap();
    }
    // Garble the whole spill file: every re-read fails its sha256 and goes to the store.
    use std::os::unix::fs::FileExt;
    let len = file.metadata().unwrap().len();
    file.write_all_at(&vec![0xee; len as usize], 0).unwrap();
    for p in 0..pages {
        let mut b = [0u8; 4];
        src.read_at(p * PAGE, &mut b).unwrap();
        assert_eq!(&b[..], &img[(p * PAGE) as usize..][..4]);
    }
    assert!(gets(&m) > pages as usize, "{}", gets(&m));
    // Re-fetched frames are spilled again: a third pass reads only the file.
    let before = gets(&m);
    for p in 0..pages {
        src.read_at(p * PAGE, &mut [0; 4]).unwrap();
    }
    assert_eq!(gets(&m), before);
    // A spill dir that can't be made is an error, not a panic.
    let f = d.path().join("file");
    std::fs::write(&f, b"x").unwrap();
    assert!(Spill::create(&f.join("op")).is_err());
}

#[test]
fn faults_are_served_a_whole_chunk_at_a_time_one_request_each() {
    let (m, src, img) = many_pages();
    assert_eq!(src.block_size(), PAGE, "a chunk per fault, not 64 KiB");
    // What the UFFD handler does with that block size: one read of the whole chunk around a
    // fault, for faults spread over more chunks than the LRU holds. No spill: each chunk is
    // still fetched exactly once.
    let pages = img.len() as u64 / PAGE;
    let mut buf = vec![0u8; PAGE as usize];
    for p in (0..pages).rev() {
        src.read_at(p * PAGE, &mut buf).unwrap();
        assert!(
            buf[..] == img[(p * PAGE) as usize..][..PAGE as usize],
            "chunk {p}"
        );
    }
    assert_eq!(gets(&m), pages as usize);
    assert_eq!(src.chunk_stats(None).unwrap().1.requests, pages);
}

/// A store that answers a range only once `n` of them are asked for at the same time.
#[derive(Debug)]
struct Together {
    inner: Arc<MemStore>,
    n: usize,
    asked: Mutex<usize>,
    all: Condvar,
}

impl RangeGet for Together {
    fn get_range(&self, key: &str, off: u64, len: u64) -> std::result::Result<Vec<u8>, StoreError> {
        let mut asked = self.asked.lock().unwrap();
        *asked += 1;
        self.all.notify_all();
        let (asked, late) = self
            .all
            .wait_timeout_while(asked, Duration::from_secs(10), |a| *a < self.n)
            .unwrap();
        assert!(!late.timed_out(), "{} of {} at once", *asked, self.n);
        drop(asked);
        self.inner.get_range(key, off, len)
    }
}

#[test]
fn many_threads_load_different_chunks_at_once_and_a_corrupt_one_fails_alone() {
    let (m, src, img) = many_pages();
    let pages = src.index.pages.len();
    let d = tempfile::tempdir().unwrap();
    let get = Together {
        inner: m.clone(),
        n: pages,
        asked: Mutex::new(0),
        all: Condvar::new(),
    };
    let src = RemoteChunks::new(src.index, KEY.into(), Arc::new(get), quick())
        .unwrap()
        .with_spill(Spill::create(&d.path().join("op")).unwrap());
    let bad = 7;
    let off = src.index.pages[bad].off as usize;
    m.tamper(KEY, |b| b[off] ^= 1);
    // Whole chunks as the handler loads them, and parts of some.
    let read = |p: usize| {
        let len = if p.is_multiple_of(3) { 100 } else { PAGE as usize };
        let mut b = vec![0u8; len];
        let at = p * PAGE as usize;
        src.read_at(at as u64, &mut b)
            .map(|()| assert!(b == img[at..][..len], "chunk {p}"))
    };
    std::thread::scope(|s| {
        for p in 0..pages {
            let read = &read;
            s.spawn(move || match read(p) {
                Err(PropelError::RemoteFetchFailed { chunk: Some(c), .. }) if p == bad => {
                    assert_eq!(c, bad as u64);
                }
                r => assert!(r.is_ok() && p != bad, "chunk {p}: {r:?}"),
            });
        }
    });
    assert_eq!(gets(&m), pages + 1, "the corrupt one twice");
    // All but that one are kept: read again, at once too, they cost no request.
    std::thread::scope(|s| {
        for p in (0..pages).filter(|&p| p != bad) {
            let read = &read;
            s.spawn(move || read(p).unwrap());
        }
    });
    assert_eq!(gets(&m), pages + 1);
}
