use super::*;
use crate::manifest::Manifest;

fn touch(p: &Path, bytes: usize) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, vec![0u8; bytes]).unwrap();
}

/// A ready snapshot `id` whose hot tier (tmpfs) holds `bytes` of its 4096-byte memory.
fn snapshot(store: &Store, id: &str, hot_bytes: usize) -> Manifest {
    let mut m = crate::manifest::tests::sample_in(store);
    m.id = id.into();
    m.artifacts.mem.bytes = 4096;
    let hot = store.hot_path(&HotKind::Tmpfs, id);
    touch(&hot, hot_bytes);
    let h = m.artifacts.mem.tiers.hot.as_mut().unwrap();
    h.kind = HotKind::Tmpfs;
    h.path = hot.to_string_lossy().into_owned();
    std::fs::create_dir_all(store.snapshot_dir(id)).unwrap();
    snapshots::write_manifest(store, &m).unwrap();
    m
}

const A: &str = "snp_01JQ7Z0000000000000000000A";
const B: &str = "snp_01JQ7Z0000000000000000000B";
const C: &str = "snp_01JQ7Z0000000000000000000C";
const D: &str = "snp_01JQ7Z0000000000000000000D";

#[test]
fn the_sweep_removes_what_interrupted_work_left_and_keeps_ready_hot_tiers() {
    let d = tempfile::tempdir().unwrap();
    let store = Store::new(&d.path().join("home"), &d.path().join("run"));
    assert_eq!(run(&store), Swept::default(), "an empty store");

    // Staging of both kinds.
    touch(&store.shm_staging("op_1").join("mem"), 1);
    touch(&store.dump_staging("op_4").join("mem"), 1);
    touch(&store.snapshot_staging("op_2").join("manifest.json"), 1);
    // Scratch: a bake's image, temp siblings in images, blobs and a snapshot dir; real files
    // beside them stay.
    touch(&store.image_tmp("op_3"), 1);
    touch(&store.images_dir().join(".x.ext4.1-0.tmp"), 1);
    touch(&store.images_dir().join("sha256-keep.ext4"), 1);
    touch(&store.blobs_dir().join(".blob.1-0.tmp"), 1);
    touch(&store.blobs_dir().join("keep"), 1);
    touch(&store.sha512_index_dir().join(".entry.1-0.tmp"), 1);
    touch(&store.sha512_index_dir().join("keep"), 1);
    touch(&store.sha1_index_dir().join(".entry.1-0.tmp"), 1);
    touch(&store.servers_index_dir().join(".entry.1-0.tmp"), 1);
    touch(&store.servers_index_dir().join("keep"), 1);
    let a = snapshot(&store, A, 4096);
    touch(&store.snapshot_dir(A).join(".mem.chunks.1-0.tmp"), 1);
    // An older daemon's pre-warm record names B (A has a record of its own already): carried
    // over to B at its time, then gone.
    snapshots::mark_restored(&store, A);
    let a_restored = snapshots::last_restored(&store, A);
    let legacy = store.home.join(LEGACY_LAST_USED);
    std::fs::write(&legacy, format!("{B}\n")).unwrap();
    let then = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    std::fs::File::options()
        .write(true)
        .open(&legacy)
        .unwrap()
        .set_modified(then)
        .unwrap();
    // Hot files: A's is kept; B's is the wrong size; C has no manifest; a file of the other
    // kind for A is an orphan; D's manifest is from a newer Propel, so its files stay.
    snapshot(&store, B, 100);
    touch(&store.hot_path(&HotKind::Tmpfs, C), 1);
    touch(&store.hot_path(&HotKind::Hugetlbfs, A), 1);
    std::fs::create_dir_all(store.snapshot_dir(D)).unwrap();
    let mut newer = serde_json::to_value(crate::manifest::tests::sample()).unwrap();
    newer["schema"] = serde_json::json!("propel.snapshot/v99");
    newer["id"] = serde_json::json!(D);
    std::fs::write(
        store.snapshot_dir(D).join(store::MANIFEST),
        serde_json::to_vec(&newer).unwrap(),
    )
    .unwrap();
    touch(&store.hot_path(&HotKind::Hugetlbfs, D), 1);
    // A failed snapshot's hot file goes too.
    let mut failed = snapshot(&store, "snp_01JQ7Z0000000000000000000E", 4096);
    failed.state = SnapshotState::Invalid;
    snapshots::write_manifest(&store, &failed).unwrap();

    let s = run(&store);
    assert_eq!(
        s,
        Swept {
            staging: 3,
            scratch: 8,
            hot_files: 4,
        }
    );
    assert!(Path::new(&a.artifacts.mem.tiers.hot.as_ref().unwrap().path).exists());
    assert!(store.hot_path(&HotKind::Hugetlbfs, D).exists());
    assert!(store.images_dir().join("sha256-keep.ext4").exists());
    assert!(store.blobs_dir().join("keep").exists());
    assert!(store.sha512_index_dir().join("keep").exists());
    assert!(store.servers_index_dir().join("keep").exists());
    assert!(store.snapshot_dir(A).join(store::MANIFEST).exists());
    assert_eq!(snapshots::last_restored(&store, A), a_restored);
    assert_eq!(
        snapshots::last_restored(&store, B),
        Some(jiff::Timestamp::try_from(then).unwrap())
    );
    assert!(!legacy.exists());
    assert_eq!(run(&store), Swept::default(), "idempotent");
}

/// The memory of all of these was in RAM when the machine went off.
#[test]
fn checkpoints_that_lost_their_memory_go_as_a_whole() {
    let d = tempfile::tempdir().unwrap();
    let store = Store::new(&d.path().join("home"), &d.path().join("run"));
    let make = |id: &str, checkpoint: bool, pending: bool, hot: bool| {
        let mut m = snapshot(&store, id, 4096);
        if checkpoint {
            m.extra.insert(
                crate::checkpoint::LINEAGE.into(),
                serde_json::json!({"kind": "checkpoint"}),
            );
        }
        if pending {
            snapshots::mark_disk_pending(&mut m);
        }
        snapshots::write_manifest(&store, &m).unwrap();
        if !hot {
            std::fs::remove_file(&m.artifacts.mem.tiers.hot.unwrap().path).unwrap();
        }
    };
    make(A, true, true, false);
    make(B, true, true, true); // the daemon only started again
    make(C, true, false, false); // its copy was done
    make(D, false, true, false); // a build: `rebuild_stale` makes it again
    run(&store);
    let left: Vec<String> = snapshots::list(&store)
        .unwrap()
        .into_iter()
        .map(|e| e.id)
        .collect();
    assert_eq!(left, [B, C, D]);
    assert!(!store.snapshot_dir(A).exists());
}
