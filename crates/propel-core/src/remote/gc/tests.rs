use super::*;
use crate::remote::mem::MemStore;
use crate::remote::testkit;
use crate::remote::{lease, snapshot_prefix};
use crate::snapshots;
use std::sync::atomic::AtomicBool;

const A: &str = "snp_01JF7Q3XKZ8T2M4N6P8R0S2V4A";
const B: &str = "snp_01JF7Q3XKZ8T2M4N6P8R0S2V4B";

/// Pushes snapshot `id` (with `edit` applied to its manifest first) into `os`.
fn pushed(os: &MemStore, id: &str, edit: impl FnOnce(&mut Manifest)) -> String {
    let (_d, s) = testkit::store();
    let mut m = testkit::commit_as(&s, id);
    edit(&mut m);
    m.seal().unwrap();
    snapshots::write_manifest(&s, &m).unwrap();
    crate::remote::push::push(&s, &testkit::cfg(), os, id, &AtomicBool::new(false)).unwrap();
    snapshot_prefix(&testkit::cfg(), &m.fingerprint_hash, id)
}

fn now() -> Timestamp {
    // Before the fixture's expiry (2026-12-16).
    "2026-12-12T12:00:00Z".parse().unwrap()
}

fn pairs(l: &[RemotePruned]) -> Vec<(&str, &str)> {
    l.iter().map(|p| (p.id.as_str(), p.reason.as_str())).collect()
}

type Pairs<'a> = Vec<(&'a str, &'a str)>;

fn reasons(r: &RemotePruneResponse) -> (Pairs<'_>, Pairs<'_>) {
    (pairs(&r.removed), pairs(&r.kept))
}

#[test]
fn a_current_snapshot_is_kept_and_an_expired_one_goes_manifest_first() {
    let os = MemStore::new();
    pushed(&os, A, |_| {});
    let b = pushed(&os, B, |m| m.expires_at = "2026-12-01T00:00:00Z".parse().unwrap());
    os.clear_log();
    let r = prune(&testkit::cfg(), &os, &Known::default(), now(), false).unwrap();
    assert_eq!(reasons(&r), (vec![(B, "expired")], vec![(A, "current")]));
    assert!(r.removed[0].detail.as_deref().unwrap().contains("2026-12-01"));
    assert!(r.freed_bytes > 0 && r.freed_bytes == r.removed[0].bytes);
    let deletes: Vec<String> = os
        .log()
        .into_iter()
        .filter(|l| l.method == "DELETE")
        .map(|l| l.key)
        .collect();
    assert_eq!(deletes[0], format!("{b}/manifest.json"), "the manifest first");
    assert_eq!(deletes.len(), 6);
    assert!(os.keys().iter().all(|k| !k.contains(B)));
}

#[test]
fn a_dry_run_removes_nothing() {
    let os = MemStore::new();
    pushed(&os, B, |m| m.expires_at = "2026-12-01T00:00:00Z".parse().unwrap());
    let before = os.keys();
    let r = prune(&testkit::cfg(), &os, &Known::default(), now(), true).unwrap();
    assert!(r.dry_run);
    assert_eq!(reasons(&r).0, [(B, "expired")]);
    assert_eq!(os.keys(), before);
}

#[test]
fn an_unexpired_lease_keeps_even_an_expired_snapshot_and_names_its_hosts() {
    let os = MemStore::new();
    let cfg = testkit::cfg();
    pushed(&os, B, |m| m.expires_at = "2026-12-01T00:00:00Z".parse().unwrap());
    lease::put(&cfg, &os, B, "h_aa", now()).unwrap();
    let r = prune(&cfg, &os, &Known::default(), now(), false).unwrap();
    assert_eq!(reasons(&r).1, [(B, "leased")]);
    assert_eq!(r.kept[0].detail.as_deref(), Some("leased by h_aa"));
    // Once it lapses, the snapshot and its lease go.
    // (TTL, then the SKEW grace for another host's clock.)
    let later: Timestamp = "2026-12-12T12:11:00Z".parse().unwrap();
    let r = prune(&cfg, &os, &Known::default(), later, false).unwrap();
    assert_eq!(reasons(&r).0, [(B, "expired")]);
    assert!(os.keys().is_empty(), "{:?}", os.keys());
}

#[test]
fn a_committed_or_live_snapshot_is_kept() {
    let os = MemStore::new();
    pushed(&os, A, |m| m.expires_at = "2026-12-01T00:00:00Z".parse().unwrap());
    pushed(&os, B, |m| m.expires_at = "2026-12-01T00:00:00Z".parse().unwrap());
    let known = Known {
        committed: [A.to_owned()].into(),
        live: [B.to_owned()].into(),
        volumes: Default::default(),
    };
    let r = prune(&testkit::cfg(), &os, &known, now(), false).unwrap();
    assert_eq!(reasons(&r), (vec![], vec![(A, "committed"), (B, "live")]));
}

#[test]
fn a_hibernate_snapshot_its_known_volume_moved_past_is_superseded() {
    let os = MemStore::new();
    let durable = |m: &mut Manifest| {
        m.lifecycle = Lifecycle::Durable;
        m.fingerprint.disk_generation = Some(crate::manifest::DiskGeneration {
            volume_id: "vol_x".into(),
            generation: 3,
            extra: Default::default(),
        });
    };
    pushed(&os, A, durable);
    let known = |c: Option<&str>| Known {
        volumes: [("vol_x".to_owned(), c.map(str::to_owned))].into(),
        ..Known::default()
    };
    let r = prune(&testkit::cfg(), &os, &known(Some(B)), now(), true).unwrap();
    assert_eq!(reasons(&r).0, [(A, "superseded")]);
    assert!(
        r.removed[0].detail.as_deref().unwrap().contains("commits snp_"),
        "{r:?}"
    );
    let r = prune(&testkit::cfg(), &os, &known(None), now(), true).unwrap();
    assert!(
        r.removed[0]
            .detail
            .as_deref()
            .unwrap()
            .contains("no hibernate snapshot")
    );
    // The volume commits it, or isn't known here: kept.
    let r = prune(&testkit::cfg(), &os, &known(Some(A)), now(), true).unwrap();
    assert_eq!(reasons(&r).1, [(A, "current")]);
    let r = prune(&testkit::cfg(), &os, &Known::default(), now(), true).unwrap();
    assert_eq!(reasons(&r).1, [(A, "current")]);
}

#[test]
fn an_upload_without_its_manifest_goes_only_once_old() {
    let os = MemStore::new();
    let p = format!("pre/snapshots/sha256-{}/{A}", "ab".repeat(32));
    os.insert(
        &format!("{p}/vmstate"),
        b"v",
        "2026-12-12T11:30:00Z".parse().unwrap(),
    );
    let r = prune(&testkit::cfg(), &os, &Known::default(), now(), false).unwrap();
    assert_eq!(reasons(&r).1, [(A, "uploading")]);
    let r = prune(
        &testkit::cfg(),
        &os,
        &Known::default(),
        "2026-12-12T12:31:00Z".parse().unwrap(),
        false,
    )
    .unwrap();
    assert_eq!(reasons(&r).0, [(A, "incomplete")]);
    assert!(os.keys().is_empty());
}

#[test]
fn a_manifest_this_build_cant_read_is_never_removed() {
    let os = MemStore::new();
    let p = format!("pre/snapshots/sha256-{}/{A}", "ab".repeat(32));
    os.insert(
        &format!("{p}/manifest.json"),
        br#"{"schema":"propel.snapshot/v9","id":"x"}"#,
        now(),
    );
    let p2 = pushed(&os, B, |_| {});
    // B's manifest moved under another id's dir: its id doesn't match.
    let raw = os.object(&format!("{p2}/manifest.json")).unwrap();
    let c = format!(
        "pre/snapshots/sha256-{}/snp_01JF7Q3XKZ8T2M4N6P8R0S2V4C",
        "ab".repeat(32)
    );
    os.insert(&format!("{c}/manifest.json"), &raw, now());
    let r = prune(&testkit::cfg(), &os, &Known::default(), now(), false).unwrap();
    let kept = reasons(&r).1;
    assert!(
        kept.contains(&(A, "unknown")) && kept.contains(&("snp_01JF7Q3XKZ8T2M4N6P8R0S2V4C", "unknown")),
        "{kept:?}"
    );
    assert!(r.removed.is_empty());
}

#[test]
fn store_failures_end_the_prune() {
    let os = MemStore::new();
    pushed(&os, B, |m| m.expires_at = "2026-12-01T00:00:00Z".parse().unwrap());
    os.set_outage(true);
    let e = prune(&testkit::cfg(), &os, &Known::default(), now(), false).unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::RemoteStoreFailed);
    // The judging works, then a removal fails: remote_store_failed too, the manifest kept.
    os.set_outage(false);
    os.refuse_deletes(Some(403));
    let e = prune(&testkit::cfg(), &os, &Known::default(), now(), false).unwrap_err();
    assert!(e.to_string().contains("removing"), "{e}");
    assert_eq!(os.keys().len(), 6);
}

/// A store that writes a lease on `id` right after the first listing of its leases: a host
/// that starts paging from it (or pushing it) between the judgement and the deletes.
#[derive(Debug)]
struct LeasedMidway {
    inner: MemStore,
    id: &'static str,
    listed: std::sync::atomic::AtomicU32,
}

impl crate::remote::RangeGet for LeasedMidway {
    fn get_range(&self, key: &str, off: u64, len: u64) -> std::result::Result<Vec<u8>, StoreError> {
        self.inner.get_range(key, off, len)
    }
}

impl ObjectStore for LeasedMidway {
    fn get(&self, key: &str) -> std::result::Result<Vec<u8>, StoreError> {
        self.inner.get(key)
    }
    fn get_to(&self, key: &str, dst: &mut dyn std::io::Write) -> std::result::Result<u64, StoreError> {
        self.inner.get_to(key, dst)
    }
    fn put(
        &self,
        key: &str,
        body: &mut dyn std::io::Read,
        len: u64,
        sha256: &crate::digest::Sha256Hex,
    ) -> std::result::Result<(), StoreError> {
        self.inner.put(key, body, len, sha256)
    }
    fn head(&self, key: &str) -> std::result::Result<Option<u64>, StoreError> {
        self.inner.head(key)
    }
    fn delete(&self, key: &str) -> std::result::Result<(), StoreError> {
        self.inner.delete(key)
    }
    fn list(&self, prefix: &str) -> std::result::Result<Vec<crate::remote::ObjectInfo>, StoreError> {
        let out = self.inner.list(prefix);
        if prefix == lease_prefix(&testkit::cfg(), self.id)
            && self.listed.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0
        {
            lease::put(&testkit::cfg(), &self.inner, self.id, "h_late", now()).unwrap();
        }
        out
    }
}

#[test]
fn a_lease_taken_after_the_judgement_still_keeps_the_snapshot() {
    let os = LeasedMidway {
        inner: MemStore::new(),
        id: B,
        listed: Default::default(),
    };
    pushed(&os.inner, B, |m| {
        m.expires_at = "2026-12-01T00:00:00Z".parse().unwrap()
    });
    let before = os.inner.keys();
    let r = prune(&testkit::cfg(), &os, &Known::default(), now(), false).unwrap();
    assert_eq!(reasons(&r), (vec![], vec![(B, "leased")]));
    assert_eq!(r.kept[0].detail.as_deref(), Some("leased by h_late"));
    assert!(
        before.iter().all(|k| os.inner.object(k).is_some()),
        "nothing removed"
    );
}
