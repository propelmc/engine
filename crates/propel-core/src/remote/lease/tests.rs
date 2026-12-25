use super::*;
use crate::remote::mem::MemStore;
use crate::remote::testkit;
use propel_proto::ErrorCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::thread::JoinHandle;

const SNAP: &str = "snp_01JF7Q3XKZ8T2M4N6P8R0S2V4W";
const OTHER: &str = "snp_01JF7Q3XKZ8T2M4N6P8R0S2V4X";

fn key(host: &str) -> String {
    lease_key(&testkit::cfg(), SNAP, host)
}

#[test]
fn a_lease_pins_for_its_ttl() {
    let now: Timestamp = "2026-12-12T10:00:00Z".parse().unwrap();
    let b = LeaseBody::new(SNAP, "h_00", now);
    assert_eq!(b.expires_at, "2026-12-12T10:05:00Z".parse().unwrap());
    let raw = serde_json::to_vec(&b).unwrap();
    let v: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(v["expires_at"], "2026-12-12T10:05:00Z");
    assert!(LeaseBody::pins(&raw, now));
    assert!(
        LeaseBody::pins(&raw, "2026-12-12T10:09:59Z".parse().unwrap()),
        "a reader whose clock runs up to SKEW ahead still sees it pin"
    );
    assert!(
        !LeaseBody::pins(&raw, "2026-12-12T10:10:00Z".parse().unwrap()),
        "expired SKEW past its expires_at"
    );
    assert!(
        LeaseBody::pins(br#"{"expires_at":"9999-12-31T23:59:59Z"}"#, now),
        "no overflow at the end of time"
    );
    assert!(
        LeaseBody::pins(b"not json", now),
        "unreadable pins: GC never guesses"
    );
    assert!(
        LeaseBody::pins(br#"{"expires_at":"2099-01-01T00:00:00Z"}"#, now),
        "only expires_at is needed"
    );
    assert_eq!((TTL.as_secs(), RENEW.as_secs(), SKEW.as_secs()), (300, 60, 300));
}

#[test]
fn put_and_read_report_each_hosts_lease() {
    let m = MemStore::new();
    let cfg = testkit::cfg();
    let now = Timestamp::now();
    put(&cfg, &m, SNAP, "h_00", now).unwrap();
    m.insert(&key("h_01"), br#"{"expires_at":"2000-01-01T00:00:00Z"}"#, now);
    let mut got = read(&cfg, &m, SNAP, now).unwrap();
    got.sort();
    assert_eq!(got, [("h_00".to_owned(), true), ("h_01".to_owned(), false)]);
    assert!(read(&cfg, &m, OTHER, now).unwrap().is_empty());
    m.set_outage(true);
    assert!(read(&cfg, &m, SNAP, now).is_err());
}

#[test]
fn leases_are_refcounted_written_once_renewed_and_deleted_by_the_last_holder() {
    let m = Arc::new(MemStore::new());
    let l = Arc::new(Leases::new(testkit::cfg(), m.clone(), "h_00".into()));
    assert_eq!(l.host(), "h_00");
    let a = l.acquire(SNAP).unwrap();
    let b = l.acquire(SNAP).unwrap();
    assert_eq!(a.snapshot(), SNAP);
    assert_eq!(
        m.log().iter().filter(|x| x.method == "PUT").count(),
        1,
        "written once"
    );
    assert!(m.object(&key("h_00")).is_some());
    assert_eq!(l.held(), [SNAP]);
    assert_eq!(l.renew(), 1);
    assert_eq!(m.log().iter().filter(|x| x.method == "PUT").count(), 2);
    drop(a);
    assert!(m.object(&key("h_00")).is_some(), "still held");
    drop(b);
    assert!(m.object(&key("h_00")).is_none(), "the last holder deletes it");
    assert!(l.held().is_empty());
    assert!(format!("{l:?}").contains("h_00"));
}

#[test]
fn a_lease_that_cant_be_written_refuses_the_holder() {
    let m = Arc::new(MemStore::new());
    let l = Arc::new(Leases::new(testkit::cfg(), m.clone(), "h_00".into()));
    m.refuse_puts(Some(403));
    let e = l.acquire(SNAP).unwrap_err();
    assert_eq!(e.code(), ErrorCode::RemoteStoreFailed);
    assert!(e.to_string().contains("leasing"), "{e}");
    assert!(l.held().is_empty());
}

#[test]
fn renewal_and_release_failures_are_logged_not_fatal() {
    let m = Arc::new(MemStore::new());
    let l = Arc::new(Leases::new(testkit::cfg(), m.clone(), "h_00".into()));
    let g = l.acquire(SNAP).unwrap();
    m.set_outage(true);
    assert_eq!(l.renew(), 0);
    drop(g);
    assert!(l.held().is_empty(), "released here; the object lapses on its own");
    m.set_outage(false);
    assert!(m.object(&key("h_00")).is_some());
}

#[test]
fn release_all_deletes_every_held_lease() {
    let m = Arc::new(MemStore::new());
    let l = Arc::new(Leases::new(testkit::cfg(), m.clone(), "h_00".into()));
    let g = l.acquire(SNAP).unwrap();
    let h = l.acquire(OTHER).unwrap();
    l.release_all();
    assert!(m.keys().is_empty());
    drop((g, h));
    assert!(
        m.keys().is_empty(),
        "a guard dropped after release_all is a no-op"
    );
}

/// A release counts, and then waits for its turn at the store. What it finds then may have changed.
#[test]
fn a_release_whose_turn_comes_late_leaves_what_others_hold() {
    let m = Arc::new(MemStore::new());
    let l = Arc::new(Leases::new(testkit::cfg(), m.clone(), "h_00".into()));
    let first = l.acquire(SNAP).unwrap();
    let stored = l.guard()[SNAP].stored.clone();
    // Somebody holds it again.
    l.delete_unheld(SNAP, &stored);
    assert!(m.object(&key("h_00")).is_some());
    assert_eq!(l.held(), [SNAP]);
    // It was given back altogether, and a later holder's release is under way.
    drop(first);
    let second = l.acquire(SNAP).unwrap();
    l.guard().get_mut(SNAP).unwrap().holders = 0;
    l.delete_unheld(SNAP, &stored);
    assert!(l.guard().contains_key(SNAP), "not this release's to forget");
    l.guard().get_mut(SNAP).unwrap().holders = 1;
    drop(second);
    assert!(m.keys().is_empty());
}

/// Many holders come and go at once, so every step of a release meets every step of an acquire.
#[test]
fn a_held_lease_is_in_the_store_whoever_else_comes_and_goes() {
    let m = Arc::new(MemStore::new());
    let l = Arc::new(Leases::new(testkit::cfg(), m.clone(), "h_00".into()));
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                for _ in 0..500 {
                    let _held = l.acquire(SNAP).unwrap();
                    assert!(m.get(&key("h_00")).is_ok(), "the held lease is in the store");
                }
            });
        }
        s.spawn(|| {
            for _ in 0..500 {
                l.renew();
            }
        });
    });
    assert!(m.keys().is_empty(), "nobody holds it any more");
    assert!(l.guard().is_empty(), "nothing is kept of it");
}

/// A release's DELETE and a concurrent first acquire's PUT are ordered by the lock: whichever
/// way they interleave, a held lease is in the store.
#[test]
fn a_release_racing_an_acquire_never_deletes_the_new_lease() {
    let m = Arc::new(MemStore::new());
    let l = Arc::new(Leases::new(testkit::cfg(), m.clone(), "h_00".into()));
    for _ in 0..200 {
        let a = l.acquire(SNAP).unwrap();
        let l2 = l.clone();
        let t = std::thread::spawn(move || l2.acquire(SNAP).unwrap());
        drop(a);
        let b = t.join().unwrap();
        assert_eq!(l.held(), [SNAP]);
        assert!(m.get(&key("h_00")).is_ok(), "the held lease is in the store");
        drop(b);
        assert!(l.held().is_empty());
        assert!(m.get(&key("h_00")).is_err());
    }
}

/// A [`MemStore`] whose lease PUTs take a while, so a release can land in the middle of one.
#[derive(Debug)]
struct SlowStore {
    inner: Arc<MemStore>,
    putting: SyncSender<()>,
    hang: Option<Hang>,
}

/// While `armed`, the next PUT or DELETE of [`SNAP`]'s lease says that it began, and hangs until it
/// is told to go on.
#[derive(Debug)]
struct Hang {
    armed: Arc<AtomicBool>,
    began: SyncSender<()>,
    go_on: Mutex<Receiver<()>>,
}

impl SlowStore {
    fn pass(&self, at: &str) {
        if let Some(h) = &self.hang
            && at == key("h_00")
            && h.armed.swap(false, Ordering::SeqCst)
        {
            h.began.send(()).unwrap();
            h.go_on.lock().unwrap().recv().unwrap();
        }
    }
}

/// The test's side of a [`Hang`].
struct Hanging {
    store: Arc<MemStore>,
    leases: Arc<Leases>,
    armed: Arc<AtomicBool>,
    began: Receiver<()>,
    go_on: SyncSender<()>,
}

impl Hanging {
    fn new() -> Hanging {
        let store = Arc::new(MemStore::new());
        let armed = Arc::new(AtomicBool::new(false));
        let (began_tx, began) = sync_channel(1);
        let (go_on, go_on_rx) = sync_channel(1);
        let slow = SlowStore {
            inner: store.clone(),
            putting: sync_channel(1).0,
            hang: Some(Hang {
                armed: armed.clone(),
                began: began_tx,
                go_on: Mutex::new(go_on_rx),
            }),
        };
        Hanging {
            leases: Arc::new(Leases::new(testkit::cfg(), Arc::new(slow), "h_00".into())),
            store,
            armed,
            began,
            go_on,
        }
    }

    /// Runs `f` until its request hangs.
    fn hang<T: Send + 'static>(&self, f: impl FnOnce(&Arc<Leases>) -> T + Send + 'static) -> JoinHandle<T> {
        self.armed.store(true, Ordering::SeqCst);
        let t = self.start(f);
        self.began.recv().unwrap();
        t
    }

    fn start<T: Send + 'static>(&self, f: impl FnOnce(&Arc<Leases>) -> T + Send + 'static) -> JoinHandle<T> {
        let l = self.leases.clone();
        std::thread::spawn(move || f(&l))
    }

    fn go_on(&self) {
        self.go_on.send(()).unwrap();
    }

    /// Another snapshot's lease comes and goes, and the list answers. In a thread of its own, or a
    /// lock held too long would hang the test.
    fn others_carry_on(&self, held: &[&str]) {
        let (tx, rx) = sync_channel(1);
        self.start(move |l| {
            let g = l.acquire(OTHER).unwrap();
            let held = l.held();
            drop(g);
            tx.send(held).unwrap();
        });
        let got = rx.recv_timeout(Duration::from_secs(20));
        if got.is_err() {
            // The test fails now, and mustn't wait for its own leases then.
            self.go_on();
        }
        assert_eq!(got.expect("neither the other lease nor the list waits"), held);
    }
}

impl crate::remote::RangeGet for SlowStore {
    fn get_range(
        &self,
        key: &str,
        off: u64,
        len: u64,
    ) -> std::result::Result<Vec<u8>, crate::remote::StoreError> {
        self.inner.get_range(key, off, len)
    }
}

impl ObjectStore for SlowStore {
    fn get(&self, key: &str) -> std::result::Result<Vec<u8>, crate::remote::StoreError> {
        self.inner.get(key)
    }
    fn get_to(
        &self,
        key: &str,
        dst: &mut dyn std::io::Write,
    ) -> std::result::Result<u64, crate::remote::StoreError> {
        self.inner.get_to(key, dst)
    }
    fn put(
        &self,
        key: &str,
        body: &mut dyn std::io::Read,
        len: u64,
        sha256: &crate::digest::Sha256Hex,
    ) -> std::result::Result<(), crate::remote::StoreError> {
        self.pass(key);
        let _ = self.putting.try_send(());
        std::thread::sleep(Duration::from_millis(150));
        self.inner.put(key, body, len, sha256)
    }
    fn head(&self, key: &str) -> std::result::Result<Option<u64>, crate::remote::StoreError> {
        self.inner.head(key)
    }
    fn delete(&self, key: &str) -> std::result::Result<(), crate::remote::StoreError> {
        self.pass(key);
        self.inner.delete(key)
    }
    fn list(
        &self,
        prefix: &str,
    ) -> std::result::Result<Vec<crate::remote::ObjectInfo>, crate::remote::StoreError> {
        self.inner.list(prefix)
    }
}

#[test]
fn a_release_during_a_renewal_leaves_no_lease_behind() {
    let inner = Arc::new(MemStore::new());
    let (tx, rx) = sync_channel(8);
    let slow = SlowStore {
        inner: inner.clone(),
        putting: tx,
        hang: None,
    };
    let l = Arc::new(Leases::new(testkit::cfg(), Arc::new(slow), "h_00".into()));
    let g = l.acquire(SNAP).unwrap();
    rx.recv().unwrap();
    let renewer = {
        let l = l.clone();
        std::thread::spawn(move || l.renew())
    };
    // The renewal's PUT is in flight: the release waits for it, then deletes.
    rx.recv().unwrap();
    drop(g);
    assert_eq!(renewer.join().unwrap(), 1);
    assert_eq!(inner.head(&key("h_00")).unwrap(), None, "no lease nobody holds");
    assert!(l.held().is_empty());
    // Released before the renewal: nothing to rewrite.
    assert_eq!(l.renew(), 0);
    assert_eq!(inner.head(&key("h_00")).unwrap(), None);
}

#[test]
fn a_store_that_hangs_holds_up_no_other_snapshots_servers() {
    let h = Hanging::new();
    let taking = h.hang(|l| l.acquire(SNAP).unwrap());
    h.others_carry_on(&[SNAP, OTHER]);
    h.go_on();
    let g = taking.join().unwrap();

    let renewing = h.hang(|l| l.renew());
    h.others_carry_on(&[SNAP, OTHER]);
    h.go_on();
    assert_eq!(renewing.join().unwrap(), 1);

    let giving_back = h.hang(move |_| drop(g));
    h.others_carry_on(&[OTHER]);
    // A new holder of the same one waits for the DELETE, then writes it again.
    let again = h.start(|l| l.acquire(SNAP).unwrap());
    std::thread::sleep(Duration::from_millis(100));
    assert!(!again.is_finished());
    h.go_on();
    giving_back.join().unwrap();
    let g = again.join().unwrap();
    assert!(h.store.object(&key("h_00")).is_some());
    // And its own release still finds it.
    drop(g);
    assert!(h.store.keys().is_empty());
    assert!(h.leases.guard().is_empty());
}

/// A server that waits for its lease while everything is given back doesn't get one: nobody would
/// be left to delete it.
#[test]
fn a_lease_waited_for_past_the_shutdown_isnt_written() {
    let h = Hanging::new();
    let g = h.leases.acquire(SNAP).unwrap();
    let giving_back = h.hang(move |_| drop(g));
    let late = h.start(|l| l.acquire(SNAP).map(drop));
    while h.leases.held().is_empty() {
        std::thread::yield_now();
    }
    let all = h.start(|l| l.release_all());
    while !h.leases.held().is_empty() {
        std::thread::yield_now();
    }
    h.go_on();
    giving_back.join().unwrap();
    all.join().unwrap();
    let e = late.join().unwrap().unwrap_err();
    assert_eq!(e.code(), ErrorCode::DaemonUnreachable);
    assert!(h.store.keys().is_empty(), "no lease nobody holds");
    assert!(h.leases.guard().is_empty());
}
