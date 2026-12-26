use super::*;
use crate::manifest::Manifest;
use std::time::Duration;

const MIB: u64 = 1 << 20;

pub(in crate::daemon) struct Fx {
    _dir: tempfile::TempDir,
    pub store: Store,
}

impl Fx {
    pub fn new() -> Fx {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(&dir.path().join("home"), &dir.path().join("run"));
        Fx { _dir: dir, store }
    }

    /// A committed snapshot with a pending disk tier over a hot file of `mib` MiB.
    pub fn pending(&self, id: &str, mib: u64) -> Manifest {
        let mut m = crate::manifest::tests::sample_in(&self.store);
        m.id = id.into();
        let hot = self.store.hot_path(&crate::manifest::HotKind::Tmpfs, id);
        std::fs::create_dir_all(hot.parent().unwrap()).unwrap();
        let mut body = vec![0u8; (mib * MIB) as usize];
        body[0] = 7;
        body[(mib * MIB) as usize - 1] = 9;
        std::fs::write(&hot, body).unwrap();
        m.artifacts.mem.bytes = mib * MIB;
        let h = m.artifacts.mem.tiers.hot.as_mut().unwrap();
        h.kind = crate::manifest::HotKind::Tmpfs;
        h.path = hot.to_string_lossy().into_owned();
        snapshots::mark_disk_pending(&mut m);
        std::fs::create_dir_all(self.store.snapshot_dir(id)).unwrap();
        snapshots::write_manifest(&self.store, &m).unwrap();
        m
    }

    pub fn load(&self, id: &str) -> Manifest {
        snapshots::load(&self.store, id).unwrap()
    }
}

pub(in crate::daemon) const A: &str = "snp_01JQ7Z0000000000000000000A";
pub(in crate::daemon) const B: &str = "snp_01JQ7Z0000000000000000000B";

#[test]
fn a_pending_disk_tier_is_written_in_the_background() {
    let fx = Fx::new();
    fx.pending(A, 4);
    let jobs = DiskJobs::new(fx.store.clone(), Placement::Threads { nice: true });
    let written = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let w = written.clone();
    jobs.on_written(Box::new(move || {
        w.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }));
    jobs.start(A);
    jobs.start(A); // already running (or done): no second job
    jobs.wait();
    assert_eq!(jobs.pending(), 0);
    assert_eq!(
        written.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "told once it was written"
    );
    let m = fx.load(A);
    assert!(snapshots::disk_ready(&m), "{:?}", m.artifacts.mem.tiers.disk);
    snapshots::verify_chunks(&fx.store, &m).unwrap();
    assert_eq!(jobs.pending(), 0);
    // A job that fails (nothing pending any more) just ends.
    jobs.start(A);
    jobs.wait();
    assert_eq!(
        written.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "nothing written, nothing told"
    );
    assert!(format!("{jobs:?}").contains("DiskJobs"));
}

#[test]
fn resume_starts_every_pending_tier_whose_hot_file_is_there() {
    let fx = Fx::new();
    fx.pending(A, 2);
    let gone = fx.pending(B, 2);
    std::fs::remove_file(&gone.artifacts.mem.tiers.hot.as_ref().unwrap().path).unwrap();
    // A snapshot dir without a manifest is skipped.
    std::fs::create_dir_all(fx.store.snapshot_dir("snp_01JQ7Z0000000000000000000C")).unwrap();
    let jobs = DiskJobs::new(fx.store.clone(), Placement::Threads { nice: false });
    assert_eq!(jobs.resume(), 1);
    jobs.wait();
    assert!(snapshots::disk_ready(&fx.load(A)));
    assert!(snapshots::disk_pending(&fx.load(B)));
    assert_eq!(jobs.resume(), 0, "nothing left to resume");
}

#[test]
fn cancelling_stops_a_job_and_leaves_it_pending() {
    let fx = Fx::new();
    fx.pending(A, 256);
    fx.pending(B, 256);
    let jobs = DiskJobs::new(fx.store.clone(), Placement::Threads { nice: false });
    jobs.start(A);
    jobs.start(B);
    std::thread::sleep(Duration::from_millis(5));
    jobs.cancel(A);
    jobs.cancel("snp_01JQ7Z0000000000000000000Z"); // no such job
    assert!(snapshots::disk_pending(&fx.load(A)));
    let dir = fx.store.snapshot_dir(A);
    assert!(!dir.join(crate::store::MEM_CHUNKS).exists());
    let cancelled = jobs.cancel_all();
    assert!(cancelled.len() <= 1, "{cancelled:?}");
    assert_eq!(jobs.pending(), 0);
    // Either it finished before the cancel, or it is still pending for the next start.
    let b = fx.load(B);
    assert!(snapshots::disk_pending(&b) || snapshots::disk_ready(&b));
    assert_eq!(jobs.resume(), u32::from(snapshots::disk_pending(&b)) + 1);
    jobs.wait();
    assert!(snapshots::disk_ready(&fx.load(A)) && snapshots::disk_ready(&fx.load(B)));
}

#[test]
fn a_disk_tier_that_cant_be_written_says_why_until_it_is() {
    let fx = Fx::new();
    let m = fx.pending(A, 2);
    let hot = m.artifacts.mem.tiers.hot.as_ref().unwrap().path.clone();
    let aside = format!("{hot}.aside");
    std::fs::rename(&hot, &aside).unwrap();
    let jobs = DiskJobs::new(fx.store.clone(), Placement::Threads { nice: false });
    let shown = || {
        let manifest = serde_json::to_value(fx.load(A)).unwrap();
        let s = Snapshot {
            manifest: manifest.as_object().unwrap().clone(),
            ..crate::daemon::fake::snapshot()
        };
        let disk = jobs.shown(s).manifest["artifacts"]["mem"]["tiers"]["disk"].clone();
        serde_json::from_value::<crate::manifest::DiskTier>(disk).unwrap()
    };
    assert_eq!((shown().state, jobs.failed()), (DiskTierState::Pending, 0));

    // Whoever waits for it is told at once, and doesn't have it tried over and over.
    let wait = |jobs: &Arc<DiskJobs>| jobs.written(&m, Duration::from_secs(30), &|| Ok(()));
    let t0 = Instant::now();
    let e = wait(&jobs).unwrap_err().to_string();
    assert!(e.contains("hot tier is gone") && e.contains("try again"), "{e}");
    assert!(t0.elapsed() < Duration::from_secs(10));
    assert_eq!(jobs.next.load(Ordering::SeqCst), 1, "one try");
    assert!(
        shown().failure().unwrap().contains("hot tier is gone"),
        "{:?}",
        shown()
    );
    assert_eq!((jobs.failed(), jobs.pending()), (1, 0));
    assert!(
        snapshots::disk_pending(&fx.load(A)),
        "the store's manifest stays as it was"
    );
    // Asked again, it is tried again.
    wait(&jobs).unwrap_err();
    assert_eq!(jobs.next.load(Ordering::SeqCst), 2);

    // What stood in the way is gone.
    std::fs::rename(&aside, &hot).unwrap();
    jobs.retry_failed();
    jobs.wait();
    wait(&jobs).unwrap();
    assert_eq!(jobs.next.load(Ordering::SeqCst), 3, "nothing left to try");
    assert_eq!((shown().state, jobs.failed()), (DiskTierState::Ready, 0));
    // A snapshot that goes takes its failure along, and a prune that of all it doesn't keep.
    std::fs::remove_file(&fx.pending(B, 2).artifacts.mem.tiers.hot.as_ref().unwrap().path).unwrap();
    jobs.start(B);
    jobs.wait();
    assert_eq!(jobs.failed(), 1);
    jobs.cancel(B);
    assert_eq!(jobs.failed(), 0);
    jobs.start(B);
    jobs.wait();
    jobs.cancel_all_but(&[B.to_owned()]);
    assert_eq!(jobs.failed(), 1);
    jobs.cancel_all();
    assert_eq!(jobs.failed(), 0);
    // A daemon that stops ends the wait.
    let stops = || Err(PropelError::Internal("stopping".into()));
    let e = jobs.written(&m, Duration::from_secs(30), &stops).unwrap_err();
    assert!(e.to_string().contains("stopping"), "{e}");
}

#[test]
fn the_cause_of_a_failure_is_shown_without_the_file() {
    let full = "writing /s/.mem.chunks.1-0.tmp: chunk i/o: No space left on device (os error 28)";
    assert_eq!(in_short(full), "No space left on device");
    for whole in [
        "less than 64 MiB left on the disk",
        "the compression helper exited with signal 9 (SIGKILL)",
    ] {
        assert_eq!(in_short(whole), whole);
    }
}

/// `m` as a checkpoint.
pub(in crate::daemon) fn checkpoint(fx: &Fx, mut m: Manifest) -> Manifest {
    m.extra.insert(
        crate::checkpoint::LINEAGE.into(),
        serde_json::json!({"kind": "checkpoint"}),
    );
    snapshots::write_manifest(&fx.store, &m).unwrap();
    m
}

#[test]
fn a_stop_finishes_the_checkpoints_that_are_only_in_ram() {
    let fx = Fx::new();
    let ids = || -> Vec<String> {
        let left = snapshots::checkpoints_only_in_ram(&fx.store);
        left.into_iter().map(|m| m.id).collect()
    };
    checkpoint(&fx, fx.pending(A, 8));
    fx.pending(B, 8); // a build's
    let c = "snp_01JQ7Z0000000000000000000C";
    let gone = checkpoint(&fx, fx.pending(c, 2)); // nothing to copy from
    std::fs::remove_file(&gone.artifacts.mem.tiers.hot.as_ref().unwrap().path).unwrap();
    assert_eq!(ids(), [A]);

    let jobs = DiskJobs::new(fx.store.clone(), Placement::Threads { nice: false });
    // Neither gets further while something restores.
    let restoring = jobs.restores().begin();
    jobs.start(A);
    jobs.start(B);
    assert_eq!(jobs.cancel_all_but(&[A.to_owned()]), [B]);
    assert_eq!(jobs.pending(), 1, "the checkpoint's goes on");
    // Out of time: cut off, and as pending as before.
    jobs.finish(&snapshots::checkpoints_only_in_ram(&fx.store), Instant::now());
    assert_eq!(jobs.pending(), 0);
    assert_eq!(ids(), [A]);
    // With time it is written, whether its job still runs or not.
    let soon = Instant::now() + Duration::from_secs(30);
    jobs.finish(&snapshots::checkpoints_only_in_ram(&fx.store), soon);
    drop(restoring);
    assert!(snapshots::disk_ready(&fx.load(A)));
    assert!(snapshots::disk_pending(&fx.load(B)));
    assert!(ids().is_empty());
}

#[test]
fn memories_are_copied_one_after_the_other_the_newest_first() {
    let fx = Fx::new();
    fx.pending(A, 2);
    fx.pending(B, 2);
    let jobs = DiskJobs::new(fx.store.clone(), Placement::Threads { nice: false });
    let settles = |line: &[&str]| {
        crate::net::forward::testutil::wait_until(|| {
            let l = jobs.line();
            l.taken && l.waiting.keys().eq(line)
        });
    };
    // Whoever has the turn keeps it while something restores.
    let restoring = jobs.restores().begin();
    assert_eq!(jobs.resume(), 2);
    settles(&[A]);
    // One more is behind the running one, and before the older one.
    let c = "snp_01JQ7Z0000000000000000000C";
    fx.pending(c, 2);
    jobs.start(c);
    settles(&[A, c]);
    assert_eq!(jobs.line().next().unwrap(), c);
    // One that somebody waits for goes before both.
    jobs.line().rushed.push(A.to_owned());
    assert_eq!(jobs.line().next().unwrap(), A);
    jobs.line().rushed.clear();
    // One that is stopped in line, or has the turn, makes way.
    jobs.cancel(c);
    settles(&[A]);
    jobs.cancel(B);
    settles(&[]);
    drop(restoring);
    jobs.wait();
    let ready = |id| snapshots::disk_ready(&fx.load(id));
    assert!(ready(A) && !ready(B) && !ready(c));
    // One that can't be written doesn't keep the others from it.
    std::fs::remove_file(&fx.load(c).artifacts.mem.tiers.hot.as_ref().unwrap().path).unwrap();
    assert!(jobs.rush(&[c.to_owned(), B.to_owned()], Duration::from_secs(30)));
    assert!(ready(B) && !ready(c));
}

/// (Windows, where no daemon runs, doesn't say how much is free.)
#[cfg(unix)]
#[test]
fn a_copy_leaves_room_for_the_servers_but_not_at_the_daemons_end() {
    let fx = Fx::new();
    let m = checkpoint(&fx, fx.pending(A, 2));
    let jobs = DiskJobs::new(fx.store.clone(), Placement::Threads { nice: false });
    jobs.keep_free.store(u64::MAX, Ordering::SeqCst);
    jobs.start(A);
    jobs.wait();
    assert!(snapshots::disk_pending(&fx.load(A)));
    let dir = fx.store.snapshot_dir(A);
    let e = jobs.room(&dir).unwrap_err().to_string();
    assert!(e.ends_with("MiB left on the disk"), "{e}");
    assert!(!dir.join(crate::store::MEM_CHUNKS).exists());
    jobs.finish(&[m], Instant::now() + Duration::from_secs(30));
    assert!(snapshots::disk_ready(&fx.load(A)));
}

#[test]
fn a_disk_tier_being_written_counts_as_pending_and_keeps_the_daemon_busy() {
    let fx = Fx::new();
    fx.pending(A, 2);
    // Hold the tier lock: the job writes its chunks, then waits to commit them.
    let held = crate::fsx::lock_file(&snapshots::tier_lock_path(&fx.store, A)).unwrap();
    let jobs = DiskJobs::new(fx.store.clone(), Placement::Threads { nice: false });
    jobs.start(A);
    for _ in 0..10 {
        assert_eq!(jobs.pending(), 1);
        // What the supervisor's `busy` sees with no instance and no build: busy, so idle exit
        // waits for the compression.
        assert!(crate::daemon::busy_with(0, 0, jobs.pending(), false));
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(held);
    jobs.wait();
    assert_eq!(jobs.pending(), 0);
    assert!(!crate::daemon::busy_with(0, 0, jobs.pending(), false));
    assert!(snapshots::disk_ready(&fx.load(A)));
}

#[test]
fn restores_in_flight_hold_compression_until_they_end() {
    let r = Arc::new(Restores::default());
    assert!(!r.active());
    assert!(!r.wait_idle(&AtomicBool::new(false))); // none: at once
    let a = r.begin();
    let b = r.begin();
    assert!(r.active());
    // A cancel ends the wait even while restores run.
    r.wait_idle(&AtomicBool::new(true));
    let (r2, t0) = (r.clone(), std::time::Instant::now());
    let waiter = std::thread::spawn(move || {
        r2.wait_idle(&AtomicBool::new(false));
        t0.elapsed()
    });
    std::thread::sleep(Duration::from_millis(60));
    drop(a);
    std::thread::sleep(Duration::from_millis(60));
    assert!(!waiter.is_finished(), "one restore still runs");
    drop(b);
    assert!(waiter.join().unwrap() >= Duration::from_millis(120));
    assert!(!r.active());
    // A rush lets compression go on (and wakes a waiter) while a restore runs.
    let jobs = DiskJobs::new(Fx::new().store, Placement::Threads { nice: false });
    let restoring = jobs.restores().begin();
    let rushing = {
        jobs.restores().lock().rushes += 1;
        Rushing(&jobs)
    };
    assert!(!jobs.restores().active());
    assert!(jobs.restores().wait_idle(&AtomicBool::new(false)));
    drop(rushing);
    assert!(jobs.restores().active());
    drop(restoring);
}

#[test]
fn a_job_on_threads_pauses_between_pages_while_a_restore_runs() {
    let fx = Fx::new();
    fx.pending(A, 8);
    let jobs = DiskJobs::new(fx.store.clone(), Placement::Threads { nice: false });
    let restoring = jobs.restores().begin();
    jobs.start(A);
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(jobs.pending(), 1, "it waits for the restore");
    assert!(snapshots::disk_pending(&fx.load(A)));
    drop(restoring);
    jobs.wait();
    assert!(snapshots::disk_ready(&fx.load(A)));
    // A paused job is cancelled at once.
    fx.pending(B, 8);
    let restoring = jobs.restores().begin();
    jobs.start(B);
    std::thread::sleep(Duration::from_millis(20));
    jobs.cancel(B);
    assert_eq!(jobs.pending(), 0);
    assert!(snapshots::disk_pending(&fx.load(B)));
    drop(restoring);
}

#[test]
fn a_rush_finishes_disk_tiers_while_a_restore_runs() {
    let fx = Fx::new();
    fx.pending(A, 8);
    let jobs = DiskJobs::new(fx.store.clone(), Placement::Threads { nice: false });
    let restoring = jobs.restores().begin();
    jobs.start(A);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(jobs.pending(), 1, "paused by the restore");
    // The rush overrides the pause only while it runs.
    assert!(jobs.rush(&[A.to_owned()], Duration::from_secs(30)));
    assert!(snapshots::disk_ready(&fx.load(A)));
    assert!(jobs.restores().active(), "the restore pauses compression again");
    // One with no job running starts it; nothing to rush returns at once.
    fx.pending(B, 4);
    assert!(jobs.rush(&[B.to_owned()], Duration::from_secs(30)));
    assert!(snapshots::disk_ready(&fx.load(B)));
    assert!(jobs.rush(&[], Duration::ZERO));
    // Out of time: false, the job left running (paused again), and cancellable.
    let c = "snp_01JQ7Z0000000000000000000C";
    fx.pending(c, 64);
    assert!(!jobs.rush(&[c.to_owned()], Duration::ZERO));
    jobs.cancel(c);
    assert_eq!(jobs.pending(), 0);
    drop(restoring);
}

#[test]
fn the_daemons_placement_falls_back_to_threads() {
    // No cgroup asked for (or none to be had on this host): its own threads, reniced.
    assert!(matches!(
        Placement::for_daemon(false),
        Placement::Threads { nice: true }
    ));
}

#[test]
fn the_helper_side_writes_chunks_and_their_index() {
    let fx = Fx::new();
    let m = fx.pending(A, 4);
    let hot = std::path::PathBuf::from(&m.artifacts.mem.tiers.hot.as_ref().unwrap().path);
    let d = tempfile::tempdir().unwrap();
    let (out, index) = (d.path().join("c"), d.path().join("i"));
    compress_file(&hot, &out, &index).unwrap();
    let ix = crate::chunks::ChunkIndex::from_json(&std::fs::read(&index).unwrap()).unwrap();
    assert_eq!(ix.total_bytes, 4 * MIB);
    assert_eq!(std::fs::metadata(&out).unwrap().len(), ix.stored_bytes());
    assert!(compress_file(&d.path().join("none"), &out, &index).is_err());
    assert!(compress_file(&hot, &out, &d.path().join("no/such/index")).is_err());
}

/// A stand-in helper: a script that copies what the real one would write, after `sleep` (or
/// exits with `rc`), so the process side — arguments, waiting, stopping, killing — is tested.
#[cfg(target_os = "linux")]
mod helper_process {
    use super::*;

    fn script(d: &std::path::Path, body: &str) -> std::path::PathBuf {
        let p = d.join("propel-helper");
        crate::testkit::write_exe(
            &p,
            &format!(
                "#!/bin/sh\n[ \"$1 $2 $3 $5 $7\" = \"debug compress --src --out --index\" ] || exit 3\n{body}\n"
            ),
        );
        p
    }

    /// The real chunks and index of a 4 MiB image, made in-process.
    fn made(d: &std::path::Path) -> (std::path::PathBuf, crate::chunks::ChunkIndex) {
        let mem = d.join("mem");
        let mut v = vec![0u8; (4 * MIB) as usize];
        v[5] = 1;
        std::fs::write(&mem, v).unwrap();
        compress_file(&mem, &d.join("ref.chunks"), &d.join("ref.index")).unwrap();
        let ix = crate::chunks::ChunkIndex::from_json(&std::fs::read(d.join("ref.index")).unwrap()).unwrap();
        (mem, ix)
    }

    #[test]
    fn a_helper_compresses_and_is_paused_while_restores_run() {
        let d = tempfile::tempdir().unwrap();
        let (mem, want) = made(d.path());
        let exe = script(
            d.path(),
            &format!(
                "sleep 0.2; cp {0}/ref.chunks \"$6\" && cp {0}/ref.index \"$8\"",
                d.path().display()
            ),
        );
        let out = d.path().join("out");
        let r = Arc::new(Restores::default());
        let ix = helper::compress(&exe, None, &mem, &out, &AtomicBool::new(false), &r, &|| Ok(())).unwrap();
        assert_eq!(ix, want);
        let left: Vec<_> = std::fs::read_dir(d.path())
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
            .filter(|n| n.contains(crate::store::MEM_INDEX))
            .collect();
        assert!(left.is_empty(), "its index file is removed: {left:?}");
        // Stopped while a restore runs: it finishes only after the restore ends.
        let restoring = r.begin();
        let (r2, exe2, mem2, out2) = (r.clone(), exe.clone(), mem.clone(), out.clone());
        let t0 = std::time::Instant::now();
        let h = std::thread::spawn(move || {
            helper::compress(
                &exe2,
                None,
                &mem2,
                &out2,
                &AtomicBool::new(false),
                &r2,
                &|| Ok(()),
            )
            .map(|_| t0.elapsed())
        });
        std::thread::sleep(Duration::from_millis(600));
        assert!(!h.is_finished(), "a stopped helper doesn't finish");
        drop(restoring);
        assert!(h.join().unwrap().unwrap() >= Duration::from_millis(600));
    }

    #[test]
    fn a_failed_cancelled_or_missing_helper_is_an_error() {
        let d = tempfile::tempdir().unwrap();
        let (mem, _) = made(d.path());
        let out = d.path().join("out");
        let r = Restores::default();
        let e = helper::compress(
            &script(d.path(), "exit 4"),
            None,
            &mem,
            &out,
            &AtomicBool::new(false),
            &r,
            &|| Ok(()),
        )
        .unwrap_err();
        assert!(e.to_string().contains("exited with"), "{e}");
        // One that says why.
        let e = helper::compress(
            &script(d.path(), "echo 'error[internal]: write /x: no room' >&2; exit 1"),
            None,
            &mem,
            &out,
            &AtomicBool::new(false),
            &r,
            &|| Ok(()),
        )
        .unwrap_err();
        assert_eq!(e.to_string(), "internal error: write /x: no room");
        // Exits 0 but writes no index.
        let e = helper::compress(
            &script(d.path(), "exit 0"),
            None,
            &mem,
            &out,
            &AtomicBool::new(false),
            &r,
            &|| Ok(()),
        )
        .unwrap_err();
        assert!(e.to_string().contains(crate::store::MEM_INDEX), "{e}");
        // Cancelled: killed at once.
        let cancel = Arc::new(AtomicBool::new(false));
        let (c2, exe, mem2, out2) = (
            cancel.clone(),
            script(d.path(), "sleep 30"),
            mem.clone(),
            out.clone(),
        );
        let t0 = std::time::Instant::now();
        let h = std::thread::spawn(move || {
            helper::compress(&exe, None, &mem2, &out2, &c2, &Restores::default(), &|| Ok(()))
        });
        std::thread::sleep(Duration::from_millis(100));
        cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        let e = h.join().unwrap().unwrap_err();
        assert!(e.to_string().contains("cancelled"), "{e}");
        assert!(t0.elapsed() < Duration::from_secs(10));
        let e = helper::compress(
            &d.path().join("none"),
            None,
            &mem,
            &out,
            &AtomicBool::new(false),
            &r,
            &|| Ok(()),
        )
        .unwrap_err();
        assert!(e.to_string().contains("none"), "{e}");
        // A cgroup whose `cgroup.procs` can't be opened.
        let cg = crate::fc::cgroup::IdleCgroup {
            path: d.path().join("no-cgroup"),
        };
        assert!(
            helper::compress(
                &script(d.path(), "exit 0"),
                Some(&cg),
                &mem,
                &out,
                &AtomicBool::new(false),
                &r,
                &|| Ok(())
            )
            .is_err()
        );
        // One that can: the helper writes `0` to it (a plain file stands in).
        std::fs::create_dir_all(&cg.path).unwrap();
        std::fs::write(cg.procs_file(), "").unwrap();
        let ok = script(
            d.path(),
            &format!(
                "cp {0}/ref.chunks \"$6\" && cp {0}/ref.index \"$8\"",
                d.path().display()
            ),
        );
        helper::compress(
            &ok,
            Some(&cg),
            &mem,
            &out,
            &AtomicBool::new(false),
            &r,
            &|| Ok(()),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(cg.procs_file()).unwrap(), "0");
    }

    #[test]
    fn a_helper_is_stopped_where_the_disk_has_no_room() {
        let d = tempfile::tempdir().unwrap();
        let (mem, _) = made(d.path());
        let exe = script(d.path(), "exec sleep 30");
        let (t0, no) = (Instant::now(), AtomicBool::new(false));
        let full = || Err(std::io::Error::other("no room"));
        let r = Arc::new(Restores::default());
        let e = helper::compress(&exe, None, &mem, &d.path().join("out"), &no, &r, &full).unwrap_err();
        assert!(e.to_string().ends_with("no room"), "{e}");
        assert!(t0.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_job_in_a_helper_publishes_the_disk_tier() {
        let fx = Fx::new();
        fx.pending(A, 4);
        let d = tempfile::tempdir().unwrap();
        // A helper that runs the real compression through this test binary isn't possible: it
        // copies the in-process result for the same hot file instead.
        let m = fx.load(A);
        let hot = std::path::PathBuf::from(&m.artifacts.mem.tiers.hot.as_ref().unwrap().path);
        compress_file(&hot, &d.path().join("ref.chunks"), &d.path().join("ref.index")).unwrap();
        let exe = script(
            d.path(),
            &format!(
                "cp {0}/ref.chunks \"$6\" && cp {0}/ref.index \"$8\"",
                d.path().display()
            ),
        );
        let cg = crate::fc::cgroup::IdleCgroup {
            path: d.path().join("cg"),
        };
        std::fs::create_dir_all(&cg.path).unwrap();
        std::fs::write(cg.procs_file(), "").unwrap();
        let jobs = DiskJobs::new(fx.store.clone(), Placement::Helper { exe, cgroup: cg });
        jobs.start(A);
        jobs.wait();
        let m = fx.load(A);
        assert!(snapshots::disk_ready(&m));
        snapshots::verify_chunks(&fx.store, &m).unwrap();
    }
}
