use super::*;
use crate::remote::mem::MemStore;
use crate::remote::testkit::{self, ID};
use propel_proto::ErrorCode;

fn no() -> AtomicBool {
    AtomicBool::new(false)
}

#[test]
fn pushes_every_object_manifest_last_and_records_the_remote_tier() {
    let (_d, s) = testkit::store();
    let local = testkit::commit(&s);
    let m = MemStore::new();
    let cfg = testkit::cfg();
    let (now, r) = push(&s, &cfg, &m, ID, &no()).unwrap();
    let prefix = snapshot_prefix(&cfg, &local.fingerprint_hash, ID);
    assert_eq!(r.key_prefix, prefix);
    assert_eq!(
        r.uploaded,
        [
            "vmstate",
            "mem.index.json",
            "mem.chunks",
            "boot.log",
            "mem.first.json",
            "manifest.json"
        ]
    );
    assert!(!r.already && r.skipped.is_empty() && r.bytes > 0);
    let puts: Vec<String> = m
        .log()
        .into_iter()
        .filter(|l| l.method == "PUT")
        .map(|l| l.key)
        .collect();
    assert_eq!(
        puts.last().unwrap(),
        &format!("{prefix}/manifest.json"),
        "the manifest last"
    );

    let tier = now.artifacts.mem.tiers.remote.clone().unwrap();
    assert_eq!(tier.state, RemoteTierState::Ready);
    assert_eq!(tier.store, "https://objects.example.com/bkt");
    assert_eq!(tier.key_prefix, prefix);
    assert_eq!(
        tier.index_sha256,
        local.artifacts.mem.tiers.disk.as_ref().unwrap().index_sha256
    );
    let chunks = m.object(&format!("{prefix}/mem.chunks")).unwrap();
    assert_eq!(tier.chunks_sha256, Sha256Hex::of(&chunks));
    assert_eq!(tier.bytes, chunks.len() as u64);
    assert!(!tier.public);
    // Committed locally: the disk tier stays, the remote one is added.
    let reloaded = snapshots::load(&s, ID).unwrap();
    assert_eq!(reloaded, now);
    assert!(snapshots::disk_ready(&reloaded));
    assert!(pushed_to(&reloaded, &cfg));

    // The remote manifest: the remote tier only, and a valid manifest (fingerprint intact).
    let rm = Manifest::from_json(&m.object(&format!("{prefix}/manifest.json")).unwrap()).unwrap();
    assert_eq!(rm.artifacts.mem.tiers.hot, None);
    assert_eq!(rm.artifacts.mem.tiers.disk, None);
    assert_eq!(rm.artifacts.mem.tiers.remote, Some(tier));
    assert_eq!(rm.fingerprint_hash, local.fingerprint_hash);
}

#[test]
fn a_second_push_sends_nothing() {
    let (_d, s) = testkit::store();
    testkit::commit(&s);
    let m = MemStore::new();
    push(&s, &testkit::cfg(), &m, ID, &no()).unwrap();
    m.clear_log();
    let (_, r) = push(&s, &testkit::cfg(), &m, ID, &no()).unwrap();
    assert!(r.already && r.uploaded.is_empty());
    assert!(m.log().is_empty());
}

#[test]
fn an_interrupted_push_resumes_and_never_overwrites() {
    let (_d, s) = testkit::store();
    testkit::commit(&s);
    let m = MemStore::new();
    let cfg = testkit::cfg();
    // An earlier push uploaded the first two objects, then stopped.
    let local = snapshots::load(&s, ID).unwrap();
    let prefix = snapshot_prefix(&cfg, &local.fingerprint_hash, ID);
    let dir = s.snapshot_dir(ID);
    for name in ["vmstate", "mem.index.json"] {
        super::super::put_bytes(
            &m,
            &format!("{prefix}/{name}"),
            &std::fs::read(dir.join(name)).unwrap(),
        )
        .unwrap();
    }
    m.clear_log();
    let (_, r) = push(&s, &cfg, &m, ID, &no()).unwrap();
    assert_eq!(r.skipped, ["vmstate", "mem.index.json"]);
    assert_eq!(
        r.uploaded,
        ["mem.chunks", "boot.log", "mem.first.json", "manifest.json"]
    );
    assert!(
        !m.log()
            .iter()
            .any(|l| l.method == "PUT" && l.key.ends_with("/vmstate"))
    );
}

#[test]
fn an_object_of_another_size_is_never_overwritten() {
    let (_d, s) = testkit::store();
    let local = testkit::commit(&s);
    let m = MemStore::new();
    let cfg = testkit::cfg();
    let prefix = snapshot_prefix(&cfg, &local.fingerprint_hash, ID);
    super::super::put_bytes(&m, &format!("{prefix}/vmstate"), b"someone else's").unwrap();
    let e = push(&s, &cfg, &m, ID, &no()).unwrap_err();
    assert_eq!(e.code(), ErrorCode::InvalidArgument, "no retry can succeed");
    assert!(e.to_string().contains("never overwritten"), "{e}");
    assert_eq!(m.object(&format!("{prefix}/vmstate")).unwrap(), b"someone else's");
    assert!(
        snapshots::load(&s, ID)
            .unwrap()
            .artifacts
            .mem
            .tiers
            .remote
            .is_none(),
        "nothing recorded"
    );
}

#[test]
fn a_remote_manifest_already_there_is_adopted_only_if_it_is_this_snapshot() {
    let (_d, s) = testkit::store();
    testkit::commit(&s);
    let (_d2, other) = testkit::store();
    testkit::commit(&other);
    let m = MemStore::new();
    let cfg = testkit::cfg();
    // Another host pushed the same snapshot: this one records it, uploading nothing.
    push(&other, &cfg, &m, ID, &no()).unwrap();
    m.clear_log();
    let (now, r) = push(&s, &cfg, &m, ID, &no()).unwrap();
    assert_eq!(r.skipped, ["manifest.json"]);
    assert!(r.uploaded.is_empty());
    assert!(!m.log().iter().any(|l| l.method == "PUT"));
    assert!(pushed_to(&now, &cfg));

    // A manifest there that describes something else: refused.
    let (_d3, third) = testkit::store();
    let mut changed = testkit::commit(&third);
    changed.artifacts.vmstate.sha256 = Sha256Hex([9; 32]);
    snapshots::write_manifest(&third, &changed).unwrap();
    let e = push(&third, &cfg, &m, ID, &no()).unwrap_err();
    assert!(e.to_string().contains("different snapshot"), "{e}");
}

#[test]
fn store_failures_are_remote_store_failed_and_leave_the_snapshot_local() {
    let (_d, s) = testkit::store();
    testkit::commit(&s);
    let m = MemStore::new();
    m.set_outage(true);
    let e = push(&s, &testkit::cfg(), &m, ID, &no()).unwrap_err();
    assert_eq!(e.code(), ErrorCode::RemoteStoreFailed);
    assert!(e.to_string().contains("checking the remote manifest"), "{e}");
    m.set_outage(false);
    m.refuse_puts(Some(503));
    let e = push(&s, &testkit::cfg(), &m, ID, &no()).unwrap_err();
    assert!(e.to_string().contains("uploading vmstate"), "{e}");
    assert!(
        snapshots::load(&s, ID)
            .unwrap()
            .artifacts
            .mem
            .tiers
            .remote
            .is_none()
    );
    m.refuse_puts(None);
    push(&s, &testkit::cfg(), &m, ID, &no()).unwrap();
}

#[test]
fn only_a_ready_disk_tier_is_pushed() {
    let (_d, s) = testkit::store();
    let mut local = testkit::commit(&s);
    snapshots::mark_disk_pending(&mut local);
    snapshots::write_manifest(&s, &local).unwrap();
    let m = MemStore::new();
    let e = push(&s, &testkit::cfg(), &m, ID, &no()).unwrap_err();
    assert!(e.to_string().contains("still being written"), "{e}");
    local.artifacts.mem.tiers.disk = None;
    snapshots::write_manifest(&s, &local).unwrap();
    let e = push(&s, &testkit::cfg(), &m, ID, &no()).unwrap_err();
    assert!(e.to_string().contains("no ready disk tier"), "{e}");
    assert_eq!(e.code(), ErrorCode::InvalidArgument);
    assert!(m.keys().is_empty());
    let e = push(&s, &testkit::cfg(), &m, "snp_01JF7Q3XKZ8T2M4N6P8R0S2V4X", &no()).unwrap_err();
    assert_eq!(e.code(), ErrorCode::NotFound);
}

#[test]
fn a_snapshot_pushes_without_the_optional_files_it_lacks() {
    let (_d, s) = testkit::store();
    testkit::commit(&s);
    for (name, _) in crate::remote::OPTIONAL {
        std::fs::remove_file(s.snapshot_dir(ID).join(name)).unwrap();
    }
    let (_, r) = push(&s, &testkit::cfg(), &MemStore::new(), ID, &no()).unwrap();
    assert_eq!(
        r.uploaded,
        ["vmstate", "mem.index.json", "mem.chunks", "manifest.json"]
    );
    // Any other file missing is an error.
    let (_d, s) = testkit::store();
    testkit::commit(&s);
    std::fs::remove_file(s.snapshot_dir(ID).join(store::VMSTATE)).unwrap();
    let e = push(&s, &testkit::cfg(), &MemStore::new(), ID, &no()).unwrap_err();
    assert_eq!(e.code(), ErrorCode::Internal, "{e}");
}

#[test]
fn an_optional_object_of_another_size_stays_and_doesnt_refuse_the_push() {
    let (_d, s) = testkit::store();
    let local = testkit::commit(&s);
    let m = MemStore::new();
    let cfg = testkit::cfg();
    let prefix = snapshot_prefix(&cfg, &local.fingerprint_hash, ID);
    let first = format!("{prefix}/mem.first.json");
    super::super::put_bytes(&m, &first, b"{}").unwrap();
    let (now, r) = push(&s, &cfg, &m, ID, &no()).unwrap();
    assert_eq!(r.skipped, ["mem.first.json"]);
    assert_eq!(m.object(&first).unwrap(), b"{}", "never overwritten");
    assert!(pushed_to(&now, &cfg));
}

#[test]
fn a_cancelled_push_stops_between_objects() {
    let (_d, s) = testkit::store();
    testkit::commit(&s);
    let m = MemStore::new();
    let e = push(&s, &testkit::cfg(), &m, ID, &AtomicBool::new(true)).unwrap_err();
    assert!(e.to_string().contains("cancelled"), "{e}");
    assert!(m.keys().is_empty());
}

/// A store that runs `on_put` when `mem.chunks` is uploaded (after reading part of it), and `on_head` when
/// it is asked for `mem.first.json`.
type Hook = Box<dyn Fn(&MemStore) + Send + Sync>;

struct Hooked {
    inner: MemStore,
    on_put: Hook,
    on_head: Hook,
}

impl std::fmt::Debug for Hooked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hooked").finish_non_exhaustive()
    }
}

impl crate::remote::RangeGet for Hooked {
    fn get_range(&self, key: &str, off: u64, len: u64) -> std::result::Result<Vec<u8>, StoreError> {
        self.inner.get_range(key, off, len)
    }
}

impl ObjectStore for Hooked {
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
        sha256: &Sha256Hex,
    ) -> std::result::Result<(), StoreError> {
        if key.ends_with("/mem.chunks") {
            let mut first = [0u8; 1];
            body.read_exact(&mut first).unwrap();
            (self.on_put)(&self.inner);
            let mut rest = Vec::new();
            body.read_to_end(&mut rest).map_err(|e| StoreError::Transport {
                key: key.into(),
                message: e.to_string(),
            })?;
            let mut all = first.to_vec();
            all.extend(rest);
            return self.inner.put(key, &mut &all[..], len, sha256);
        }
        self.inner.put(key, body, len, sha256)
    }
    fn head(&self, key: &str) -> std::result::Result<Option<u64>, StoreError> {
        if key.ends_with("/mem.first.json") {
            (self.on_head)(&self.inner);
        }
        self.inner.head(key)
    }
    fn delete(&self, key: &str) -> std::result::Result<(), StoreError> {
        self.inner.delete(key)
    }
    fn list(&self, prefix: &str) -> std::result::Result<Vec<crate::remote::ObjectInfo>, StoreError> {
        self.inner.list(prefix)
    }
}

/// The first server of a snapshot may replace a damaged list just then: what goes up is the one or the other.
#[test]
fn a_list_that_is_replaced_during_its_upload_doesnt_fail_the_push() {
    let (_d, s) = testkit::store();
    let local = testkit::commit(&s);
    let list = s.snapshot_dir(ID).join(crate::first::FILE);
    let before = std::fs::read(&list).unwrap();
    let store = Hooked {
        inner: MemStore::new(),
        on_put: Box::new(|_| {}),
        on_head: Box::new(move |_| crate::fsx::write_json_volatile(&list, &"another", 0o644).unwrap()),
    };
    push(&s, &testkit::cfg(), &store, ID, &no()).unwrap();
    let key = format!(
        "{}/mem.first.json",
        snapshot_prefix(&testkit::cfg(), &local.fingerprint_hash, ID)
    );
    assert_eq!(store.inner.object(&key).unwrap(), before);
}

#[test]
fn a_cancel_stops_a_push_inside_an_upload() {
    let (_d, s) = testkit::store();
    testkit::commit(&s);
    let cancel = std::sync::Arc::new(AtomicBool::new(false));
    let c = cancel.clone();
    let os = Hooked {
        inner: MemStore::new(),
        on_head: Box::new(|_| {}),
        on_put: Box::new(move |_: &MemStore| c.store(true, Ordering::SeqCst)),
    };
    let e = push(&s, &testkit::cfg(), &os, ID, &cancel).unwrap_err();
    assert!(e.to_string().contains("cancelled"), "{e}");
    assert!(
        !os.inner
            .keys()
            .iter()
            .any(|k| k.ends_with("/mem.chunks") || k.ends_with("/manifest.json")),
        "{:?}",
        os.inner.keys()
    );
}

#[test]
fn an_object_removed_during_the_push_fails_it_before_the_manifest() {
    let (_d, s) = testkit::store();
    testkit::commit(&s);
    // A remote prune takes the (old-looking) vmstate while mem.chunks uploads.
    let os = Hooked {
        inner: MemStore::new(),
        on_head: Box::new(|_| {}),
        on_put: Box::new(|m: &MemStore| {
            let k = m.keys().into_iter().find(|k| k.ends_with("/vmstate")).unwrap();
            m.delete(&k).unwrap();
        }),
    };
    let e = push(&s, &testkit::cfg(), &os, ID, &no()).unwrap_err();
    assert_eq!(e.code(), ErrorCode::RemoteStoreFailed, "a retry uploads it again");
    assert!(e.to_string().contains("went away"), "{e}");
    assert!(!os.inner.keys().iter().any(|k| k.ends_with("/manifest.json")));
    assert!(
        snapshots::load(&s, ID)
            .unwrap()
            .artifacts
            .mem
            .tiers
            .remote
            .is_none()
    );
    // The retry (the hook is harmless now: vmstate is gone already) re-uploads it.
    let os2 = MemStore::new();
    for k in os.inner.keys() {
        os2.insert(&k, &os.inner.object(&k).unwrap(), jiff::Timestamp::now());
    }
    let (_, r) = push(&s, &testkit::cfg(), &os2, ID, &no()).unwrap();
    assert!(r.uploaded.contains(&"vmstate".to_owned()), "{r:?}");
}

#[test]
fn a_public_snapshot_whose_publisher_wasnt_trusted_is_never_pushed() {
    let (_d, s) = testkit::store();
    let local = testkit::commit(&s);
    let cfg = testkit::cfg();
    // As a pull before trust existed left it: public, untrusted, so ineligible.
    let (mut pulled, _) = push(&s, &cfg, &MemStore::new(), ID, &no()).unwrap();
    let t = pulled.artifacts.mem.tiers.remote.as_mut().unwrap();
    t.store = "https://cdn.example.com".into();
    t.public = true;
    t.trusted = false;
    snapshots::write_manifest(&s, &pulled).unwrap();
    assert!(crate::eligibility::trust_reason(&pulled).is_some());

    // Pushed, its tier would become this store's own (`public: false`), restorable here and
    // pulled by id elsewhere with no --trust-publisher: refused, nothing sent or changed.
    let m = MemStore::new();
    let e = push(&s, &cfg, &m, ID, &no()).unwrap_err();
    assert_eq!(e.code(), ErrorCode::InvalidArgument);
    assert!(e.to_string().contains("--trust-publisher"), "{e}");
    assert!(m.log().iter().all(|l| l.method != "PUT"));
    assert_eq!(snapshots::load(&s, ID).unwrap(), pulled);
    // Trusted, it may be pushed.
    pulled.artifacts.mem.tiers.remote.as_mut().unwrap().trusted = true;
    snapshots::write_manifest(&s, &pulled).unwrap();
    assert!(push(&s, &cfg, &m, ID, &no()).is_ok());
    let _ = local;
}
