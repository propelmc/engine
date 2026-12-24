use super::*;
use crate::remote::mem::MemStore;
use crate::remote::testkit::{self, ID};
use std::time::Instant;

fn remote(s: &Store, os: &Arc<MemStore>, retry: Duration) -> Arc<Remote> {
    Remote::with_retry(
        s,
        testkit::cfg(),
        os.clone(),
        "h_0123456789abcdef".into(),
        FetchPolicy::default(),
        false,
        retry,
    )
}

fn wait_for(what: &str, f: impl Fn() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn public_snapshots_of_one_endpoint_share_their_connections_while_any_is_read() {
    let stores = PublicStores::default();
    let a = stores.at("https://cdn.example.com").unwrap();
    let b = stores.at("https://cdn.example.com").unwrap();
    assert!(Arc::ptr_eq(&a, &b));
    let other = stores.at("https://other.example.com").unwrap();
    assert_eq!(other.config().endpoint, "https://other.example.com");
    let of = Arc::downgrade(&a);
    drop((a, b));
    assert!(of.upgrade().is_none(), "gone with the last that used it");
    stores.at("https://third.example.com").unwrap();
    let left: Vec<String> = stores.0.lock().unwrap().keys().cloned().collect();
    assert_eq!(left, ["https://other.example.com", "https://third.example.com"]);
    assert!(stores.at("ftp://cdn.example.com").is_err());
}

#[test]
fn info_names_the_store_never_its_credentials() {
    let (_d, s) = testkit::store();
    let r = remote(&s, &Arc::new(MemStore::new()), RETRY_MIN);
    let i = r.info();
    assert_eq!(i.store, "https://objects.example.com/bkt");
    assert_eq!((i.prefix.as_str(), i.signed), ("pre", false));
    assert_eq!(i.host_id, "h_0123456789abcdef");
    assert_eq!((i.pushes_pending, i.leases), (0, 0));
    assert!(format!("{r:?}").contains("push_on_hibernate"));
    let plain = Remote::new(
        &s,
        testkit::cfg(),
        Arc::new(MemStore::new()),
        "h".into(),
        FetchPolicy::default(),
        true,
    );
    assert!(plain.push_on_hibernate);
}

#[test]
fn a_background_push_waits_for_the_disk_tier_then_uploads() {
    let (_d, s) = testkit::store();
    let mut m = testkit::commit(&s);
    let disk = m.artifacts.mem.tiers.disk.clone();
    snapshots::mark_disk_pending(&mut m);
    snapshots::write_manifest(&s, &m).unwrap();
    let os = Arc::new(MemStore::new());
    let r = remote(&s, &os, Duration::from_millis(5));
    r.push_later(ID);
    r.push_later(ID);
    assert_eq!(r.pushes_pending(), 1, "one job per snapshot");
    std::thread::sleep(Duration::from_millis(50));
    assert!(os.keys().is_empty(), "nothing before the disk tier");
    m.artifacts.mem.tiers.disk = disk;
    snapshots::write_manifest(&s, &m).unwrap();
    wait_for("the push", || r.pushes_pending() == 0);
    assert!(os.keys().iter().any(|k| k.ends_with("/manifest.json")));
    assert!(
        snapshots::load(&s, ID)
            .unwrap()
            .artifacts
            .mem
            .tiers
            .remote
            .is_some()
    );
}

#[test]
fn a_store_that_fails_is_retried_until_it_answers() {
    let (_d, s) = testkit::store();
    testkit::commit(&s);
    let os = Arc::new(MemStore::new());
    os.set_outage(true);
    let r = remote(&s, &os, Duration::from_millis(5));
    r.push_later(ID);
    wait_for("a few attempts", || os.log().len() >= 3);
    assert_eq!(r.pushes_pending(), 1, "still pending: busy()");
    assert!(
        snapshots::load(&s, ID)
            .unwrap()
            .artifacts
            .mem
            .tiers
            .remote
            .is_none(),
        "local stays authoritative"
    );
    os.set_outage(false);
    wait_for("the push", || r.pushes_pending() == 0);
    assert!(
        snapshots::load(&s, ID)
            .unwrap()
            .artifacts
            .mem
            .tiers
            .remote
            .is_some()
    );
}

#[test]
fn a_push_that_cannot_succeed_is_dropped() {
    let (_d, s) = testkit::store();
    let os = Arc::new(MemStore::new());
    let r = remote(&s, &os, Duration::from_millis(5));
    r.push_later(ID);
    wait_for("the missing snapshot's job to end", || r.pushes_pending() == 0);
    let mut m = testkit::commit(&s);
    m.artifacts.mem.tiers.disk = None;
    snapshots::write_manifest(&s, &m).unwrap();
    r.push_later(ID);
    wait_for("the memory-only snapshot's job to end", || {
        r.pushes_pending() == 0
    });
    assert!(os.keys().is_empty());
}

#[test]
fn cancelling_stops_a_retrying_push_at_once() {
    let (_d, s) = testkit::store();
    testkit::commit(&s);
    let os = Arc::new(MemStore::new());
    os.set_outage(true);
    let r = remote(&s, &os, Duration::from_secs(60));
    r.push_later(ID);
    wait_for("the first attempt", || !os.log().is_empty());
    let t = Instant::now();
    assert!(r.cancel_push(ID), "it was running");
    assert!(
        t.elapsed() < Duration::from_secs(5),
        "never waits out the backoff"
    );
    assert_eq!(r.pushes_pending(), 0);
    assert!(!r.cancel_push(ID), "nothing left to cancel");
    r.push_later(ID);
    wait_for("the second job", || os.log().len() >= 2);
    assert_eq!(r.cancel_pushes(), [ID]);
    assert_eq!(r.pushes_pending(), 0);
}

#[test]
fn the_renewer_rewrites_held_leases_and_shutdown_removes_them() {
    let (_d, s) = testkit::store();
    let os = Arc::new(MemStore::new());
    let r = remote(&s, &os, RETRY_MIN);
    let g = r.leases.acquire(ID).unwrap();
    assert_eq!(r.info().leases, 1);
    r.start_renewer_every(Duration::from_millis(10));
    wait_for("two renewals", || {
        os.log().iter().filter(|l| l.method == "PUT").count() >= 3
    });
    let t = Instant::now();
    r.shutdown();
    assert!(t.elapsed() < Duration::from_secs(5));
    assert!(os.keys().is_empty(), "leases released");
    drop(g);
    r.shutdown();
}

#[test]
fn operations_without_a_store_say_how_to_configure_one() {
    let e = require(None, "`snapshots push`").unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::InvalidArgument);
    assert!(e.to_string().contains("--remote-url"), "{e}");
    let (_d, s) = testkit::store();
    let r = remote(&s, &Arc::new(MemStore::new()), RETRY_MIN);
    assert!(require(Some(&r), "x").is_ok());
}

#[test]
fn a_stop_wakes_a_sleeper() {
    let s = Arc::new(Stop::default());
    assert!(!s.sleep(Duration::from_millis(1)));
    let s2 = s.clone();
    let h = std::thread::spawn(move || s2.sleep(Duration::from_secs(60)));
    std::thread::sleep(Duration::from_millis(10));
    s.stop();
    assert!(h.join().unwrap());
    assert!(s.is_stopped());
}

#[test]
fn a_push_leases_its_snapshot_while_it_uploads() {
    let (_d, s) = testkit::store();
    testkit::commit(&s);
    let os = Arc::new(MemStore::new());
    os.set_put_delay(Duration::from_millis(30));
    let r = remote(&s, &os, Duration::from_millis(5));
    r.push_later(ID);
    let lease = crate::remote::lease_key(&testkit::cfg(), ID, "h_0123456789abcdef");
    wait_for("the lease", || os.object(&lease).is_some());
    assert!(
        !os.keys().iter().any(|k| k.ends_with("/manifest.json")),
        "leased before the manifest"
    );
    wait_for("the push", || r.pushes_pending() == 0);
    assert!(os.keys().iter().any(|k| k.ends_with("/manifest.json")));
    assert!(os.object(&lease).is_none(), "released with the push");
    // The foreground push leases too.
    let (_d2, s2) = testkit::store();
    testkit::commit(&s2);
    let os2 = Arc::new(MemStore::new());
    let r2 = remote(&s2, &os2, RETRY_MIN);
    r2.push(&s2, ID, &AtomicBool::new(false)).unwrap();
    assert!(os2.log().iter().any(|l| l.method == "PUT" && l.key == lease));
    assert!(os2.object(&lease).is_none());
}

#[test]
fn a_push_the_store_refuses_for_good_is_dropped_not_retried() {
    let (_d, s) = testkit::store();
    let local = testkit::commit(&s);
    let os = Arc::new(MemStore::new());
    let prefix = crate::remote::snapshot_prefix(&testkit::cfg(), &local.fingerprint_hash, ID);
    os.insert(
        &format!("{prefix}/vmstate"),
        b"someone else's",
        jiff::Timestamp::now(),
    );
    let r = remote(&s, &os, Duration::from_millis(5));
    r.push_later(ID);
    wait_for("the job to end", || r.pushes_pending() == 0);
    let heads = os
        .log()
        .iter()
        .filter(|l| l.method == "HEAD" && l.key.ends_with("/vmstate"))
        .count();
    assert_eq!(heads, 1, "tried once");
}

#[test]
fn cancelling_stops_a_push_that_is_uploading() {
    let (_d, s) = testkit::store();
    testkit::commit(&s);
    let os = Arc::new(MemStore::new());
    let r = remote(&s, &os, Duration::from_millis(5));
    // The lease goes up at once; then every upload is slow.
    let lease = crate::remote::lease_key(&testkit::cfg(), ID, "h_0123456789abcdef");
    os.set_put_delay(Duration::from_millis(300));
    r.push_later(ID);
    wait_for("the lease", || os.object(&lease).is_some());
    std::thread::sleep(Duration::from_millis(400));
    let t = Instant::now();
    r.cancel_push(ID);
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    assert_eq!(r.pushes_pending(), 0);
    assert!(!os.keys().iter().any(|k| k.ends_with("/manifest.json")));
}

#[test]
fn a_restart_resumes_the_hibernate_pushes_a_previous_daemon_left() {
    let (_d, s) = testkit::store();
    testkit::commit(&s);
    let os = Arc::new(MemStore::new());
    // Without --remote-push-hibernate nothing is pushed on its own.
    let off = remote(&s, &os, RETRY_MIN);
    assert_eq!(off.resume_pushes([ID.to_owned()]), 0);
    assert_eq!(off.pushes_pending(), 0);
    let on = Remote::with_retry(
        &s,
        testkit::cfg(),
        os.clone(),
        "h_0123456789abcdef".into(),
        FetchPolicy::default(),
        true,
        RETRY_MIN,
    );
    // A snapshot that is gone is skipped; one not yet in the store is pushed again.
    assert_eq!(on.resume_pushes(["snp_gone".to_owned(), ID.to_owned()]), 1);
    wait_for("the push", || on.pushes_pending() == 0);
    assert!(os.keys().iter().any(|k| k.ends_with("/manifest.json")));
    // Pushed: a later start leaves it be.
    assert_eq!(on.resume_pushes([ID.to_owned()]), 0);
}
