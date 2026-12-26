use super::hot::{HotEnv, PAGE, PlainDirs};
use super::*;
use crate::digest::Digest;
use crate::manifest::{Arch, FileDigest, ImageRef, ImageRole};
use propel_proto::ErrorCode;
use std::cell::RefCell;
use std::io::Write as _;

/// [`super::prune`] with no grace unless the request names one: fixtures are written now, while
/// [`now`] is a fixed earlier date (the grace has its own tests).
fn prune(
    store: &Store,
    req: &PruneRequest,
    host: Option<&HostFacts>,
    now: Timestamp,
    env: &dyn HotEnv,
) -> Result<PruneReport> {
    let req = PruneRequest {
        grace_s: req.grace_s.or(Some(0)),
        ..req.clone()
    };
    super::prune(store, &req, host, now, false, env)
}

/// A store in a temp dir with one rootfs and one server image of known content.
pub(crate) struct Fx {
    _tmp: tempfile::TempDir,
    pub(crate) store: Store,
    rootfs: PathBuf,
}

impl Fx {
    pub(crate) fn new() -> Fx {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::new(&tmp.path().join("home"), &tmp.path().join("run"));
        // Where the store keeps the rootfs of the sample's `assets_hash`.
        let rootfs = crate::assets::AssetStore::new(&store.home)
            .rootfs(&crate::manifest::tests::sample().fingerprint.assets_hash);
        std::fs::create_dir_all(rootfs.parent().unwrap()).unwrap();
        std::fs::write(&rootfs, b"rootfs-bytes").unwrap();
        std::fs::create_dir_all(store.images_dir()).unwrap();
        Fx {
            _tmp: tmp,
            store,
            rootfs,
        }
    }

    /// Guest memory: data in pages 0 and 2, page 1 zero, a short non-zero tail page.
    fn memory(seed: u8) -> Vec<u8> {
        let mut v = vec![0u8; (3 * PAGE + 4096) as usize];
        for (i, b) in v[..PAGE as usize].iter_mut().enumerate() {
            *b = (i % 251) as u8 ^ seed;
        }
        v[(2 * PAGE + 17) as usize] = seed | 1;
        v[(3 * PAGE + 4095) as usize] = 7;
        v
    }

    /// Commits a ready snapshot (hot tier on tmpfs) the way a build does; returns its manifest.
    fn snapshot(&self, name: Option<&str>, recipe: u8, seed: u8) -> Manifest {
        let mut m = crate::manifest::tests::sample();
        // Distinct milliseconds, so ULID order is creation order.
        std::thread::sleep(std::time::Duration::from_millis(2));
        m.id = store::snapshot_id();
        let n = list(&self.store).unwrap().len() as i64;
        m.created_at += jiff::SignedDuration::from_secs(n);
        m.name = name.map(str::to_owned);
        m.fingerprint.recipe_hash = Digest([recipe; 32]);
        m.seal().unwrap();
        // A server image keyed by `recipe`, shared by snapshots of the same recipe.
        let key = Digest([recipe; 32]);
        let image = self.store.image(&key);
        if !image.exists() {
            std::fs::write(&image, [recipe; 64]).unwrap();
            std::fs::write(self.store.image_meta(&key), b"{}").unwrap();
        }
        m.artifacts.images = vec![
            img(ImageRole::Rootfs, &self.rootfs),
            img(ImageRole::Server, &image),
        ];
        // The recipe record, whose one artifact (the Paper jar) is a blob.
        let rdir = self.store.recipe_dir(&m.fingerprint.recipe_hash);
        std::fs::create_dir_all(&rdir).unwrap();
        let blob = Sha256Hex([recipe; 32]);
        std::fs::write(rdir.join(store::RECIPE_JSON), recipe_record(blob)).unwrap();
        std::fs::create_dir_all(self.store.blobs_dir()).unwrap();
        std::fs::write(self.store.blob(&blob), b"blob").unwrap();

        let op = store::op_id();
        let staging = self.store.snapshot_staging(&op);
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join(store::VMSTATE), b"vmstate").unwrap();
        m.artifacts.vmstate = FileDigest {
            sha256: Sha256Hex::of(b"vmstate"),
            bytes: 7,
            extra: Map::new(),
        };
        let mem = Fx::memory(seed);
        let shm = self.store.shm_staging(&op);
        std::fs::create_dir_all(&shm).unwrap();
        std::fs::write(shm.join("mem"), &mem).unwrap();
        let installed = hot::install(
            &PlainDirs,
            &HotKind::Tmpfs,
            hot::Dump::in_ram(&shm.join("mem")),
            &self.store.shm_hot(&m.id),
        )
        .unwrap();
        std::fs::remove_dir(&shm).unwrap();
        m.artifacts.mem.bytes = installed.bytes;
        m.artifacts.mem.nonzero_bytes = installed.nonzero_bytes;
        m.artifacts.mem.tiers.hot = Some(HotTier {
            kind: HotKind::Tmpfs,
            path: installed.path.to_string_lossy().into_owned(),
            extra: Map::new(),
        });
        m.artifacts.mem.tiers.disk = None;
        commit(&self.store, &staging, &m).unwrap();
        m
    }

    pub(crate) fn with_disk(&self, name: Option<&str>, recipe: u8, seed: u8) -> Manifest {
        let mut m = self.snapshot(name, recipe, seed);
        let hot = self.store.shm_hot(&m.id);
        write_disk_tier(&self.store, &mut m, &hot).unwrap();
        m
    }
}

/// A real `recipe.json`: a resolved recipe whose only artifact is a Paper jar of digest `jar`.
fn recipe_record(jar: Sha256Hex) -> Vec<u8> {
    let recipe =
        crate::recipe::Recipe::from_toml("[server]\ntype = \"paper@26.3#273\"\neula = true\n", None).unwrap();
    let res = crate::resolved::Resolution::paper(273, jar);
    ResolvedRecipe::new(&recipe, &res).unwrap().canonical_json()
}

fn img(role: ImageRole, p: &Path) -> ImageRef {
    let bytes = std::fs::read(p).unwrap();
    ImageRef {
        role,
        path: p.to_string_lossy().into_owned(),
        sha256: Sha256Hex::of(&bytes),
        bytes: bytes.len() as u64,
        extra: Map::new(),
    }
}

fn host_for(m: &Manifest) -> HostFacts {
    let f = &m.fingerprint;
    HostFacts {
        vmm: f.vmm.clone(),
        host_kernel: f.host_kernel.clone(),
        cpu_fingerprint: f.cpu_fingerprint,
        arch: Arch::X86_64,
        assets_hash: f.assets_hash,
    }
}

fn now() -> Timestamp {
    "2026-12-10T00:00:00Z".parse().unwrap()
}

/// Counts hot files created (their sizes) and releases (their kinds).
#[derive(Default)]
struct Counting {
    mounts: std::cell::Cell<u32>,
    created: RefCell<Vec<u64>>,
    released: RefCell<Vec<HotKind>>,
    refuse: bool,
    falls_back: bool,
}

impl HotEnv for Counting {
    fn falls_back(&self) -> bool {
        self.falls_back
    }
    fn mount(&self, _: &HotKind) -> Result<()> {
        self.mounts.set(self.mounts.get() + 1);
        Ok(())
    }
    fn check(&self, _: &HotKind) -> Result<()> {
        Ok(())
    }
    fn create(
        &self,
        kind: &HotKind,
        path: &Path,
        bytes: u64,
        _: &mut Option<hot::Hold>,
    ) -> Result<hot::HotFile> {
        assert!(self.mounts.get() > 0, "create before mount");
        if self.refuse {
            return Err(PropelError::CapacityExhausted {
                unit: "pages".into(),
                resource: "hugepages".into(),
                need: bytes,
                available: 0,
                retry_after_s: 1,
            });
        }
        self.created.borrow_mut().push(bytes);
        hot::HotFile::create(kind, path, bytes)
    }
    fn release(&self, kind: &HotKind, _: u64) {
        self.released.borrow_mut().push(kind.clone());
    }
}

#[test]
fn commit_makes_a_snapshot_visible_and_findable() {
    let fx = Fx::new();
    assert!(list(&fx.store).unwrap().is_empty(), "no snapshots dir yet");
    let a = fx.snapshot(Some("lp"), 1, 1);
    let b = fx.snapshot(Some("lp"), 1, 2);
    let c = fx.snapshot(None, 2, 3);
    let ids: Vec<String> = list(&fx.store).unwrap().into_iter().map(|e| e.id).collect();
    assert_eq!(ids, [a.id.clone(), b.id.clone(), c.id.clone()], "oldest first");
    assert!(!fx.store.snapshots_dir().join(store::STAGING).join("x").exists());

    assert_eq!(load(&fx.store, &a.id).unwrap(), a);
    assert_eq!(find(&fx.store, &a.id, None, now()).unwrap().id, a.id);
    assert_eq!(
        find(&fx.store, "lp", None, now()).unwrap().id,
        b.id,
        "a name finds the newest"
    );
    let prefix = &c.id[..24];
    assert_eq!(find(&fx.store, prefix, None, now()).unwrap().id, c.id);
    assert_eq!(
        find(&fx.store, &prefix.to_lowercase(), None, now()).unwrap().id,
        c.id
    );
    // `snp_` + 4 chars of a ULID timestamp is shared by all three.
    let e = find(&fx.store, &a.id[..8], None, now()).unwrap_err();
    assert_eq!(e.code(), ErrorCode::InvalidArgument, "{e}");
    assert!(e.to_string().contains("matches 3 snapshots"), "{e}");
    for missing in ["nope", "snp_ZZZZZZZZ", "snp_01JF7Q3XKZ8T2M4N6P8R0S2V4W", "../etc"] {
        assert_eq!(
            find(&fx.store, missing, None, now()).unwrap_err().code(),
            ErrorCode::NotFound
        );
    }
    assert_eq!(load(&fx.store, "../x").unwrap_err().code(), ErrorCode::NotFound);
}

#[test]
fn a_dir_without_a_valid_manifest_is_listed_as_broken_and_never_found() {
    let fx = Fx::new();
    let m = fx.snapshot(Some("lp"), 1, 1);
    // ULIDs only order across milliseconds; within one the random part decides.
    std::thread::sleep(std::time::Duration::from_millis(2));
    let torn = store::snapshot_id();
    std::fs::create_dir_all(fx.store.snapshot_dir(&torn)).unwrap();
    std::fs::create_dir_all(fx.store.snapshots_dir().join("not-a-snapshot")).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2));
    let mut tampered = m.clone();
    tampered.id = store::snapshot_id();
    tampered.fingerprint.vcpus = 9; // fingerprint_hash no longer matches
    std::fs::create_dir_all(fx.store.snapshot_dir(&tampered.id)).unwrap();
    write_manifest(&fx.store, &tampered).unwrap();

    let entries = list(&fx.store).unwrap();
    assert_eq!(entries.len(), 3, "the non-id dir is ignored");
    assert!(matches!(
        entries[1].manifest,
        Err((Unusable::Missing, PropelError::NotFound { .. }))
    ));
    let (kind, err) = entries[2].manifest.as_ref().unwrap_err();
    assert_eq!(*kind, Unusable::Malformed);
    assert!(err.to_string().contains("fingerprint_hash"), "{err}");
    let rows = rows(&fx.store, Some(&host_for(&m)), now()).unwrap();
    assert_eq!(rows[1].state, "broken");
    assert_eq!(rows[1].error.as_deref(), Some("no manifest"));
    assert!(!rows[1].eligible);
    assert!(rows[2].error.as_deref().unwrap().contains("fingerprint_hash"));
    assert_eq!(find(&fx.store, "lp", None, now()).unwrap().id, m.id);
    assert!(load(&fx.store, &tampered.id).is_err());
}

#[test]
fn ls_rows_report_tiers_and_eligibility() {
    let fx = Fx::new();
    let m = fx.with_disk(Some("lp"), 1, 1);
    let r = &rows(&fx.store, Some(&host_for(&m)), now()).unwrap()[0];
    assert_eq!(r.id, m.id);
    assert_eq!(r.name.as_deref(), Some("lp"));
    assert_eq!(r.state, "ready");
    assert_eq!(r.server, "paper 26.3 #273");
    assert_eq!(r.memory_mib, 2048);
    assert_eq!(
        (r.hot, r.hot_kind.clone()),
        (HotState::Present, Some(HotKind::Tmpfs))
    );
    assert_eq!(r.disk, Some(DiskTierState::Ready));
    assert!(r.disk_bytes.unwrap() > 0);
    assert!(r.eligible && r.ineligible.is_empty());
    let late: Timestamp = "2027-01-01T00:00:00Z".parse().unwrap();
    let expired = &rows(&fx.store, Some(&host_for(&m)), late).unwrap()[0];
    assert!(!expired.eligible);
    assert_eq!(expired.ineligible, ["expires_at"]);
    let unknown = &rows(&fx.store, None, now()).unwrap()[0];
    assert!(!unknown.eligible);
    assert_eq!(unknown.ineligible, ["host"]);
    let v = serde_json::to_value(r).unwrap();
    assert_eq!(
        (v["hot_kind"].clone(), v["disk"].clone()),
        (serde_json::json!("tmpfs"), serde_json::json!("ready"))
    );
}

#[test]
fn the_disk_tier_skips_zero_pages_and_recommits_the_manifest() {
    let fx = Fx::new();
    let mut m = fx.snapshot(None, 1, 1);
    let hot = fx.store.shm_hot(&m.id);
    let r = write_disk_tier(&fx.store, &mut m, &hot).unwrap();
    assert_eq!((r.stored_pages, r.total_pages), (3, 4), "page 1 is all zero");
    assert!(r.bytes > 0 && r.bytes < m.artifacts.mem.nonzero_bytes);
    let on_disk = load(&fx.store, &m.id).unwrap();
    assert_eq!(on_disk, m);
    let d = on_disk.artifacts.mem.tiers.disk.clone().unwrap();
    assert_eq!(d.state, DiskTierState::Ready);
    assert_eq!(d.format, crate::chunks::FORMAT);
    assert_eq!(d.compression, crate::chunks::COMPRESSION);
    assert_eq!(d.page_bytes, PAGE);
    assert_eq!(d.bytes, r.bytes);
    let dir = fx.store.snapshot_dir(&m.id);
    let index = std::fs::read(dir.join(store::MEM_INDEX)).unwrap();
    assert_eq!(d.index_sha256, Sha256Hex::of(&index));
    assert_eq!(
        std::fs::metadata(dir.join(store::MEM_CHUNKS)).unwrap().len(),
        r.bytes
    );
    assert!(disk_ready(&on_disk));
    // No temp file is left behind.
    assert!(children(&dir).iter().all(|p| !is_temp(p)));

    // A memory file of the wrong size is refused and leaves no temp chunks.
    let short = fx.store.home.join("short");
    std::fs::write(&short, [1u8; 10]).unwrap();
    let e = write_disk_tier(&fx.store, &mut m, &short).unwrap_err();
    assert!(e.to_string().contains("the snapshot's memory is"), "{e}");
    assert!(children(&dir).iter().all(|p| !is_temp(p)));
    let e = write_disk_tier(&fx.store, &mut m, &fx.store.home.join("none")).unwrap_err();
    assert!(e.to_string().contains("none"), "{e}");
}

#[test]
fn warm_rehydrates_an_evicted_hot_tier_byte_for_byte() {
    let fx = Fx::new();
    let mut m = fx.with_disk(Some("lp"), 1, 5);
    let hot = fx.store.shm_hot(&m.id);
    let want = std::fs::read(&hot).unwrap();
    std::fs::remove_file(&hot).unwrap();
    assert_eq!(hot_state(&m), HotState::Missing);
    assert!(!is_lost(&m), "the disk tier can restore it");

    let env = Counting::default();
    let r = warm(
        &fx.store,
        &mut m,
        &HotKind::Tmpfs,
        &env,
        Verify::Full,
        &AtomicBool::new(false),
    )
    .unwrap();
    assert!(r.rehydrated);
    assert_eq!(r.verified_chunks, 3);
    assert!(r.timings_ms["warm"] >= 0.0 && r.timings_ms.contains_key("verify"));
    assert_eq!(r.hot.kind, HotKind::Tmpfs);
    assert_eq!(std::fs::read(&hot).unwrap(), want);
    assert_eq!(*env.created.borrow(), [want.len() as u64]);
    assert_eq!(hot_state(&m), HotState::Present);
    assert_eq!(load(&fx.store, &m.id).unwrap(), m);
    assert!(children(hot.parent().unwrap()).iter().all(|p| !is_temp(p)));

    // Warm again: already hot, so it only verifies.
    let r = warm(
        &fx.store,
        &mut m,
        &HotKind::Tmpfs,
        &env,
        Verify::Full,
        &AtomicBool::new(false),
    )
    .unwrap();
    assert!(!r.rehydrated);
    assert_eq!(r.verified_chunks, 3);
    assert!(r.timings_ms.contains_key("verify_chunks") && !r.timings_ms.contains_key("warm"));
    assert_eq!(env.created.borrow().len(), 1);
}

#[test]
fn warm_moves_a_recorded_hot_tier_of_another_kind() {
    let fx = Fx::new();
    let mut m = fx.with_disk(None, 1, 5);
    let tmpfs = fx.store.shm_hot(&m.id);
    // Recorded on hugetlbfs, where the file is gone; a stale tmpfs file of the wrong size.
    std::fs::write(&tmpfs, b"short").unwrap();
    let record = |m: &mut Manifest, p: &Path| {
        let mut rec = m.artifacts.mem.tiers.hot.clone().unwrap();
        rec.kind = HotKind::Hugetlbfs;
        rec.path = p.to_string_lossy().into_owned();
        m.artifacts.mem.tiers.hot = Some(rec);
    };
    let huge = fx.store.hugetlb_hot(&m.id);
    record(&mut m, &huge);
    let env = Counting::default();
    let r = warm(
        &fx.store,
        &mut m,
        &HotKind::Tmpfs,
        &env,
        Verify::Full,
        &AtomicBool::new(false),
    )
    .unwrap();
    assert!(r.rehydrated);
    assert_eq!(
        m.artifacts.mem.tiers.hot.as_ref().unwrap().path,
        tmpfs.to_string_lossy()
    );
    assert_eq!(std::fs::metadata(&tmpfs).unwrap().len(), m.artifacts.mem.bytes);

    // A recorded file outside the hot-tier dirs is never touched, whatever the manifest says.
    let outside = fx.store.run.join("elsewhere.mem");
    std::fs::write(&outside, b"x").unwrap();
    record(&mut m, &outside);
    std::fs::remove_file(&tmpfs).unwrap();
    assert!(
        warm(
            &fx.store,
            &mut m,
            &HotKind::Tmpfs,
            &env,
            Verify::Full,
            &AtomicBool::new(false)
        )
        .unwrap()
        .rehydrated
    );
    assert!(outside.exists(), "not a hot-tier path");
    assert!(env.released.borrow().is_empty());

    // A stale file in the other tier's dir is removed and its pages handed back.
    std::fs::create_dir_all(fx.store.hugetlbfs()).unwrap();
    std::fs::write(&huge, b"old").unwrap();
    record(&mut m, &huge);
    std::fs::remove_file(&tmpfs).unwrap();
    assert!(
        warm(
            &fx.store,
            &mut m,
            &HotKind::Tmpfs,
            &env,
            Verify::Full,
            &AtomicBool::new(false)
        )
        .unwrap()
        .rehydrated
    );
    assert!(!huge.exists());
    assert_eq!(*env.released.borrow(), [HotKind::Hugetlbfs]);
}

/// Spec IT-11: a corrupted chunk fails with `restore_failed` naming the chunk and its offset,
/// and leaves no partial hot file.
#[test]
fn warm_names_the_corrupt_chunk() {
    let fx = Fx::new();
    let mut m = fx.with_disk(None, 1, 5);
    let hot = fx.store.shm_hot(&m.id);
    std::fs::remove_file(&hot).unwrap();
    let dir = fx.store.snapshot_dir(&m.id);
    let index = ChunkIndex::from_json(&std::fs::read(dir.join(store::MEM_INDEX)).unwrap()).unwrap();
    let victim = &index.pages[1];
    let chunks = dir.join(store::MEM_CHUNKS);
    let mut bytes = std::fs::read(&chunks).unwrap();
    bytes[(victim.off + victim.len / 2) as usize] ^= 0xff;
    crate::fsx::chmod(&chunks, 0o644).unwrap();
    std::fs::write(&chunks, &bytes).unwrap();

    let env = Counting::default();
    let e = warm(
        &fx.store,
        &mut m,
        &HotKind::Tmpfs,
        &env,
        Verify::Full,
        &AtomicBool::new(false),
    )
    .unwrap_err();
    assert_eq!(e.code(), ErrorCode::RestoreFailed);
    let msg = e.to_string();
    assert!(
        msg.contains(&format!(
            "chunk {} (mem.chunks offset {})",
            victim.idx, victim.off
        )),
        "{msg}"
    );
    assert!(!hot.exists());
    assert!(children(hot.parent().unwrap()).is_empty(), "no partial hot file");
    assert_eq!(*env.released.borrow(), [HotKind::Tmpfs], "pages handed back");
    assert_eq!(load(&fx.store, &m.id).unwrap(), m, "manifest untouched");
}

#[test]
fn warm_refuses_what_it_cannot_trust() {
    let fx = Fx::new();
    // Memory-only and evicted: lost.
    let mut lost = fx.snapshot(None, 1, 1);
    std::fs::remove_file(fx.store.shm_hot(&lost.id)).unwrap();
    assert!(is_lost(&lost));
    let e = warm(
        &fx.store,
        &mut lost,
        &HotKind::Tmpfs,
        &PlainDirs,
        Verify::Full,
        &AtomicBool::new(false),
    )
    .unwrap_err();
    assert!(e.to_string().contains("memory-only"), "{e}");
    assert!(e.to_string().contains("propel-engine build --force"), "{e}");

    // A tampered index.
    let mut m = fx.with_disk(None, 2, 1);
    std::fs::remove_file(fx.store.shm_hot(&m.id)).unwrap();
    let ix = fx.store.snapshot_dir(&m.id).join(store::MEM_INDEX);
    crate::fsx::chmod(&ix, 0o644).unwrap();
    std::fs::write(&ix, b"{}").unwrap();
    let e = warm(
        &fx.store,
        &mut m,
        &HotKind::Tmpfs,
        &PlainDirs,
        Verify::Full,
        &AtomicBool::new(false),
    )
    .unwrap_err();
    assert!(e.to_string().contains("the manifest says"), "{e}");
    // …or a missing one.
    std::fs::remove_file(&ix).unwrap();
    let e = warm(
        &fx.store,
        &mut m,
        &HotKind::Tmpfs,
        &PlainDirs,
        Verify::Full,
        &AtomicBool::new(false),
    )
    .unwrap_err();
    assert_eq!(e.code(), ErrorCode::RestoreFailed);
    // An index that matches the manifest but describes another size.
    let mut m2 = fx.with_disk(None, 3, 1);
    std::fs::remove_file(fx.store.shm_hot(&m2.id)).unwrap();
    m2.artifacts.mem.bytes += 1;
    let e = warm(
        &fx.store,
        &mut m2,
        &HotKind::Tmpfs,
        &PlainDirs,
        Verify::Full,
        &AtomicBool::new(false),
    )
    .unwrap_err();
    assert!(e.to_string().contains("describes"), "{e}");
    m2.artifacts.mem.bytes -= 1;
    // Missing chunks file.
    std::fs::remove_file(fx.store.snapshot_dir(&m2.id).join(store::MEM_CHUNKS)).unwrap();
    let e = warm(
        &fx.store,
        &mut m2,
        &HotKind::Tmpfs,
        &PlainDirs,
        Verify::Full,
        &AtomicBool::new(false),
    )
    .unwrap_err();
    assert!(e.to_string().contains(store::MEM_CHUNKS), "{e}");

    // A capacity refusal surfaces as-is.
    let mut m3 = fx.with_disk(None, 4, 1);
    std::fs::remove_file(fx.store.shm_hot(&m3.id)).unwrap();
    let env = Counting {
        refuse: true,
        ..Default::default()
    };
    let e = warm(
        &fx.store,
        &mut m3,
        &HotKind::Tmpfs,
        &env,
        Verify::Full,
        &AtomicBool::new(false),
    )
    .unwrap_err();
    assert_eq!(e.code(), ErrorCode::CapacityExhausted);

    // A corrupted image fails the full verification, even when hot.
    let mut m4 = fx.with_disk(None, 5, 1);
    let server = m4.artifacts.images[1].path.clone();
    std::fs::write(&server, [0u8; 64]).unwrap();
    let e = warm(
        &fx.store,
        &mut m4,
        &HotKind::Tmpfs,
        &PlainDirs,
        Verify::Full,
        &AtomicBool::new(false),
    )
    .unwrap_err();
    assert!(e.to_string().contains("server image"), "{e}");
}

#[test]
fn the_verifier_lists_every_problem_and_hashes_each_file_once() {
    let fx = Fx::new();
    let m = fx.snapshot(None, 1, 1);
    let mut v = Verifier::default();
    assert!(v.files(&fx.store, &m).is_empty());
    let mut bad = m.clone();
    bad.artifacts.vmstate.bytes = 99;
    bad.artifacts.images[0].sha256 = Sha256Hex([0; 32]);
    bad.artifacts.images[1].path = "/nonexistent/server.ext4".into();
    let p = v.files(&fx.store, &bad);
    assert_eq!(p.len(), 3, "{p:?}");
    assert!(p[0].starts_with("vmstate") && p[0].contains("not 99"), "{}", p[0]);
    assert!(p[1].contains("rootfs image") && p[1].contains("the manifest says"));
    assert!(p[2].contains("/nonexistent/server.ext4"));
    // Cached by (path, digest, size): an already-checked file isn't read again.
    std::fs::write(&m.artifacts.images[0].path, b"rootfs-BYTES").unwrap();
    assert!(v.files(&fx.store, &m).is_empty());
    assert_eq!(Verifier::default().files(&fx.store, &m).len(), 1);

    // A gVisor snapshot's page index is checked too.
    let mut gv = fx.snapshot(None, 2, 1);
    let meta = fx.store.snapshot_dir(&gv.id).join(crate::gvisor::PAGES_META_IMG);
    std::fs::write(&meta, b"index").unwrap();
    gv.artifacts.set_pages_meta(&crate::manifest::FileDigest {
        sha256: Sha256Hex::of(b"index"),
        bytes: 5,
        extra: Default::default(),
    });
    assert!(Verifier::default().files(&fx.store, &gv).is_empty());
    std::fs::write(&meta, b"INDEX").unwrap();
    let p = Verifier::default().files(&fx.store, &gv);
    assert!(
        p.len() == 1 && p[0].starts_with("pages_meta") && p[0].contains("the manifest says"),
        "{p:?}"
    );
    std::fs::remove_file(&meta).unwrap();
    let p = Verifier::default().files(&fx.store, &gv);
    assert!(p.len() == 1 && p[0].starts_with("pages_meta"), "{p:?}");
}

#[test]
fn rm_removes_the_manifest_hot_file_and_dir() {
    let fx = Fx::new();
    let m = fx.with_disk(Some("lp"), 1, 1);
    let keep = fx.snapshot(Some("other"), 2, 1);
    let hot = fx.store.shm_hot(&m.id);
    let env = Counting::default();
    let (id, freed) = rm(&fx.store, "lp", None, &env).unwrap();
    assert_eq!(id, m.id);
    assert!(freed > m.artifacts.mem.bytes);
    assert!(!hot.exists() && !fx.store.snapshot_dir(&m.id).exists());
    assert_eq!(*env.released.borrow(), [HotKind::Tmpfs]);
    assert_eq!(
        rm(&fx.store, "lp", None, &env).unwrap_err().code(),
        ErrorCode::NotFound
    );
    assert_eq!(find(&fx.store, "other", None, now()).unwrap().id, keep.id);
    // A torn dir (no manifest) is removable by `remove`.
    let torn = store::snapshot_id();
    std::fs::create_dir_all(fx.store.snapshot_dir(&torn)).unwrap();
    remove(&fx.store, &torn, None, &env).unwrap();
    assert!(!fx.store.snapshot_dir(&torn).exists());
}

fn reasons(r: &PruneReport) -> Vec<(String, PruneReason)> {
    let mut v: Vec<_> = r.removed.iter().map(|p| (p.what.clone(), p.reason)).collect();
    v.sort();
    v
}

// prune runs in the Linux daemon (its report names `/`-separated paths, and Windows can't rename an open file).
#[cfg(unix)]
#[test]
fn prune_always_collects_leftovers_broken_lost_and_unreferenced() {
    let fx = Fx::new();
    let s = &fx.store;
    let live = fx.with_disk(Some("live"), 1, 1);
    let lost = fx.snapshot(Some("lost"), 2, 1);
    std::fs::remove_file(s.shm_hot(&lost.id)).unwrap();
    let mut invalid = fx.with_disk(Some("bad"), 3, 1);
    invalid.state = SnapshotState::Invalid;
    write_manifest(s, &invalid).unwrap();
    let torn = store::snapshot_id();
    std::fs::create_dir_all(s.snapshot_dir(&torn)).unwrap();
    std::fs::write(s.snapshot_dir(&torn).join(store::VMSTATE), b"x").unwrap();
    // Leftovers of interrupted operations.
    let staging = s.snapshot_staging("op_A");
    std::fs::create_dir_all(&staging).unwrap();
    std::fs::write(staging.join("vmstate"), b"12345").unwrap();
    std::fs::create_dir_all(s.shm_staging("op_B")).unwrap();
    std::fs::create_dir_all(s.dump_staging("op_D")).unwrap();
    std::fs::write(s.image_tmp("op_C"), b"scratch").unwrap();
    std::fs::write(s.blobs_dir().join(".blob.1-0.tmp"), b"t").unwrap();
    std::fs::write(s.snapshot_dir(&live.id).join(".manifest.json.1-0.tmp"), b"t").unwrap();
    // An orphan hot file and unreferenced store entries.
    std::fs::create_dir_all(s.hugetlbfs()).unwrap();
    std::fs::write(s.hugetlb_hot("snp_ORPHAN"), [1u8; 3]).unwrap();
    std::fs::write(s.image(&Digest([9; 32])), b"old image").unwrap();
    std::fs::write(s.images_dir().join("README"), b"not ours").unwrap();
    std::fs::write(s.blob(&Sha256Hex([9; 32])), b"old blob").unwrap();
    std::fs::write(s.blobs_dir().join("not-a-digest"), b"kept").unwrap();
    // The sha512 index: an entry for a blob that stays, one for a blob that goes, a torn one.
    let h512 = |d: u8| crate::digest::Sha512Hex([d; 64]);
    s.record_sha512(&h512(1), &Sha256Hex([1; 32]));
    s.record_sha512(&h512(9), &Sha256Hex([9; 32]));
    std::fs::write(s.sha512_index(&h512(8)), b"torn").unwrap();
    std::fs::write(s.sha512_index_dir().join(".x.1-0.tmp"), b"t").unwrap();
    // The sha1 index and the recorded server builds, alike.
    s.record_sha1(&[1; 20], &Sha256Hex([1; 32]));
    s.record_sha1(&[9; 20], &Sha256Hex([9; 32]));
    std::fs::write(s.sha1_index_dir().join(".x.1-0.tmp"), b"t").unwrap();
    std::fs::write(s.sha1_index_dir().join("not-a-digest"), b"kept").unwrap();
    let build = |n: u32, d: u8| {
        crate::lock::LockedServer::managed(
            crate::recipe::ServerType::Paper,
            "26.3",
            Some(n),
            "",
            Sha256Hex([d; 32]),
        )
    };
    for (n, d) in [(1, 1), (9, 9)] {
        crate::resolve::known::record(s, "https://fill.test/v3", &build(n, d));
    }
    std::fs::write(s.servers_index_dir().join("README"), b"not ours").unwrap();
    std::fs::write(s.servers_index_dir().join("paper+26.3+8"), b"torn").unwrap();
    std::fs::write(s.servers_index_dir().join(".y.1-0.tmp"), b"t").unwrap();
    std::fs::create_dir_all(s.recipe_dir(&Digest([9; 32]))).unwrap();

    // Dry run: everything is reported, nothing is touched.
    let env = Counting::default();
    let req = PruneRequest {
        dry_run: true,
        ..Default::default()
    };
    let dry = prune(s, &req, None, now(), &env).unwrap();
    assert!(dry.dry_run);
    assert!(staging.exists() && s.snapshot_dir(&lost.id).exists() && s.hugetlb_hot("snp_ORPHAN").exists());
    assert!(env.released.borrow().is_empty());

    let r = prune(s, &PruneRequest::default(), None, now(), &env).unwrap();
    assert_eq!(reasons(&r), reasons(&dry));
    assert_eq!(r.freed_bytes, dry.freed_bytes);
    assert_eq!(r.kept, std::slice::from_ref(&live.id));
    let h = |d: u8| Digest([d; 32]).hex();
    let mut want = vec![
        (torn.clone(), PruneReason::Broken),
        (lost.id.clone(), PruneReason::Lost),
        (invalid.id.clone(), PruneReason::Invalid),
        ("snapshots/.staging/op_A".to_owned(), PruneReason::Leftover),
        ("shm/staging/op_B".to_owned(), PruneReason::Leftover),
        ("dump/op_D".to_owned(), PruneReason::Leftover),
        ("images/.tmp-op_C.ext4".to_owned(), PruneReason::Leftover),
        ("blobs/sha256/.blob.1-0.tmp".to_owned(), PruneReason::Leftover),
        ("blobs/sha512/.x.1-0.tmp".to_owned(), PruneReason::Leftover),
        (format!("blobs/sha512/{}", h512(8)), PruneReason::Unreferenced),
        (format!("blobs/sha512/{}", h512(9)), PruneReason::Unreferenced),
        ("blobs/sha1/.x.1-0.tmp".to_owned(), PruneReason::Leftover),
        (
            format!("blobs/sha1/{}", hex::encode([9u8; 20])),
            PruneReason::Unreferenced,
        ),
        ("blobs/servers/.y.1-0.tmp".to_owned(), PruneReason::Leftover),
        ("blobs/servers/paper+26.3+8".to_owned(), PruneReason::Unreferenced),
        ("blobs/servers/paper+26.3+9".to_owned(), PruneReason::Unreferenced),
        (
            format!("snapshots/{}/.manifest.json.1-0.tmp", live.id),
            PruneReason::Leftover,
        ),
        ("hugetlbfs/snp_ORPHAN.mem".to_owned(), PruneReason::OrphanHot),
        (format!("images/sha256-{}.ext4", h(9)), PruneReason::Unreferenced),
        (format!("images/sha256-{}.ext4", h(2)), PruneReason::Unreferenced),
        (format!("images/sha256-{}.json", h(2)), PruneReason::Unreferenced),
        (format!("images/sha256-{}.ext4", h(3)), PruneReason::Unreferenced),
        (format!("images/sha256-{}.json", h(3)), PruneReason::Unreferenced),
        (format!("blobs/sha256/{}", h(9)), PruneReason::Unreferenced),
        (format!("blobs/sha256/{}", h(2)), PruneReason::Unreferenced),
        (format!("blobs/sha256/{}", h(3)), PruneReason::Unreferenced),
        (format!("recipes/sha256-{}", h(9)), PruneReason::Unreferenced),
        (format!("recipes/sha256-{}", h(2)), PruneReason::Unreferenced),
        (format!("recipes/sha256-{}", h(3)), PruneReason::Unreferenced),
    ];
    want.sort();
    assert_eq!(reasons(&r), want);
    assert_eq!(r.freed_bytes, r.removed.iter().map(|p| p.bytes).sum::<u64>());
    assert!(
        r.freed_bytes > invalid.artifacts.mem.bytes,
        "the invalid snapshot's hot file"
    );
    assert_eq!(r.to_api().removed.len(), want.len());

    // Everything listed is gone; what's live stays.
    for gone in [
        staging.clone(),
        s.shm_staging("op_B"),
        s.dump_staging("op_D"),
        s.image_tmp("op_C"),
        s.snapshot_dir(&torn),
        s.snapshot_dir(&lost.id),
        s.snapshot_dir(&invalid.id),
        s.shm_hot(&invalid.id),
        s.hugetlb_hot("snp_ORPHAN"),
        s.image(&Digest([9; 32])),
        s.blob(&Sha256Hex([9; 32])),
    ] {
        assert!(!gone.exists(), "{} survived", gone.display());
    }
    assert_eq!(find(s, "live", None, now()).unwrap(), live);
    assert!(s.shm_hot(&live.id).exists());
    assert!(s.image(&Digest([1; 32])).exists() && s.image_meta(&Digest([1; 32])).exists());
    assert!(s.blob(&Sha256Hex([1; 32])).exists());
    assert_eq!(s.lookup_sha512(&h512(1)), Some(Sha256Hex([1; 32])));
    assert_eq!(s.lookup_sha1(&[1; 20]), Some(Sha256Hex([1; 32])));
    assert!(s.sha1_index_dir().join("not-a-digest").exists());
    assert!(s.servers_index_dir().join("paper+26.3+1").exists());
    assert!(s.servers_index_dir().join("README").exists());
    assert!(s.recipe_dir(&Digest([1; 32])).exists());
    assert!(s.images_dir().join("README").exists());
    assert!(s.blobs_dir().join("not-a-digest").exists());
    // The invalid snapshot's and the orphan's hot files handed their pages back.
    let mut released = env.released.borrow().clone();
    released.sort_by_key(|k| k.to_string());
    assert_eq!(released, [HotKind::Hugetlbfs, HotKind::Tmpfs]);

    // A second prune finds nothing.
    let again = prune(s, &PruneRequest::default(), None, now(), &env).unwrap();
    assert!(again.removed.is_empty(), "{:?}", again.removed);
    assert_eq!(again.freed_bytes, 0);
}

// prune runs in the Linux daemon (its report names `/`-separated paths, and Windows can't rename an open file).
#[cfg(unix)]
#[test]
fn prune_flags_remove_expired_stale_superseded_and_corrupt() {
    let fx = Fx::new();
    let s = &fx.store;
    let a1 = fx.with_disk(Some("a"), 1, 1);
    let a2 = fx.with_disk(Some("a"), 1, 2);
    let a3 = fx.with_disk(Some("a"), 1, 3);
    let u1 = fx.with_disk(None, 2, 1);
    let u2 = fx.with_disk(None, 2, 2);
    let host = host_for(&a1);

    // Nothing without flags.
    let r = prune(s, &PruneRequest::default(), Some(&host), now(), &PlainDirs).unwrap();
    assert!(r.removed.is_empty(), "{:?}", r.removed);

    let req = PruneRequest {
        keep_last: Some(1),
        ..Default::default()
    };
    let r = prune(s, &req, Some(&host), now(), &PlainDirs).unwrap();
    let mut want = vec![
        (a1.id.clone(), PruneReason::Superseded),
        (a2.id.clone(), PruneReason::Superseded),
        (u1.id.clone(), PruneReason::Superseded),
    ];
    want.sort();
    assert_eq!(reasons(&r), want);
    assert_eq!(
        r.removed[0].detail.as_deref().map(|d| d.starts_with("name")),
        Some(true)
    );
    let mut kept = r.kept.clone();
    kept.sort();
    let mut want_kept = vec![a3.id.clone(), u2.id.clone()];
    want_kept.sort();
    assert_eq!(kept, want_kept);
    assert!(s.image(&Digest([1; 32])).exists(), "a3 still uses the image");

    // --verify catches a corrupt chunk; a corrupt image is caught first.
    let dir = s.snapshot_dir(&a3.id);
    let chunks = dir.join(store::MEM_CHUNKS);
    let mut b = std::fs::read(&chunks).unwrap();
    b[0] ^= 1;
    crate::fsx::chmod(&chunks, 0o644).unwrap();
    std::fs::write(&chunks, &b).unwrap();
    // (Stale ones kept: a tampered image of another size makes its snapshot stale too.)
    let req = PruneRequest {
        verify: true,
        dry_run: true,
        keep_stale: true,
        ..Default::default()
    };
    let r = prune(s, &req, Some(&host), now(), &PlainDirs).unwrap();
    let snaps: Vec<_> = reasons(&r)
        .into_iter()
        .filter(|(w, _)| w.starts_with("snp_"))
        .collect();
    assert_eq!(snaps, [(a3.id.clone(), PruneReason::Corrupt)]);
    assert!(
        r.removed.iter().any(|p| p.what.starts_with("images/")),
        "a3 was recipe 1's last user, so its image would go too"
    );
    let detail = |r: &PruneReport, id: &str| {
        r.removed
            .iter()
            .find(|p| p.what == id)
            .unwrap()
            .detail
            .clone()
            .unwrap()
    };
    assert!(detail(&r, &a3.id).contains("chunk 0"), "{:?}", r.removed);
    std::fs::write(&u2.artifacts.images[1].path, b"tampered").unwrap();
    let r = prune(s, &req, Some(&host), now(), &PlainDirs).unwrap();
    assert!(
        detail(&r, &u2.id).contains("server image"),
        "{}",
        detail(&r, &u2.id)
    );

    // Stale snapshots go by default (`--stale` only says so explicitly); it needs the host,
    // and with it a fingerprint mismatch is stale.
    let mut other = host.clone();
    other.cpu_fingerprint = Digest([0xee; 32]);
    let req = PruneRequest {
        dry_run: true,
        ..Default::default()
    };
    assert!(
        prune(s, &req, None, now(), &PlainDirs)
            .unwrap()
            .removed
            .is_empty()
    );
    // `--keep-stale` keeps them.
    let keep = PruneRequest {
        dry_run: true,
        ..PruneRequest::new(false, true)
    };
    let r = prune(s, &keep, Some(&other), now(), &PlainDirs).unwrap();
    assert!(
        r.removed.iter().all(|p| !p.what.starts_with("snp_")),
        "{:?}",
        r.removed
    );
    let explicit = PruneRequest {
        stale: Some(true),
        ..req.clone()
    };
    assert_eq!(
        prune(s, &explicit, Some(&other), now(), &PlainDirs)
            .unwrap()
            .removed,
        prune(s, &req, Some(&other), now(), &PlainDirs).unwrap().removed
    );
    let r = prune(s, &req, Some(&other), now(), &PlainDirs).unwrap();
    let stale: Vec<_> = r.removed.iter().filter(|p| p.what.starts_with("snp_")).collect();
    assert_eq!(stale.len(), 2);
    assert!(stale.iter().all(|p| p.reason == PruneReason::Stale));
    assert!(
        stale[0]
            .detail
            .as_deref()
            .unwrap()
            .contains("fingerprint.cpu_fingerprint")
    );
    // Another backend's snapshots are stale here too, but only `snapshots rm` removes them:
    // switching the host back restores them again.
    let mut gvisor = other.clone();
    gvisor.vmm.name = "gvisor".into();
    let r = prune(s, &req, Some(&gvisor), now(), &PlainDirs).unwrap();
    assert!(
        r.removed.iter().all(|p| !p.what.starts_with("snp_")),
        "{:?}",
        r.removed
    );
    assert_eq!(
        r.warnings
            .iter()
            .filter(|w| w.contains("built for the firecracker backend; removing it by id"))
            .count(),
        2,
        "{:?}",
        r.warnings
    );

    // Expired snapshots go by default too, unless `--keep-expired`; a request that both asks
    // for and keeps them is refused.
    let late: Timestamp = "2027-01-01T00:00:00Z".parse().unwrap();
    // (u2's tampered image makes it stale: kept here, to see expiry alone.)
    let req = PruneRequest::new(false, true);
    assert!(
        prune(s, &req, Some(&host), now(), &PlainDirs)
            .unwrap()
            .removed
            .is_empty()
    );
    let keep = PruneRequest::new(true, true);
    let r = prune(s, &keep, Some(&host), late, &PlainDirs).unwrap();
    assert!(r.removed.iter().all(|p| p.reason != PruneReason::Expired));
    assert_eq!(r.kept.len(), 2);
    // An expired snapshot can't restore either, but that alone doesn't make it stale:
    // `--keep-expired` keeps it while stale ones still go.
    let r = prune(s, &PruneRequest::new(true, false), Some(&host), late, &PlainDirs).unwrap();
    let snaps: Vec<_> = r.removed.iter().filter(|p| p.what.starts_with("snp_")).collect();
    assert_eq!(snaps.len(), 1, "{:?}", r.removed);
    assert_eq!((&snaps[0].what, snaps[0].reason), (&u2.id, PruneReason::Stale));
    assert!(!snaps[0].detail.as_deref().unwrap().contains("expires_at"));
    assert_eq!(r.kept, std::slice::from_ref(&a3.id));
    for bad in [
        PruneRequest {
            expired: Some(true),
            keep_expired: true,
            ..Default::default()
        },
        PruneRequest {
            stale: Some(true),
            keep_stale: true,
            ..Default::default()
        },
    ] {
        let e = prune(s, &bad, Some(&host), late, &PlainDirs).unwrap_err();
        assert_eq!(e.code(), ErrorCode::InvalidArgument);
        assert!(e.to_string().contains("contradict"), "{e}");
    }
    let r = prune(s, &PruneRequest::default(), Some(&host), late, &PlainDirs).unwrap();
    assert!(r.removed.iter().any(|p| p.reason == PruneReason::Expired));
    assert!(r.kept.is_empty());
    assert!(list(s).unwrap().is_empty());
    // With no snapshot left, every image, blob and recipe goes too.
    assert!(children(&s.images_dir()).is_empty());
    assert!(children(&s.blobs_dir()).is_empty());
    assert!(children(&s.recipes_dir()).is_empty());
}

/// What the daemon prunes unasked: the long expired and what only they used, nothing a user may
/// still want rebuilt.
#[cfg(unix)]
#[test]
fn the_daemons_own_prune_takes_only_what_expired_long_ago() {
    let fx = Fx::new();
    let s = &fx.store;
    let long = jiff::SignedDuration::try_from(UNASKED_GRACE).unwrap();
    let hour = jiff::SignedDuration::from_hours(1);
    let expires = |m: &mut Manifest, at: Timestamp| {
        m.expires_at = at;
        write_manifest(s, m).unwrap();
    };
    let mut old = fx.with_disk(Some("old"), 1, 1);
    expires(&mut old, now() - long - hour);
    let mut recent = fx.with_disk(Some("recent"), 2, 2);
    expires(&mut recent, now() - long + hour);
    let mut used = fx.with_disk(Some("used"), 3, 3);
    expires(&mut used, now() - long - hour);
    let _live = live_instance(s, &used);
    // Invalid, and lost (memory-only, its hot file gone): `rebuild_stale` still has their recipes
    // until they expired too.
    let mut invalid = fx.with_disk(Some("invalid"), 4, 4);
    invalid.state = SnapshotState::Invalid;
    write_manifest(s, &invalid).unwrap();
    let lost = fx.snapshot(Some("lost"), 5, 5);
    std::fs::remove_file(s.shm_hot(&lost.id)).unwrap();
    let mut lost_old = fx.snapshot(Some("lost-old"), 6, 6);
    expires(&mut lost_old, now() - long - hour);
    std::fs::remove_file(s.shm_hot(&lost_old.id)).unwrap();
    // Unreferenced blobs: one changed long ago, one a build may be about to use.
    let blob = |b: &[u8]| {
        s.put_blob_with(|w| w.write_all(b).map_err(PropelError::internal))
            .unwrap()
    };
    let (stale_blob, young_blob) = (blob(b"old"), blob(b"young"));
    let at = std::time::SystemTime::try_from(now() - long - hour).unwrap();
    let f = std::fs::File::open(s.blob(&stale_blob)).unwrap();
    f.set_modified(at).unwrap();

    // A damaged manifest isn't the daemon's to judge, and what it references nobody knows.
    let damaged = fx.with_disk(Some("damaged"), 7, 7);
    let manifest = s.snapshot_dir(&damaged.id).join(store::MANIFEST);
    let whole = std::fs::read(&manifest).unwrap();
    std::fs::write(&manifest, &whole[..whole.len() / 2]).unwrap();

    let go = AtomicBool::new(false);
    let own = |dry_run| prune_unasked(s, now(), dry_run, false, &PlainDirs, &go).unwrap();
    let what = |r: &PruneReport| -> Vec<String> { r.removed.iter().map(|p| p.what.clone()).collect() };
    let dry = own(true);
    assert!(load(s, &old.id).is_ok() && what(&dry).contains(&old.id));
    // Told to stop before the first removal: nothing went, and it says so.
    go.store(true, Ordering::SeqCst);
    let none = own(false);
    assert!(none.removed.is_empty() && none.freed_bytes == 0 && load(s, &old.id).is_ok());
    go.store(false, Ordering::SeqCst);
    let r = own(false);
    assert_eq!(what(&dry), what(&r));
    assert!(
        manifest.exists() && s.blob(&stale_blob).exists(),
        "{:?}",
        r.warnings
    );
    let mut gone: Vec<String> = r
        .removed
        .iter()
        .filter(|p| p.reason == PruneReason::Expired)
        .map(|p| p.what.clone())
        .collect();
    gone.sort();
    let mut want = vec![old.id.clone(), lost_old.id.clone()];
    want.sort();
    assert_eq!(gone, want, "{:?}", r.removed);
    for m in [&recent, &used, &invalid, &lost] {
        assert!(load(s, &m.id).is_ok(), "{:?} went", m.name);
    }
    // Every manifest read again: the long unused blob goes, the young one stays.
    std::fs::write(&manifest, &whole).unwrap();
    assert_eq!(own(false).removed.len(), 1);
    assert!(!s.blob(&stale_blob).exists() && s.blob(&young_blob).exists());
    // Nothing left to do.
    let again = own(false);
    assert!(again.removed.is_empty(), "{:?}", again.removed);
    // A clock before the epoch's first days is no reason to panic.
    assert!(prune_unasked(s, Timestamp::MIN, true, false, &PlainDirs, &go).is_err());
}

// prune runs in the Linux daemon (its report names `/`-separated paths, and Windows can't rename an open file).
#[cfg(unix)]
#[test]
fn prune_keeps_every_blob_when_a_live_recipe_record_is_unreadable() {
    let fx = Fx::new();
    let s = &fx.store;
    let m = fx.snapshot(None, 1, 1);
    let rdir = s.recipe_dir(&m.fingerprint.recipe_hash);
    std::fs::write(rdir.join(store::RECIPE_JSON), b"not json").unwrap();
    std::fs::write(rdir.join(".recipe.json.1-0.tmp"), b"t").unwrap();
    std::fs::write(s.blob(&Sha256Hex([7; 32])), b"x").unwrap();
    let r = prune(s, &PruneRequest::default(), None, now(), &PlainDirs).unwrap();
    let leftover = format!(
        "recipes/{}/.recipe.json.1-0.tmp",
        m.fingerprint.recipe_hash.file_stem()
    );
    assert_eq!(reasons(&r), [(leftover, PruneReason::Leftover)]);
    assert!(s.blob(&Sha256Hex([7; 32])).exists());
    assert!(
        r.warnings[0].contains("no blob was collected"),
        "{:?}",
        r.warnings
    );
}

/// A manifest this build can't judge (a newer schema) keeps its snapshot and switches off every
/// collection of what it may reference.
#[test]
fn prune_never_collects_around_a_manifest_it_cannot_read() {
    let fx = Fx::new();
    let s = &fx.store;
    let m = fx.snapshot(None, 1, 1);
    let future = fx.snapshot(None, 2, 1);
    let path = s.snapshot_dir(&future.id).join(store::MANIFEST);
    let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    v["schema"] = serde_json::json!("propel.snapshot/v9");
    crate::fsx::write_json(&path, &v, 0o444).unwrap();
    std::fs::create_dir_all(s.hugetlbfs()).unwrap();
    std::fs::write(s.hugetlb_hot("snp_ORPHAN"), [1u8; 3]).unwrap();
    let r = prune(s, &PruneRequest::default(), None, now(), &PlainDirs).unwrap();
    assert!(r.removed.is_empty(), "{:?}", r.removed);
    assert_eq!(r.kept, std::slice::from_ref(&m.id));
    assert!(
        r.warnings[0].starts_with(&format!("kept {}", future.id)),
        "{:?}",
        r.warnings
    );
    assert!(s.snapshot_dir(&future.id).exists() && s.image(&Digest([2; 32])).exists());
    assert!(s.hugetlb_hot("snp_ORPHAN").exists());
    assert_eq!(rows(s, None, now()).unwrap()[1].state, "broken");
}

/// A snapshot with values this build doesn't know (`unsupported`) is never removed, whatever the
/// flags; `--keep-last 0` is refused.
#[test]
fn prune_spares_unsupported_snapshots_and_refuses_keep_last_zero() {
    let fx = Fx::new();
    let s = &fx.store;
    let mut m = fx.with_disk(Some("a"), 1, 1);
    m.fingerprint.boot_memory = crate::manifest::BootMemory::from("hugetlb-1g");
    m.seal().unwrap();
    write_manifest(s, &m).unwrap();
    let host = host_for(&m);
    let late: Timestamp = "2027-01-01T00:00:00Z".parse().unwrap();
    let req = PruneRequest {
        expired: Some(true),
        stale: Some(true),
        verify: true,
        ..Default::default()
    };
    let r = prune(s, &req, Some(&host), late, &PlainDirs).unwrap();
    assert!(r.removed.is_empty(), "{:?}", r.removed);
    assert_eq!(r.kept, [m.id.clone()]);
    let zero = PruneRequest {
        keep_last: Some(0),
        ..Default::default()
    };
    let e = prune(s, &zero, None, now(), &PlainDirs).unwrap_err();
    assert_eq!(e.code(), ErrorCode::InvalidArgument);
    assert!(e.to_string().contains("DELETE /v1/snapshots/{id}"), "{e}");
    // A remote prune has no grace to take.
    let remote = PruneRequest {
        remote: true,
        grace_s: Some(60),
        ..PruneRequest::default()
    };
    assert_eq!(
        check_prune(&remote).unwrap_err().code(),
        ErrorCode::InvalidArgument
    );
}

#[test]
fn the_prune_report_serializes_as_the_api_response_plus_details() {
    let report = PruneReport {
        dry_run: true,
        removed: vec![Pruned {
            what: "snp_1".into(),
            reason: PruneReason::OrphanHot,
            bytes: 3,
            detail: None,
        }],
        freed_bytes: 3,
        kept: vec!["snp_2".into()],
        warnings: vec!["w".into()],
    };
    assert_eq!(
        serde_json::to_value(&report).unwrap(),
        serde_json::json!({
            "removed": ["snp_1"], "freed_bytes": 3, "dry_run": true,
            "details": [{"what": "snp_1", "reason": "orphan_hot", "bytes": 3}],
            "kept": ["snp_2"], "warnings": ["w"],
        })
    );
    for r in [
        PruneReason::Leftover,
        PruneReason::Broken,
        PruneReason::Invalid,
        PruneReason::Lost,
        PruneReason::Expired,
        PruneReason::Stale,
        PruneReason::Corrupt,
        PruneReason::Superseded,
        PruneReason::OrphanHot,
        PruneReason::Unreferenced,
    ] {
        assert_eq!(serde_json::to_value(r).unwrap(), serde_json::json!(r.as_str()));
    }
}

/// After a change and its undoing: the name means the snapshot that the last build answered with, and that
/// is the one `keep_last` keeps.
#[test]
fn a_name_means_the_snapshot_that_was_built_last() {
    let fx = Fx::new();
    let (first, other) = (fx.snapshot(Some("lp"), 1, 1), fx.snapshot(Some("lp"), 2, 2));
    let host = host_for(&first);
    assert_eq!(find(&fx.store, "lp", Some(&host), now()).unwrap().id, other.id);
    mark_built(&fx.store, &first.id);
    assert!(last_built(&fx.store, &first) > other.created_at);
    assert_eq!(find(&fx.store, "lp", Some(&host), now()).unwrap().id, first.id);
    let req = PruneRequest {
        keep_last: Some(1),
        ..PruneRequest::default()
    };
    let r = prune(&fx.store, &req, Some(&host), now(), &PlainDirs).unwrap();
    assert!(r.removed.iter().any(|p| p.what.contains(&other.id)), "{r:?}");
    assert!(load(&fx.store, &first.id).is_ok());

    // What was saved of its server, and what was of that one, stays as long as it does: a build found it up
    // to date since, but can make it again. The name still means it, so it stays beside them.
    let saved = |of: &Manifest, t: u8| {
        let mut m = fx.snapshot(Some("lp"), 1, t);
        let lineage = serde_json::json!({"kind": "checkpoint", "parent_snapshot": of.id});
        m.extra.insert(crate::checkpoint::LINEAGE.into(), lineage);
        write_manifest(&fx.store, &m).unwrap();
        m
    };
    let once = saved(&first, 3);
    let twice = saved(&once, 4);
    mark_built(&fx.store, &first.id);
    assert_eq!(find(&fx.store, "lp", Some(&host), now()).unwrap().id, first.id);
    let keep = |n| {
        let req = PruneRequest {
            keep_last: Some(n),
            ..PruneRequest::default()
        };
        prune(&fx.store, &req, Some(&host), now(), &PlainDirs).unwrap();
        [&first, &once, &twice].map(|m| load(&fx.store, &m.id).is_ok())
    };
    assert_eq!(keep(2), [true, true, true]);
    assert_eq!(keep(1), [true, false, true]);
    assert_eq!(find(&fx.store, "lp", Some(&host), now()).unwrap().id, first.id);
    // One that is gone meanwhile stays gone.
    mark_built(&fx.store, "snp_gone");
    assert!(!fx.store.snapshot_dir("snp_gone").exists());
}

/// A name resolves to its newest *eligible* snapshot; with none eligible, to the newest ready one.
#[test]
fn a_name_prefers_the_newest_eligible_snapshot() {
    let fx = Fx::new();
    let old = fx.snapshot(Some("lp"), 1, 1);
    let new = fx.snapshot(Some("lp"), 1, 2);
    let host = host_for(&old);
    assert_eq!(find(&fx.store, "lp", Some(&host), now()).unwrap().id, new.id);
    std::fs::remove_file(fx.store.shm_hot(&new.id)).unwrap();
    assert_eq!(
        find(&fx.store, "lp", Some(&host), now()).unwrap().id,
        old.id,
        "the newest lost its memory"
    );
    // Whoever starts it by the name is told, and not who names it by its id.
    let to_start = |arg: &str| find_to_start(&fx.store, arg, Some(&host), now()).unwrap();
    let (m, why) = to_start("lp");
    assert_eq!(m.id, old.id);
    assert_eq!(
        why.unwrap(),
        format!(
            "the newest lp, {0}, lost its memory, which was only in RAM when the machine went off \
             (`propel-engine snapshots rm {0}` removes it)",
            new.id
        )
    );
    assert_eq!(to_start(&old.id).1, None);
    std::fs::remove_file(fx.store.shm_hot(&old.id)).unwrap();
    assert_eq!(find(&fx.store, "lp", Some(&host), now()).unwrap().id, new.id);
    assert_eq!(to_start("lp").1, None, "it is the newest");
    let e = find(&fx.store, &new.id[..8], None, now()).unwrap_err();
    assert!(e.to_string().contains("propel-engine snapshots ls"), "{e}");
}

#[test]
fn a_checkpoint_that_lost_its_memory_says_so_and_what_to_do() {
    let fx = Fx::new();
    let s = &fx.store;
    let saved = |name| {
        let mut m = fx.snapshot(Some(name), 1, 1);
        let lineage = serde_json::json!({"kind": "checkpoint"});
        m.extra.insert(crate::checkpoint::LINEAGE.into(), lineage);
        write_manifest(s, &m).unwrap();
        m
    };
    let (old, new) = (saved("lp"), saved("lp"));
    let host = host_for(&old);
    let lose = |m: &Manifest| std::fs::remove_file(s.shm_hot(&m.id)).unwrap();
    let why = |m: &Manifest| {
        let e = refused(s, m, eligibility(s, m, Some(&host), now()), &host, now());
        assert_eq!(e.code(), propel_proto::ErrorCode::SnapshotStale);
        e.to_object()
    };
    lose(&new);
    let lost = format!(
        "checkpoint lp ({}) can't start: its memory was only in RAM when the machine went off",
        new.id
    );
    let e = why(&new);
    assert_eq!(
        e.message,
        format!("{lost}. `propel-engine spawn lp` starts the one from 2026-12-09 14:02 UTC")
    );
    let d = e.details.unwrap();
    assert_eq!(d["hint"], format!("propel-engine snapshots rm {}", new.id));
    assert_eq!(d["snapshot_id"], new.id);
    // With no other to start, only that.
    lose(&old);
    assert_eq!(why(&new).message, lost);
    // A build's is made again from its recipe: nothing of its own to say.
    let built = fx.snapshot(Some("built"), 2, 2);
    lose(&built);
    let e = why(&built);
    assert!(e.message.contains("stale"), "{}", e.message);
    assert!(e.details.unwrap().get("hint").is_none());

    // The list and doctor name it.
    let all = rows(s, Some(&host), now()).unwrap();
    assert!(all.iter().all(|r| r.lost && !r.eligible), "{all:?}");
}

#[test]
fn helpers() {
    let fx = Fx::new();
    assert_eq!(disk_usage(&fx.store.home.join("missing")), 0);
    let d = fx.store.home.join("d/e");
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("f"), [0u8; 10]).unwrap();
    std::fs::write(fx.store.home.join("d/g"), [0u8; 5]).unwrap();
    assert_eq!(disk_usage(&fx.store.home.join("d")), 15);
    assert!(is_temp(Path::new("/a/.x.1-0.tmp")) && !is_temp(Path::new("x.tmp")) && !is_temp(Path::new(".x")));
    assert_eq!(unusable_detail(&not_found("snp_1")), "no manifest");
    assert!(unusable_detail(&PropelError::Internal("boom".into())).contains("boom"));
    let mut m = crate::manifest::tests::sample();
    m.artifacts.mem.tiers.hot = None;
    m.artifacts.mem.tiers.disk = None;
    assert_eq!(hot_state(&m), HotState::None);
    assert!(is_lost(&m));
    assert_eq!(snapshot_bytes(&fx.store, &m), 0);
}

/// A live instance (its holder's lock held) restoring from `m`.
fn live_instance(store: &Store, m: &Manifest) -> crate::fsx::FileLock {
    instance_of(store, m, false).1
}

#[test]
fn a_snapshot_a_live_instance_restores_from_is_neither_removed_nor_pruned() {
    let fx = Fx::new();
    let s = &fx.store;
    let a1 = fx.with_disk(Some("a"), 1, 1);
    let a2 = fx.with_disk(Some("a"), 1, 2);
    let held = live_instance(s, &a1);
    let e = rm(s, &a1.id, None, &PlainDirs).unwrap_err();
    assert_eq!(e.code(), ErrorCode::InUse);
    assert!(e.to_string().contains("ins_"), "{e}");
    assert!(s.snapshot_dir(&a1.id).exists());

    // --keep-last 1 would drop a1, and an expired a1 would go too: both are kept, with a warning.
    let host = host_for(&a1);
    let req = PruneRequest {
        keep_last: Some(1),
        ..Default::default()
    };
    let r = prune(s, &req, Some(&host), now(), &PlainDirs).unwrap();
    assert!(r.removed.is_empty(), "{:?}", r.removed);
    let late = now() + jiff::SignedDuration::from_hours(24 * 365);
    let req = PruneRequest {
        expired: Some(true),
        ..Default::default()
    };
    let r = prune(s, &req, Some(&host), late, &PlainDirs).unwrap();
    assert_eq!(reasons(&r), [(a2.id.clone(), PruneReason::Expired)]);
    assert!(
        r.warnings
            .iter()
            .any(|w| w.contains(&a1.id) && w.contains("in use by ins_")),
        "{:?}",
        r.warnings
    );

    // Once the instance is gone, both work again.
    drop(held);
    rm(s, &a1.id, None, &PlainDirs).unwrap();
}

#[test]
fn ensure_hot_uses_rehydrates_or_converts_the_hot_tier() {
    let fx = Fx::new();
    let mut m = fx.with_disk(Some("lp"), 1, 5);
    let tmpfs = fx.store.shm_hot(&m.id);
    let want = std::fs::read(&tmpfs).unwrap();
    let env = Counting::default();

    // Present: used as is, by either request.
    for k in [None, Some(&HotKind::Tmpfs)] {
        let r = ensure_hot(&fx.store, &mut m, k, &env, &mut |_| Ok(())).unwrap();
        assert_eq!((r.path.as_path(), r.warm_ms), (tmpfs.as_path(), None));
    }
    assert!(env.created.borrow().is_empty());

    // Evicted: rehydrated from the disk tier (verified), timed.
    std::fs::remove_file(&tmpfs).unwrap();
    let r = ensure_hot(&fx.store, &mut m, None, &env, &mut |_| Ok(())).unwrap();
    let file = fx.store.hot_path(&HotKind::file(), &m.id);
    assert_eq!((&r.kind, &r.path), (&HotKind::file(), &file));
    assert!(r.warm_ms.is_some());
    assert_eq!(std::fs::read(&file).unwrap(), want);
    drop(r);

    // Present on hugetlbfs but tmpfs wanted (file-4k): copied over, the old file removed.
    let huge = fx.store.hugetlb_hot(&m.id);
    std::fs::create_dir_all(huge.parent().unwrap()).unwrap();
    std::fs::rename(&file, &huge).unwrap();
    let mut rec = m.artifacts.mem.tiers.hot.clone().unwrap();
    rec.kind = HotKind::Hugetlbfs;
    rec.path = huge.to_string_lossy().into_owned();
    let rec_huge = rec.clone();
    m.artifacts.mem.tiers.hot = Some(rec);
    write_manifest(&fx.store, &m).unwrap();
    let r = ensure_hot(&fx.store, &mut m, None, &env, &mut |_| Ok(())).unwrap();
    assert_eq!(
        (r.kind.clone(), r.warm_ms),
        (HotKind::Hugetlbfs, None),
        "uffd maps either"
    );
    // While that restore holds the tier, a conversion waits: the file it was handed stays.
    let converted = std::thread::scope(|s| {
        let store = &fx.store;
        let mut m2 = m.clone();
        let h = s.spawn(move || {
            let r = ensure_hot(
                store,
                &mut m2,
                Some(&HotKind::Tmpfs),
                &Counting::default(),
                &mut |_| Ok(()),
            )
            .unwrap();
            (r.path.clone(), r.warm_ms)
        });
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(
            huge.exists() && !h.is_finished(),
            "the conversion waits for the hold"
        );
        drop(r);
        h.join().unwrap()
    });
    assert_eq!(converted.0, tmpfs);
    assert!(converted.1.is_some());
    assert!(!huge.exists());
    // Converted back the other way, then to tmpfs again by this thread.
    std::fs::rename(&tmpfs, &huge).unwrap();
    m.artifacts.mem.tiers.hot = Some(rec_huge.clone());
    write_manifest(&fx.store, &m).unwrap();
    let r = ensure_hot(&fx.store, &mut m, Some(&HotKind::Tmpfs), &env, &mut |_| Ok(())).unwrap();
    assert_eq!(r.path, tmpfs);
    assert!(r.warm_ms.is_some());
    assert_eq!(std::fs::read(&tmpfs).unwrap(), want);
    assert!(!huge.exists());
    assert_eq!(*env.released.borrow(), [HotKind::Hugetlbfs]);
    assert_eq!(load(&fx.store, &m.id).unwrap(), m, "recorded");
    drop(r);

    // Lost (memory-only, evicted): the warm's error.
    let mut lost = fx.snapshot(None, 2, 1);
    std::fs::remove_file(fx.store.shm_hot(&lost.id)).unwrap();
    let e = ensure_hot(&fx.store, &mut lost, None, &env, &mut |_| Ok(())).unwrap_err();
    assert_eq!(e.code(), ErrorCode::RestoreFailed);
}

/// Moves `m`'s hot tier onto "hugetlbfs" (the store's hugetlbfs dir, plain files here).
pub(crate) fn on_hugetlbfs(fx: &Fx, m: &mut Manifest) -> PathBuf {
    let tmpfs = fx.store.shm_hot(&m.id);
    let huge = fx.store.hugetlb_hot(&m.id);
    std::fs::create_dir_all(huge.parent().unwrap()).unwrap();
    std::fs::rename(&tmpfs, &huge).unwrap();
    let h = m.artifacts.mem.tiers.hot.as_mut().unwrap();
    h.kind = HotKind::Hugetlbfs;
    h.path = huge.to_string_lossy().into_owned();
    write_manifest(&fx.store, m).unwrap();
    huge
}

#[test]
fn only_disk_backed_idle_hugetlbfs_hot_tiers_are_evictable_least_recently_used_first() {
    let fx = Fx::new();
    let s = &fx.store;
    let mut old = fx.with_disk(Some("a"), 1, 1);
    let mut new = fx.with_disk(Some("b"), 2, 2);
    let mut busy = fx.with_disk(Some("c"), 3, 3);
    // Memory-only: its hot tier is all it has.
    let mut memory_only = fx.snapshot(Some("d"), 4, 4);
    // On tmpfs: holds no hugepages.
    let _tmpfs = fx.with_disk(Some("e"), 5, 5);
    for m in [&mut old, &mut new, &mut busy, &mut memory_only] {
        on_hugetlbfs(&fx, m);
    }
    let _held = live_instance(s, &busy);
    let pages = crate::hugepool::pages_for_bytes(old.artifacts.mem.bytes);
    assert_eq!(pages, 4);
    assert_eq!(
        evictable_hot(s),
        [
            Evictable {
                id: old.id.clone(),
                pages
            },
            Evictable {
                id: new.id.clone(),
                pages
            }
        ]
    );
    // Restored since: the older one was used last, so the newer goes first.
    restored_ago(s, &old.id, 5);
    let order: Vec<String> = evictable_hot(s).into_iter().map(|e| e.id).collect();
    assert_eq!(order, [new.id.clone(), old.id.clone()]);
}

#[test]
fn a_tight_start_evicts_the_oldest_disk_backed_hot_tiers_until_one_instance_fits() {
    let fx = Fx::new();
    let s = &fx.store;
    let mut a = fx.with_disk(Some("a"), 1, 1);
    let mut b = fx.with_disk(Some("b"), 2, 2);
    let mut c = fx.with_disk(Some("c"), 3, 3);
    let mut only = fx.snapshot(Some("m"), 4, 4);
    let ha = on_hugetlbfs(&fx, &mut a);
    let hb = on_hugetlbfs(&fx, &mut b);
    let hc = on_hugetlbfs(&fx, &mut c);
    let ho = on_hugetlbfs(&fx, &mut only);
    let env = Counting::default();

    // Room already: nothing goes.
    assert!(make_hot_headroom(s, 10, 10, &env).unwrap().is_empty());
    assert!(ha.exists());

    // 2 free, 7 wanted: a (4 pages) is not enough, b too (the oldest two); c stays.
    let ev = make_hot_headroom(s, 2, 7, &env).unwrap();
    assert_eq!(
        ev.iter().map(|e| (e.id.as_str(), e.pages)).collect::<Vec<_>>(),
        [(a.id.as_str(), 4), (b.id.as_str(), 4)]
    );
    assert!(!ha.exists() && !hb.exists() && hc.exists() && ho.exists());
    assert_eq!(*env.released.borrow(), [HotKind::Hugetlbfs, HotKind::Hugetlbfs]);
    // The manifests no longer record a hot tier; the disk tier restores them (re-warmed on
    // demand), so neither is lost or pruned.
    for m in [&a, &b] {
        let on_disk = load(s, &m.id).unwrap();
        assert_eq!(on_disk.artifacts.mem.tiers.hot, None);
        assert_eq!(hot_state(&on_disk), HotState::None);
        assert!(disk_ready(&on_disk) && !is_lost(&on_disk));
    }
    let mut back = load(s, &a.id).unwrap();
    let r = ensure_hot(s, &mut back, Some(&HotKind::Tmpfs), &env, &mut |_| Ok(())).unwrap();
    assert!(r.warm_ms.is_some(), "re-warmed from the disk tier");
    drop(r);

    // Even everything evictable falls short: c goes too, the memory-only one never.
    let ev = make_hot_headroom(s, 0, 1000, &env).unwrap();
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].id, c.id);
    assert!(!hc.exists() && ho.exists());
    assert_eq!(load(s, &only.id).unwrap(), only);
    assert!(make_hot_headroom(s, 0, 1000, &env).unwrap().is_empty());
}

#[test]
fn eviction_skips_a_tier_someone_holds_and_waits_for_no_store() {
    let fx = Fx::new();
    let s = &fx.store;
    let mut a = fx.with_disk(Some("a"), 1, 1);
    let ha = on_hugetlbfs(&fx, &mut a);
    // A restore preparing or mapping it holds the tier lock: skipped, not waited for.
    let hold = crate::fsx::lock_file_shared(&tier_lock_path(s, &a.id)).unwrap();
    assert_eq!(evict_hot(s, &a.id, &PlainDirs).unwrap(), None);
    assert!(make_hot_headroom(s, 0, 10, &PlainDirs).unwrap().is_empty());
    assert!(ha.exists());
    drop(hold);
    // A prune or rm holding the store: in_use, nothing touched.
    let excl = s.lock_exclusive().unwrap();
    let e = make_hot_headroom(s, 0, 10, &PlainDirs).unwrap_err();
    assert_eq!(e.code(), ErrorCode::InUse);
    drop(excl);
    assert!(ha.exists());
    assert_eq!(evict_hot(s, &a.id, &PlainDirs).unwrap(), Some(4));
    // Gone already: nothing more to evict.
    assert_eq!(evict_hot(s, &a.id, &PlainDirs).unwrap(), None);
    assert!(evict_hot(s, "snap_missing", &PlainDirs).is_err());
}

#[test]
fn eviction_leaves_what_it_cannot_judge_or_free() {
    let fx = Fx::new();
    let s = &fx.store;
    // A value this build doesn't know: left exactly as it is.
    let mut future = fx.with_disk(Some("f"), 1, 1);
    let hf = on_hugetlbfs(&fx, &mut future);
    future.lifecycle = crate::manifest::Lifecycle::Other("forever".into());
    write_manifest(s, &future).unwrap();
    assert!(evictable_hot(s).is_empty());
    assert_eq!(evict_hot(s, &future.id, &PlainDirs).unwrap(), None);
    assert!(hf.exists());
    assert_eq!(load(s, &future.id).unwrap(), future);
    // A recorded path outside the hot dirs: never removed, so its record stays too.
    let mut odd = fx.with_disk(Some("o"), 2, 2);
    let ho = on_hugetlbfs(&fx, &mut odd);
    let elsewhere = fx.store.home.join("elsewhere.mem");
    std::fs::rename(&ho, &elsewhere).unwrap();
    odd.artifacts.mem.tiers.hot.as_mut().unwrap().path = elsewhere.to_string_lossy().into_owned();
    write_manifest(s, &odd).unwrap();
    assert_eq!(evict_hot(s, &odd.id, &PlainDirs).unwrap(), None);
    assert!(make_hot_headroom(s, 0, 1000, &PlainDirs).unwrap().is_empty());
    assert!(elsewhere.exists());
    assert_eq!(load(s, &odd.id).unwrap(), odd);
}

#[cfg(unix)]
/// A failure partway (a manifest that can't be re-committed) ends the eviction with what was
/// already evicted, reported, and the rest untouched.
#[test]
fn a_failed_eviction_keeps_what_was_already_evicted() {
    // Root ignores the mode that makes the re-commit fail.
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let fx = Fx::new();
    let s = &fx.store;
    let mut a = fx.with_disk(Some("a"), 1, 1);
    let mut b = fx.with_disk(Some("b"), 2, 2);
    let mut c = fx.with_disk(Some("c"), 3, 3);
    let ha = on_hugetlbfs(&fx, &mut a);
    let hb = on_hugetlbfs(&fx, &mut b);
    let hc = on_hugetlbfs(&fx, &mut c);
    let dir = s.snapshot_dir(&b.id);
    crate::fsx::chmod(&dir, 0o555).unwrap();
    let ev = make_hot_headroom(s, 0, 1000, &PlainDirs);
    crate::fsx::chmod(&dir, 0o755).unwrap();
    let ev = ev.unwrap();
    assert_eq!(
        ev,
        [Evictable {
            id: a.id.clone(),
            pages: 4
        }]
    );
    assert!(!ha.exists() && hb.exists() && hc.exists());
    assert_eq!(load(s, &b.id).unwrap(), b);
    assert_eq!(load(s, &c.id).unwrap(), c);
}

pub(crate) fn remote_tier(state: crate::manifest::RemoteTierState) -> crate::manifest::RemoteTier {
    crate::manifest::RemoteTier {
        state,
        store: "https://s3.example.com/bkt".into(),
        key_prefix: "propel/snapshots/fp/x".into(),
        format: crate::chunks::FORMAT.into(),
        page_bytes: PAGE,
        compression: crate::chunks::COMPRESSION.into(),
        index_sha256: Sha256Hex([1; 32]),
        chunks_sha256: Sha256Hex([2; 32]),
        bytes: 1,
        public: false,
        trusted: false,
        extra: Default::default(),
    }
}

#[test]
fn dropping_local_memory_needs_a_ready_remote_tier_and_keeps_the_index() {
    use crate::manifest::RemoteTierState;
    let fx = Fx::new();
    let mut m = fx.with_disk(Some("lp"), 1, 1);
    let env = Counting::default();
    let dir = fx.store.snapshot_dir(&m.id);
    // No remote tier (or one still uploading): refused, nothing touched.
    let e = drop_local_memory(&fx.store, &m.id, &env, &Vec::new).unwrap_err();
    assert_eq!(e.code(), ErrorCode::InvalidArgument, "{e}");
    m.artifacts.mem.tiers.remote = Some(remote_tier(RemoteTierState::Pending));
    write_manifest(&fx.store, &m).unwrap();
    assert!(drop_local_memory(&fx.store, &m.id, &env, &Vec::new).is_err());
    assert!(dir.join(store::MEM_CHUNKS).exists() && fx.store.shm_hot(&m.id).exists());
    let row = &rows(&fx.store, Some(&host_for(&m)), now()).unwrap()[0];
    assert_eq!(row.remote, Some(RemoteTierState::Pending));

    // A disk tier still being written is waited for, never cut short.
    m.artifacts.mem.tiers.remote = Some(remote_tier(RemoteTierState::Ready));
    let disk = m.artifacts.mem.tiers.disk.clone();
    m.artifacts.mem.tiers.disk.as_mut().unwrap().state = DiskTierState::Pending;
    write_manifest(&fx.store, &m).unwrap();
    assert!(
        drop_local_memory(&fx.store, &m.id, &env, &Vec::new)
            .unwrap_err()
            .to_string()
            .contains("still being written")
    );
    m.artifacts.mem.tiers.disk = disk;
    write_manifest(&fx.store, &m).unwrap();

    // A live instance restoring from it, found under the tier lock: in_use, nothing touched.
    let e = drop_local_memory(&fx.store, &m.id, &env, &|| vec!["i-1".into()]).unwrap_err();
    assert_eq!(e.code(), ErrorCode::InUse, "{e}");
    assert!(dir.join(store::MEM_CHUNKS).exists() && fx.store.shm_hot(&m.id).exists());

    let chunks = std::fs::metadata(dir.join(store::MEM_CHUNKS)).unwrap().len();
    let freed = drop_local_memory(&fx.store, &m.id, &env, &Vec::new).unwrap();
    assert!(freed > chunks, "the hot file and mem.chunks: {freed}");
    assert!(!dir.join(store::MEM_CHUNKS).exists() && !fx.store.shm_hot(&m.id).exists());
    assert!(
        dir.join(store::MEM_INDEX).exists(),
        "a remote restore reads the index locally"
    );
    let after = load(&fx.store, &m.id).unwrap();
    assert!(after.artifacts.mem.tiers.hot.is_none() && after.artifacts.mem.tiers.disk.is_none());
    assert_eq!(*env.released.borrow(), [HotKind::Tmpfs]);
    // Idempotent: nothing left to drop.
    assert_eq!(drop_local_memory(&fx.store, &m.id, &env, &Vec::new).unwrap(), 0);

    // Only remote now: never lost, eligible where the daemon's store is the tier's, else a
    // store mismatch.
    assert!(!is_lost(&after));
    let row = &rows(&fx.store, Some(&host_for(&m)), now()).unwrap()[0];
    assert_eq!(
        (row.remote.clone(), row.disk.clone()),
        (Some(RemoteTierState::Ready), None)
    );
    assert_eq!(row.ineligible, ["artifacts.mem.tiers.remote.store"]);
    let there = fx
        .store
        .clone()
        .with_remote(Some("https://s3.example.com/bkt".into()));
    let row = &rows(&there, Some(&host_for(&m)), now()).unwrap()[0];
    assert!(row.eligible, "{:?}", row.ineligible);
    let v = serde_json::to_value(row).unwrap();
    assert_eq!(v["remote"], "ready");
    // Without a ready remote tier the same snapshot is lost.
    let mut pending = after.clone();
    pending.artifacts.mem.tiers.remote = Some(remote_tier(RemoteTierState::Pending));
    assert!(is_lost(&pending));
}

#[test]
fn a_manifest_naming_an_image_outside_the_store_is_unusable_and_kept() {
    let fx = Fx::new();
    let mut m = fx.snapshot(Some("lobby"), 1, 1);
    assert!(load(&fx.store, &m.id).is_ok());
    m.artifacts.images[1].path = "/dev/nvme0n1".into();
    write_manifest(&fx.store, &m).unwrap();
    let e = load(&fx.store, &m.id).unwrap_err();
    assert!(e.to_string().contains("not one this store holds"), "{e}");
    let entry = list(&fx.store)
        .unwrap()
        .into_iter()
        .find(|e| e.id == m.id)
        .unwrap();
    assert!(matches!(entry.manifest, Err((Unusable::Unknown, _))));
    // Never restored, and never pruned for it either (a store that was moved keeps an asleep
    // instance's snapshot): kept, with a warning.
    let r = prune(&fx.store, &PruneRequest::default(), None, now(), &PlainDirs).unwrap();
    assert!(fx.store.snapshot_dir(&m.id).join(crate::store::MANIFEST).exists());
    assert!(r.warnings.iter().any(|w| w.contains(&m.id)), "{:?}", r.warnings);
}

#[test]
fn a_snapshot_that_cannot_be_used_is_removed_by_its_id_or_the_start_of_it() {
    let fx = Fx::new();
    let broken = |name: &str, n: u8| {
        let mut m = fx.snapshot(Some(name), n, n);
        m.artifacts.images[1].path = "/elsewhere/images/sha256-ab.ext4".into();
        write_manifest(&fx.store, &m).unwrap();
        m.id
    };
    let (a, b) = (broken("a", 1), broken("b", 2));
    std::fs::write(fx.store.snapshot_dir(&b).join(crate::store::MANIFEST), "{").unwrap();
    let whole = fx.snapshot(Some("c"), 3, 3).id;
    let gone = |id: &str| !fx.store.snapshot_dir(id).exists();
    // By name there is none, and what doesn't tell them apart removes none.
    for arg in ["a", &a[..8]] {
        assert!(rm(&fx.store, arg, None, &PlainDirs).is_err(), "{arg}");
    }
    assert!(!gone(&a) && !gone(&b) && !gone(&whole));
    // `ls` shows as much of an id as tells it from the others.
    let short = (8..=a.len())
        .map(|n| &a[..n])
        .find(|p| !b.starts_with(p) && !whole.starts_with(p));
    assert_eq!(rm(&fx.store, short.unwrap(), None, &PlainDirs).unwrap().0, a);
    assert_eq!(rm(&fx.store, &b, None, &PlainDirs).unwrap().0, b);
    assert!(gone(&a) && gone(&b) && !gone(&whole));
}

#[test]
fn a_running_daemon_evicts_one_idle_hot_tier_of_either_kind_never_its_own_or_a_live_ones() {
    let fx = Fx::new();
    let s = &fx.store;
    let mut a = fx.with_disk(Some("a"), 1, 1);
    let b = fx.with_disk(Some("b"), 2, 2);
    let mut c = fx.with_disk(Some("c"), 3, 3);
    let mut only = fx.snapshot(Some("m"), 4, 4);
    let ha = on_hugetlbfs(&fx, &mut a);
    let hc = on_hugetlbfs(&fx, &mut c);
    on_hugetlbfs(&fx, &mut only);
    let _live = live_instance(s, &c);
    let env = Counting::default();
    assert!(hot_ready_as(&a, Some(&HotKind::Hugetlbfs)) && hot_ready_as(&a, None));
    assert!(!hot_ready_as(&a, Some(&HotKind::Tmpfs)));
    assert!(hot_ready_as(&b, Some(&HotKind::Tmpfs)));

    // a is the oldest, but the operation itself restores from it: b (tmpfs, RAM) goes.
    let ev = evict_one(s, &[a.id.as_str()], &env).unwrap();
    assert_eq!(ev.id, b.id);
    assert_eq!(load(s, &b.id).unwrap().artifacts.mem.tiers.hot, None);
    assert!(!hot_ready_as(&load(s, &b.id).unwrap(), None));
    // Then a; c is live and the memory-only one is all it has: nothing more.
    assert_eq!(evict_one(s, &[], &env).unwrap().id, a.id);
    assert!(!ha.exists() && hc.exists());
    assert_eq!(evict_one(s, &[], &env), None);
    assert_eq!(load(s, &only.id).unwrap(), only);
    assert_eq!(*env.released.borrow(), [HotKind::Tmpfs, HotKind::Hugetlbfs]);
}

/// The daemon starts with another backing than the last one, or an upgrade chose another: what is on the
/// other filesystem goes, and nothing that is the only copy.
#[test]
fn hot_tiers_of_the_other_kind_go_once_the_disk_has_them() {
    let fx = Fx::new();
    let s = &fx.store;
    let hot = |m: &Manifest| load(s, &m.id).unwrap().artifacts.mem.tiers.hot.map(|h| h.kind);
    let mut huge = fx.with_disk(Some("huge"), 1, 1);
    let mut pending = fx.with_disk(Some("pending"), 2, 2);
    let mut only = fx.snapshot(Some("only"), 3, 3);
    let files = [&mut huge, &mut pending, &mut only].map(|m| on_hugetlbfs(&fx, m));
    let small = fx.with_disk(Some("small"), 4, 4);
    mark_disk_pending(&mut pending);
    write_manifest(s, &pending).unwrap();

    // To file-4k: no server maps one on hugetlbfs.
    let mut left = Leftovers::new(HotKind::Tmpfs, Counting::default());
    left.evict(s);
    assert_eq!(hot(&huge), None, "it is warmed from the disk tier, on tmpfs");
    assert!(!files[0].exists());
    assert_eq!(
        *left.env.released.borrow(),
        [HotKind::Hugetlbfs],
        "its pages go back"
    );
    assert_eq!(
        hot(&pending),
        Some(HotKind::Hugetlbfs),
        "its disk tier isn't written"
    );
    assert_eq!(hot(&only), Some(HotKind::Hugetlbfs), "all there is of it");
    assert_eq!(hot(&small), Some(HotKind::Tmpfs), "the kind servers map");
    assert_eq!(left.stayed, Some([pending.id.clone(), only.id.clone()].into()));

    // Once it is written, that one goes too, but none that this daemon made there meanwhile, as in small pages
    // for want of 2 MiB ones.
    write_disk_tier(s, &mut pending, &files[1]).unwrap();
    let mut own = fx.with_disk(Some("own"), 6, 6);
    on_hugetlbfs(&fx, &mut own);
    left.evict(s);
    assert_eq!(hot(&pending), None);
    assert!(!files[1].exists() && files[2].exists());
    assert_eq!(hot(&own), Some(HotKind::Hugetlbfs));
    assert_eq!(left.stayed, Some([only.id.clone()].into()));

    // And back to hugetlb.
    evict_other_kinds(s, &HotKind::Hugetlbfs, &left.env);
    assert_eq!(hot(&small), None);
    assert_eq!(hot(&only), Some(HotKind::Hugetlbfs));
}

#[test]
fn a_cooled_snapshot_leaves_ram_only_when_nothing_needs_it_there() {
    let fx = Fx::new();
    let s = &fx.store;
    let env = Counting::default();
    let hot = |id: &str| load(s, id).unwrap().artifacts.mem.tiers.hot.is_some();

    let cool = |id: &str| {
        let evict = || evict_idle(s, id, "asked", &env).is_some();
        super::cool(s, &load(s, id).unwrap(), evict)
    };

    let idle = fx.with_disk(Some("a"), 1, 1);
    assert_eq!(cool(&idle.id), CooledHot::Gone);
    assert!(!hot(&idle.id));
    assert_eq!(cool(&idle.id), CooledHot::Gone, "it is");

    let mut pending = fx.with_disk(Some("b"), 2, 2);
    mark_disk_pending(&mut pending);
    write_manifest(s, &pending).unwrap();
    assert_eq!(cool(&pending.id), CooledHot::Leaving);

    let busy = fx.with_disk(Some("c"), 3, 3);
    let _live = live_instance(s, &busy);
    let only = fx.snapshot(Some("d"), 4, 4);
    let held = fx.with_disk(Some("e"), 5, 5);
    let _restore = crate::fsx::try_lock_file(&tier_lock_path(s, &held.id))
        .unwrap()
        .unwrap();
    for (m, want) in [
        (&busy, CooledHot::Stays),
        (&only, CooledHot::Stays),
        (&held, CooledHot::Leaving),
    ] {
        assert_eq!(cool(&m.id), want, "{:?}", m.name);
    }
    for m in [&pending, &busy, &only, &held] {
        assert!(hot(&m.id), "{:?}", m.name);
    }
}

/// A server may run for days from a hot tier on disk: that counts as use of it, and doesn't change when
/// its snapshot was last restored. (No daemon runs on Windows, where a file opened to read keeps its time.)
#[cfg(unix)]
#[test]
fn a_hot_tier_on_disk_is_in_use_for_as_long_as_that_is_noted() {
    let fx = Fx::new();
    let s = &fx.store;
    let mut m = fx.with_disk(Some("a"), 1, 1);
    let other = fx.with_disk(Some("b"), 2, 2);
    let p = s.hot_path(&HotKind::Disk, &m.id);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::rename(s.shm_hot(&m.id), &p).unwrap();
    let hot = m.artifacts.mem.tiers.hot.as_mut().unwrap();
    (hot.kind, hot.path) = (HotKind::Disk, p.display().to_string());
    write_manifest(s, &m).unwrap();
    let long_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 86_400);
    let file = std::fs::File::options().write(true).open(&p).unwrap();
    file.set_modified(long_ago).unwrap();
    let now = |id: &str| hot_tiers(s).into_iter().find(|t| t.id == id).unwrap();
    assert_eq!(now(&m.id).last_in_use, now(&m.id).used);
    restored_ago(s, &m.id, 3600);
    restored_ago(s, &other.id, 60);
    let first = |s| idle_hot(s, None, &Ok(()), &PlainDirs).remove(0).id;
    assert_eq!(first(s), m.id);
    let used = now(&m.id).used;
    note_in_use(s, &m.id);
    let t = now(&m.id);
    assert!(t.used == used && t.last_in_use > used, "{t:?}");
    assert_eq!(first(s), other.id);
    assert_eq!(
        now(&other.id).last_in_use,
        now(&other.id).used,
        "in RAM: its restores"
    );
    note_in_use(s, "snp_gone");
}

#[test]
fn hot_tiers_are_listed_with_what_keeps_them_and_only_idle_ones_go() {
    let fx = Fx::new();
    let s = &fx.store;
    assert!(hot_tiers(s).is_empty());
    let mut idle = fx.with_disk(Some("a"), 1, 1);
    let tmpfs = fx.with_disk(Some("b"), 2, 2);
    let mut busy = fx.with_disk(Some("c"), 3, 3);
    let only = fx.snapshot(Some("d"), 4, 4);
    let ha = on_hugetlbfs(&fx, &mut idle);
    on_hugetlbfs(&fx, &mut busy);
    let _live = live_instance(s, &busy);
    restored_ago(s, &idle.id, 5);
    // No snapshot's: a stray name, a file its manifest doesn't record, one without a manifest.
    std::fs::write(s.hot_dir(&HotKind::Tmpfs).join("note.txt"), b"x").unwrap();
    std::fs::write(s.shm_hot(&idle.id), b"x").unwrap();
    std::fs::write(s.shm_hot(&store::snapshot_id()), b"x").unwrap();
    let mut now: Vec<(String, bool)> = hot_tiers(s).into_iter().map(|t| (t.id, t.idle)).collect();
    now.sort();
    let mut want = vec![
        (idle.id.clone(), true),
        (tmpfs.id.clone(), true),
        (busy.id.clone(), false),
        (only.id.clone(), false),
    ];
    want.sort();
    assert_eq!(now, want);
    let a = hot_tiers(s).into_iter().find(|t| t.id == idle.id).unwrap();
    assert_eq!((a.bytes, a.used), (idle.artifacts.mem.bytes, last_used(s, &idle)));

    let env = Counting::default();
    for m in [&idle, &tmpfs] {
        assert!(evict_idle(s, &m.id, "a test", &env).is_some());
        assert_eq!(load(s, &m.id).unwrap().artifacts.mem.tiers.hot, None);
        assert!(evict_idle(s, &m.id, "a test", &env).is_none(), "gone already");
    }
    assert!(!ha.exists());
    assert!(evict_idle(s, &busy.id, "a test", &env).is_none(), "in use");
    assert!(evict_idle(s, &only.id, "a test", &env).is_none(), "all it has");
    assert!(
        evict_idle(s, "snp_gone", "a test", &env).is_none(),
        "no such snapshot"
    );
    assert_eq!(hot_tiers(s).len(), 2);
}

#[test]
fn eviction_only_runs_for_a_shortfall_the_idle_hot_tiers_could_cover() {
    let fx = Fx::new();
    let s = &fx.store;
    let a = fx.with_disk(Some("a"), 1, 1);
    let b = fx.with_disk(Some("b"), 2, 2);
    let env = Counting::default();
    // What a file has data in: its holes give nothing back.
    let mib = |m: &Manifest| {
        let back = given_back_by(m.artifacts.mem.tiers.hot.as_ref().unwrap());
        crate::hugepool::pages_for_bytes(back) * crate::backing::HUGEPAGE_MIB
    };
    let all = mib(&a) + mib(&b);
    let short = |unit: &str, need: u64, available: u64| PropelError::CapacityExhausted {
        unit: unit.into(),
        resource: "x".into(),
        need,
        available,
        retry_after_s: 1,
    };
    // More than every idle tier together frees: the cache is left alone.
    let too_big = short("MiB", 100 + all + 1, 100);
    assert!(!eviction_could_help(s, &[], &PlainDirs, &too_big));
    assert_eq!(evict_one_for(s, &[], &env, &too_big), None);
    // Slots, queued spawns or another error: never.
    assert!(!eviction_could_help(s, &[], &PlainDirs, &short("slots", 2, 1)));
    assert!(!eviction_could_help(
        s,
        &[],
        &PlainDirs,
        &short("instances", 1, 0)
    ));
    assert!(!eviction_could_help(
        s,
        &[],
        &PlainDirs,
        &PropelError::Internal("x".into())
    ));
    // What the operation restores from doesn't count.
    assert!(eviction_could_help(s, &[], &PlainDirs, &short("MiB", all, 0)));
    assert!(!eviction_could_help(
        s,
        &[a.id.as_str()],
        &PlainDirs,
        &short("MiB", all, 0)
    ));
    assert!(load(s, &a.id).unwrap().artifacts.mem.tiers.hot.is_some());
    assert!(load(s, &b.id).unwrap().artifacts.mem.tiers.hot.is_some());
    // A shortfall they can cover (in pages too): one goes per call.
    let one_page = short("pages", 10, 9);
    assert!(evict_one_for(s, &[], &env, &one_page).is_some());
    assert!(evict_one_for(s, &[], &env, &one_page).is_some());
    assert_eq!(evict_one_for(s, &[], &env, &one_page), None, "nothing left");
}

/// Where a server is in small pages instead, as fast as that, only 2 MiB pages are worth another snapshot's hot
/// tier: its own small copy, or that of the snapshot it was in turn with, gives none.
#[test]
fn for_want_of_2_mib_pages_alone_no_tier_in_small_ones_goes_where_those_do() {
    let fx = Fx::new();
    let s = &fx.store;
    let small = fx.with_disk(Some("small"), 1, 1);
    let mut huge = fx.with_disk(Some("huge"), 2, 2);
    on_hugetlbfs(&fx, &mut huge);
    let mut pending = fx.with_disk(Some("pending"), 3, 3);
    on_hugetlbfs(&fx, &mut pending);
    mark_disk_pending(&mut pending);
    write_manifest(s, &pending).unwrap();
    let short = |resource: &str| PropelError::CapacityExhausted {
        unit: "pages".into(),
        resource: resource.into(),
        need: 2,
        available: 1,
        retry_after_s: 1,
    };
    let in_pieces = short("memory (the host could make only 1 of 2 2 MiB pages)");
    let falls_back = Counting {
        falls_back: true,
        ..Counting::default()
    };
    let gone = |env: &Counting, e: &PropelError| evict_one_for(s, &[], env, e);

    assert_eq!(gone(&falls_back, &in_pieces), Some(huge.id.clone()));
    assert_eq!(gone(&falls_back, &in_pieces), None);
    assert!(load(s, &small.id).unwrap().artifacts.mem.tiers.hot.is_some());
    // Nor is a disk tier waited for.
    assert!(evictable_once_written(s, &[], &falls_back, &in_pieces).is_empty());
    // For a real lack of memory both count, as for every refusal where there are no small pages to go to.
    let once_written = [pending.id.clone()];
    assert_eq!(
        evictable_once_written(s, &[], &falls_back, &short("memory")),
        once_written
    );
    let refuses = Counting::default();
    assert_eq!(evictable_once_written(s, &[], &refuses, &in_pieces), once_written);
    assert_eq!(gone(&refuses, &in_pieces), Some(small.id));
}

/// A re-warm's verifier trusts an image's stamp once a hash recorded it; `snapshots warm`'s
/// (`Verify::Full`) hashes every time; a changed image is hashed again, refused and its record
/// dropped.
#[cfg(unix)]
#[test]
fn a_rewarm_trusts_unchanged_images_by_stamp_and_full_warm_never_does() {
    let fx = Fx::new();
    let m = fx.with_disk(None, 1, 5);
    // The first trusting pass hashes (nothing recorded yet) and records both images.
    let mut v = Verifier::trusting_stamps();
    assert!(v.files(&fx.store, &m).is_empty());
    assert_eq!(v.trusted, 0);
    let mut v = Verifier::trusting_stamps();
    assert!(v.files(&fx.store, &m).is_empty());
    assert_eq!(v.trusted, 2, "rootfs and server image trusted by stamp");
    let mut full = Verifier::default();
    assert!(full.files(&fx.store, &m).is_empty());
    assert_eq!(full.trusted, 0, "a full verification hashes everything");

    // The server image rewritten (same size): its stamp no longer matches, so it is hashed.
    let server = PathBuf::from(&m.artifacts.images[1].path);
    std::fs::write(&server, [0u8; 64]).unwrap();
    let mut v = Verifier::trusting_stamps();
    let problems = v.files(&fx.store, &m);
    assert_eq!(v.trusted, 1, "only the rootfs");
    assert!(
        problems.iter().any(|p| p.contains("server image")),
        "{problems:?}"
    );
    // Its record is gone: even the bytes put back are hashed before they are trusted again.
    std::fs::write(&server, [1u8; 64]).unwrap();
    assert!(!stamp::unchanged(
        &fx.store,
        &server,
        &m.artifacts.images[1].sha256,
        64
    ));
    let mut v = Verifier::trusting_stamps();
    assert!(v.files(&fx.store, &m).is_empty());
    assert_eq!(v.trusted, 1);

    // `warm` with stamps rehydrates as `Verify::Full` does.
    let mut m = m;
    std::fs::remove_file(fx.store.shm_hot(&m.id)).unwrap();
    let r = warm(
        &fx.store,
        &mut m,
        &HotKind::Tmpfs,
        &PlainDirs,
        Verify::TrustStamps,
        &AtomicBool::new(false),
    )
    .unwrap();
    assert!(r.rehydrated);
}

/// A cancelled rehydrate leaves no hot file and the manifest as it was.
#[test]
fn a_cancelled_warm_leaves_nothing() {
    let fx = Fx::new();
    let mut m = fx.with_disk(None, 1, 5);
    let hot = fx.store.shm_hot(&m.id);
    std::fs::remove_file(&hot).unwrap();
    let env = Counting::default();
    let e = warm(
        &fx.store,
        &mut m,
        &HotKind::Tmpfs,
        &env,
        Verify::TrustStamps,
        &AtomicBool::new(true),
    )
    .unwrap_err();
    assert!(e.to_string().contains("cancelled"), "{e}");
    assert!(!hot.exists());
    assert!(children(hot.parent().unwrap()).is_empty());
    assert_eq!(*env.released.borrow(), [HotKind::Tmpfs]);
    assert_eq!(hot_state(&load(&fx.store, &m.id).unwrap()), HotState::Missing);
}

/// Records a restore of snapshot `id` `secs` ago ([`mark_restored_at`]).
fn restored_ago(store: &Store, id: &str, secs: u64) {
    let at = std::time::SystemTime::now() - std::time::Duration::from_secs(secs);
    mark_restored_at(store, id, at);
}

/// A restore is recorded on its snapshot (`last_restored_at`), each one moving it on; never on
/// a snapshot removed meanwhile.
#[test]
fn a_restore_is_recorded_on_its_snapshot() {
    let fx = Fx::new();
    let m = fx.snapshot(None, 1, 5);
    assert_eq!(last_restored(&fx.store, &m.id), None);
    let before = Timestamp::now();
    mark_restored(&fx.store, &m.id);
    let first = last_restored(&fx.store, &m.id).unwrap();
    assert!(
        first >= before - jiff::SignedDuration::from_secs(1),
        "{first} {before}"
    );
    restored_ago(&fx.store, &m.id, 3600);
    assert!(last_restored(&fx.store, &m.id).unwrap() < first);
    mark_restored(&fx.store, &m.id);
    assert!(last_restored(&fx.store, &m.id).unwrap() >= first);
    // As the API shows it: RFC 3339, like `created_at`.
    let s = last_restored(&fx.store, &m.id).unwrap().to_string();
    assert!(s.parse::<Timestamp>().is_ok() && s.ends_with('Z'), "{s}");
    // Removed: no record, and none brings its dir back.
    rm(&fx.store, &m.id, None, &PlainDirs).unwrap();
    mark_restored(&fx.store, &m.id);
    assert!(!fx.store.snapshot_dir(&m.id).exists());
    assert_eq!(last_restored(&fx.store, &m.id), None);
}

/// What the first server of a snapshot asked for first is kept beside it, once: the next one's list isn't
/// written unless that can't be used. Never for a snapshot removed meanwhile.
#[test]
fn a_snapshot_keeps_what_its_first_server_asked_for() {
    const PAGE: u64 = 2 << 20;
    let fx = Fx::new();
    let m = fx.snapshot(None, 1, 5);
    let dir = fx.store.snapshot_dir(&m.id);
    let file = dir.join(crate::first::FILE);
    let list = |pages: &[u64]| First::unknown(PAGE).next(pages.to_vec());
    keep_first(&fx.store, &m.id, list(&[]));
    assert!(!file.exists(), "nothing was asked for");
    keep_first(&fx.store, &m.id, list(&[3, 1]));
    assert_eq!(First::read(&dir, PAGE), list(&[3, 1]).for_all());
    keep_first(&fx.store, &m.id, list(&[9]));
    assert_eq!(First::read(&dir, PAGE), list(&[3, 1]).for_all(), "it has one");
    std::fs::write(&file, b"{").unwrap();
    keep_first(&fx.store, &m.id, list(&[9]));
    assert_eq!(
        First::read(&dir, PAGE),
        list(&[9]).for_all(),
        "that one was damaged"
    );
    // Nothing but the list is left of it, and the snapshot is as it was.
    let temps = || {
        let names = std::fs::read_dir(&dir).unwrap().flatten();
        names
            .filter(|e| crate::fsx::is_temp_sibling(&e.file_name().to_string_lossy()))
            .count()
    };
    assert_eq!(temps(), 0);
    assert_eq!(load(&fx.store, &m.id).unwrap(), m);
    // It can't be written: the server runs all the same.
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    keep_first(&fx.store, &m.id, list(&[9]));
    assert!(file.is_dir() && temps() == 0);
    rm(&fx.store, &m.id, None, &PlainDirs).unwrap();
    keep_first(&fx.store, &m.id, list(&[9]));
    assert!(!dir.exists());
}

/// `serve`'s pre-warm: of the snapshots a re-warm can serve, the one last used (restored, else
/// created) when its hot tier is missing; nothing while a restore holds its tier lock, nothing
/// once it is hot.
#[test]
fn a_prewarm_picks_the_last_restored_snapshot_and_yields_to_its_tier_lock() {
    let fx = Fx::new();
    let a = fx.with_disk(None, 1, 5);
    let b = fx.with_disk(None, 2, 6);
    let mem_only = fx.snapshot(None, 3, 7);
    let host = host_for(&a);
    let pick = || prewarm_pick(&fx.store, Some(&host), now()).map(|m| m.id);
    // Everything hot: nothing wants it.
    assert_eq!(pick(), None);
    for m in [&a, &b, &mem_only] {
        std::fs::remove_file(fx.store.shm_hot(&m.id)).unwrap();
    }
    // None restored: the newest a re-warm can serve (the memory-only one can't).
    assert_eq!(pick().as_deref(), Some(b.id.as_str()));
    restored_ago(&fx.store, &a.id, 60);
    assert_eq!(pick().as_deref(), Some(a.id.as_str()));
    assert!(last_used(&fx.store, &a) > last_used(&fx.store, &b));
    restored_ago(&fx.store, &mem_only.id, 30);
    assert_eq!(
        pick().as_deref(),
        Some(a.id.as_str()),
        "memory-only: never a candidate"
    );
    // The last used one hot already means no pre-warm, never an older one.
    restored_ago(&fx.store, &b.id, 10);
    let hot = std::fs::File::create(fx.store.shm_hot(&b.id)).unwrap();
    hot.set_len(b.artifacts.mem.bytes).unwrap();
    let all = || list(&fx.store).unwrap().into_iter().filter_map(Entry::ok);
    assert_eq!(
        prewarm_candidate(&fx.store, all()).map(|m| m.id),
        Some(b.id.clone())
    );
    assert_eq!(pick(), None);
    std::fs::remove_file(fx.store.shm_hot(&b.id)).unwrap();
    assert_eq!(pick().as_deref(), Some(b.id.as_str()));

    // A restore preparing it holds its tier lock: the pre-warm gives way.
    let never = AtomicBool::new(false);
    let held = crate::fsx::lock_file_shared(&tier_lock_path(&fx.store, &b.id)).unwrap();
    assert!(
        prewarm(&fx.store, &b.id, &HotKind::Tmpfs, &PlainDirs, &never)
            .unwrap()
            .is_none()
    );
    drop(held);
    // Cancelled (a request came in): an error, nothing left behind.
    let e = prewarm(
        &fx.store,
        &b.id,
        &HotKind::Tmpfs,
        &PlainDirs,
        &AtomicBool::new(true),
    )
    .unwrap_err();
    assert!(e.to_string().contains("cancelled"), "{e}");
    assert_eq!(hot_state(&load(&fx.store, &b.id).unwrap()), HotState::Missing);
    let r = prewarm(&fx.store, &b.id, &HotKind::Tmpfs, &PlainDirs, &never)
        .unwrap()
        .unwrap();
    assert!(r.rehydrated);
    assert_eq!(hot_state(&load(&fx.store, &b.id).unwrap()), HotState::Present);
    // Hot already: nothing to do.
    assert!(
        prewarm(&fx.store, &b.id, &HotKind::Tmpfs, &PlainDirs, &never)
            .unwrap()
            .is_none()
    );
    // No disk tier: nothing to do either.
    let c = fx.snapshot(None, 4, 8);
    std::fs::remove_file(fx.store.shm_hot(&c.id)).unwrap();
    assert!(
        prewarm(&fx.store, &c.id, &HotKind::Tmpfs, &PlainDirs, &never)
            .unwrap()
            .is_none()
    );
}

/// A request short of room has the disk tiers of idle hot tiers finished only when evicting
/// them (with what can go now) could cover it; never a memory-only one, a live one or its own.
#[test]
fn pending_disk_tiers_are_finished_for_a_shortfall_they_could_cover() {
    let fx = Fx::new();
    let s = &fx.store;
    let a = fx.with_disk(Some("a"), 1, 1);
    let mut p = fx.snapshot(Some("p"), 2, 2);
    mark_disk_pending(&mut p);
    write_manifest(s, &p).unwrap();
    let only = fx.snapshot(Some("m"), 3, 3);
    assert!(disk_pending(&p) && hot_state(&p) == HotState::Present);
    assert!(!disk_pending(&only));
    // What a file has data in: its holes give nothing back.
    let mib = |m: &Manifest| {
        let back = given_back_by(m.artifacts.mem.tiers.hot.as_ref().unwrap());
        crate::hugepool::pages_for_bytes(back) * crate::backing::HUGEPAGE_MIB
    };
    let short = |unit: &str, need: u64, available: u64| PropelError::CapacityExhausted {
        unit: unit.into(),
        resource: "x".into(),
        need,
        available,
        retry_after_s: 1,
    };
    let both = mib(&a) + mib(&p);
    assert_eq!(
        evictable_once_written(s, &[], &PlainDirs, &short("MiB", both, 0)),
        [p.id.clone()]
    );
    let pages = both / crate::backing::HUGEPAGE_MIB;
    assert_eq!(
        evictable_once_written(s, &[], &PlainDirs, &short("pages", pages, 0)),
        [p.id.clone()]
    );
    // More than both together: nothing is rushed for nothing.
    assert!(evictable_once_written(s, &[], &PlainDirs, &short("MiB", both + 1, 0)).is_empty());
    // Not what the request restores from, not slots, not another error.
    assert!(evictable_once_written(s, &[p.id.as_str()], &PlainDirs, &short("MiB", 1, 0)).is_empty());
    assert!(evictable_once_written(s, &[], &PlainDirs, &short("slots", 2, 1)).is_empty());
    assert!(evictable_once_written(s, &[], &PlainDirs, &PropelError::Internal("x".into())).is_empty());
    // A live instance restores from it: never.
    let live = live_instance(s, &p);
    assert!(evictable_once_written(s, &[], &PlainDirs, &short("MiB", 1, 0)).is_empty());
    drop(live);
    // Once written, it is plainly evictable instead.
    let mut p = load(s, &p.id).unwrap();
    let hot = PathBuf::from(&p.artifacts.mem.tiers.hot.as_ref().unwrap().path);
    write_disk_tier(s, &mut p, &hot).unwrap();
    assert!(evictable_once_written(s, &[], &PlainDirs, &short("MiB", 1, 0)).is_empty());
    assert!(eviction_could_help(s, &[], &PlainDirs, &short("MiB", both, 0)));
}

// prune runs in the Linux daemon (its report names `/`-separated paths).
#[cfg(unix)]
#[test]
fn prune_keeps_the_patched_jars_and_worlds_a_live_recipe_reuses() {
    let fx = Fx::new();
    let s = &fx.store;
    let live = fx.with_disk(Some("live"), 1, 1);
    // The live recipe seeds its Paperclip's vanilla jar.
    let recipe =
        crate::recipe::Recipe::from_toml("[server]\ntype = \"paper@26.3#273\"\neula = true\n", None).unwrap();
    let mut res = crate::resolved::Resolution::paper(273, Sha256Hex([1; 32]));
    res.seeds.push(crate::resolved::ResolvedFile {
        dest: "cache/mojang_26.3.jar".into(),
        sha256: Sha256Hex([8; 32]),
    });
    let r = ResolvedRecipe::new(&recipe, &res).unwrap();
    let rdir = s.recipe_dir(&live.fingerprint.recipe_hash);
    std::fs::write(rdir.join(store::RECIPE_JSON), r.canonical_json()).unwrap();

    let patched = crate::paperclip::key(&Sha256Hex([1; 32]), &Sha256Hex([8; 32]));
    let world = crate::build::world::key(&r, &live.fingerprint.assets_hash);
    let old = Digest([9; 32]);
    for k in [patched, old] {
        std::fs::create_dir_all(s.patched(&k)).unwrap();
        std::fs::write(s.patched(&k).join("x.jar"), b"jar").unwrap();
        std::fs::write(s.patched_meta(&k), b"{}").unwrap();
    }
    std::fs::create_dir_all(s.worlds_dir()).unwrap();
    for k in [world, old] {
        std::fs::write(s.world(&k), b"tar").unwrap();
        std::fs::write(s.world_meta(&k), b"{}").unwrap();
    }
    // Leftovers of an interrupted patch and world save.
    std::fs::create_dir_all(s.patched_tmp("op_P")).unwrap();
    std::fs::write(s.world_tmp("op_W"), b"part").unwrap();
    // A record's temp sibling a crash left (`fsx::write_json`).
    std::fs::write(s.worlds_dir().join(".sha256-x.json.1-2.tmp"), b"{").unwrap();
    std::fs::write(s.patched_dir().join(".sha256-y.json.1-2.tmp"), b"{").unwrap();
    std::fs::write(s.worlds_dir().join("README"), b"not ours").unwrap();

    let r = prune(s, &PruneRequest::default(), None, now(), &PlainDirs).unwrap();
    let o = old.file_stem();
    let mut want = vec![
        ("patched/.tmp-op_P".to_owned(), PruneReason::Leftover),
        ("worlds/.tmp-op_W.tar".to_owned(), PruneReason::Leftover),
        ("worlds/.sha256-x.json.1-2.tmp".to_owned(), PruneReason::Leftover),
        ("patched/.sha256-y.json.1-2.tmp".to_owned(), PruneReason::Leftover),
        (format!("patched/{o}"), PruneReason::Unreferenced),
        (format!("patched/{o}.json"), PruneReason::Unreferenced),
        (format!("worlds/{o}.tar"), PruneReason::Unreferenced),
        (format!("worlds/{o}.json"), PruneReason::Unreferenced),
    ];
    want.sort();
    assert_eq!(reasons(&r), want);
    assert!(s.patched(&patched).join("x.jar").exists() && s.patched_meta(&patched).exists());
    assert!(s.world(&world).exists() && s.world_meta(&world).exists());
    assert!(!s.patched(&old).exists() && !s.world(&old).exists());
    assert!(s.worlds_dir().join("README").exists());

    // Once its snapshot goes, so do they.
    rm(s, "live", None, &PlainDirs).unwrap();
    let r = prune(s, &PruneRequest::default(), None, now(), &PlainDirs).unwrap();
    for p in [
        s.patched(&patched),
        s.patched_meta(&patched),
        s.world(&world),
        s.world_meta(&world),
    ] {
        assert!(!p.exists(), "{} survived: {:?}", p.display(), reasons(&r));
    }
}

/// A live instance of `m`, `queued` for capacity or admitted (`ready`): its id and holder lock.
fn instance_of(store: &Store, m: &Manifest, queued: bool) -> (String, crate::fsx::FileLock) {
    use propel_proto::api::InstanceState;
    let state = if queued {
        InstanceState::Starting
    } else {
        InstanceState::Ready
    };
    crate::instance::testing::instance_of(&store.instances(), &m.id, state, queued)
}

/// Sets instance `id`'s record `queued` (or admitted).
fn set_queued(store: &Store, id: &str, queued: bool) {
    crate::instance::testing::set_record(&store.instances(), id, |r| r.queued = queued);
}

/// A spawn waiting in the capacity gate holds nothing the head of the queue needs: its record
/// doesn't make its snapshot's hot tier in use for eviction, though `rm` and `prune` still keep
/// the snapshot. Once admitted, it does.
#[test]
fn a_queued_instance_keeps_no_hot_tier_from_eviction() {
    let fx = Fx::new();
    let s = &fx.store;
    let mut a = fx.with_disk(Some("a"), 1, 1);
    let ha = on_hugetlbfs(&fx, &mut a);
    let (id, _lock) = instance_of(s, &a, true);
    let listed = crate::instance::list_here(&s.instances());
    assert_eq!(crate::instance::dependents_in(&listed, &a.id).count(), 1);
    assert_eq!(crate::instance::hot_users_in(&listed, &a.id).count(), 0);
    assert_eq!(evictable_hot(s).len(), 1, "evictable while it queues");
    let e = rm(s, &a.id, None, &PlainDirs).unwrap_err();
    assert_eq!(e.code(), ErrorCode::InUse, "the snapshot itself stays in use");
    // Admitted: in use.
    set_queued(s, &id, false);
    assert!(evictable_hot(s).is_empty());
    assert_eq!(evict_hot(s, &a.id, &PlainDirs).unwrap(), None);
    assert!(ha.exists());
    // Queued again (a retry), and evicted.
    set_queued(s, &id, true);
    assert_eq!(evict_hot(s, &a.id, &PlainDirs).unwrap(), Some(4));
    assert!(!ha.exists());
    // An admitted record never says `queued`, so records from before it existed read the same.
    let r = crate::instance::read_record(&s.instances().join(&id)).unwrap();
    let json = serde_json::to_value(crate::instance::Record { queued: false, ..r }).unwrap();
    assert!(json.get("queued").is_none(), "{json}");
}

/// A pin is held (shared) until it is let go ([`HotReady::unpin`]): only then can the tier be
/// evicted. One taken on a manifest read before an eviction re-warms rather than hand out a
/// removed file, and what it warmed it holds shared: other pins don't wait for it.
#[test]
fn a_pin_holds_the_tier_shared_until_unpinned_and_rereads_the_manifest() {
    let fx = Fx::new();
    let s = &fx.store;
    let mut a = fx.with_disk(Some("a"), 1, 1);
    let ha = on_hugetlbfs(&fx, &mut a);
    let mut stale = load(s, &a.id).unwrap();
    let mut pin = ensure_hot(s, &mut stale, None, &PlainDirs, &mut |_| Ok(())).unwrap();
    assert_eq!((pin.path.as_path(), pin.warm_ms), (ha.as_path(), None));
    assert_eq!(evict_hot(s, &a.id, &PlainDirs).unwrap(), None, "pinned");
    assert!(pin.unpin());
    assert!(!pin.unpin(), "once");
    assert_eq!(pin.path, ha, "where it was stays known");
    assert_eq!(evict_hot(s, &a.id, &PlainDirs).unwrap(), Some(4));
    // `stale` still records the evicted tier as present.
    assert_eq!(
        stale.artifacts.mem.tiers.hot.as_ref().unwrap().path,
        ha.to_string_lossy()
    );
    let mut asked = 0;
    let again = ensure_hot(s, &mut stale, Some(&HotKind::Tmpfs), &PlainDirs, &mut |m| {
        assert_eq!(hot_state(m), HotState::None, "asked with the manifest re-read");
        asked += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(asked, 1);
    assert!(again.warm_ms.is_some(), "re-warmed");
    assert_eq!(again.path, s.shm_hot(&a.id));
    assert!(again.path.exists());
    let other = ensure_hot(s, &mut stale, None, &PlainDirs, &mut |_| panic!("ready")).unwrap();
    assert_eq!((other.path, other.warm_ms), (again.path.clone(), None));
}

/// A thread waiting for a tier lock someone else holds gives up when it is stopped (killed, or
/// its client went away), so whoever joins it never waits on that lock.
#[test]
fn a_stopped_pin_gives_up_waiting_for_the_tier() {
    let fx = Fx::new();
    let s = &fx.store;
    let a = fx.with_disk(Some("a"), 1, 1);
    std::fs::remove_file(s.shm_hot(&a.id)).unwrap();
    let held = crate::fsx::try_lock_file(&tier_lock_path(s, &a.id))
        .unwrap()
        .unwrap();
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let waiter = {
        let (store, mut m, stop) = (s.clone(), a.clone(), stop.clone());
        std::thread::spawn(move || {
            crate::boot::with_cancel(stop, || {
                ensure_hot(&store, &mut m, None, &PlainDirs, &mut |_| Ok(())).map(drop)
            })
        })
    };
    std::thread::sleep(std::time::Duration::from_millis(60));
    assert!(!waiter.is_finished(), "it waits for the lock");
    stop.store(true, Ordering::SeqCst);
    let e = waiter.join().unwrap().unwrap_err();
    assert!(
        e.to_string().contains("while waiting for a snapshot's hot tier"),
        "{e}"
    );
    drop(held);
}

/// [`pin_hot`] checks room only for a tier it must warm, evicts on a refusal of either step and
/// returns a refusal nothing more can be evicted for.
#[test]
fn pin_hot_checks_room_for_a_warm_and_evicts_when_refused() {
    let fx = Fx::new();
    let s = &fx.store;
    let mut a = fx.with_disk(Some("a"), 1, 1);
    let id = a.id.clone();
    let short = || PropelError::CapacityExhausted {
        unit: "MiB".into(),
        resource: "tmpfs hot tier RAM".into(),
        need: 8,
        available: 0,
        retry_after_s: 1,
    };
    // Present: no room asked for.
    let r = pin_hot(
        s,
        &mut a,
        None,
        &PlainDirs,
        |_| panic!("no room needed"),
        |_| false,
    )
    .unwrap();
    assert_eq!(r.warm_ms, None);
    drop(r);
    std::fs::remove_file(s.shm_hot(&a.id)).unwrap();
    // Missing: room first, refused once and evicted for; then refused for good.
    let (mut asked, mut evicted) = (0, 0);
    let r = pin_hot(
        s,
        &mut a,
        None,
        &PlainDirs,
        |m| {
            assert_eq!(m.id, id);
            asked += 1;
            if asked == 1 { Err(short()) } else { Ok(()) }
        },
        |_| {
            evicted += 1;
            true
        },
    )
    .unwrap();
    assert!(r.warm_ms.is_some());
    assert_eq!((asked, evicted), (2, 1));
    std::fs::remove_file(&r.path).unwrap();
    drop(r);
    let e = pin_hot(s, &mut a, None, &PlainDirs, |_| Err(short()), |_| false).unwrap_err();
    assert_eq!(e.code(), ErrorCode::CapacityExhausted);
    // The warm itself refused (its hot file's room): evicted for, then returned.
    let refusing = Counting {
        refuse: true,
        ..Counting::default()
    };
    let mut tries = 0;
    let e = pin_hot(
        s,
        &mut a,
        None,
        &refusing,
        |_| Ok(()),
        |_| {
            tries += 1;
            tries < 3
        },
    )
    .unwrap_err();
    assert_eq!((e.code(), tries), (ErrorCode::CapacityExhausted, 3));
}

/// A hot tier in small pages would be better in 2 MiB ones, and its servers can have it as it is: no other snapshot's
/// goes for that.
#[test]
fn pin_hot_evicts_nothing_to_move_a_tier_to_2_mib_pages() {
    let fx = Fx::new();
    let s = &fx.store;
    let small = fx.with_disk(Some("a"), 1, 1);
    let unread = {
        let mut m = small.clone();
        m.artifacts.mem.tiers.hot = None;
        m
    };
    let evicted = |m: &Manifest, falls_back: bool| {
        let env = Counting {
            falls_back,
            ..Counting::default()
        };
        let short = || PropelError::CapacityExhausted {
            unit: "MiB".into(),
            resource: "memory".into(),
            need: 8,
            available: 0,
            retry_after_s: 1,
        };
        let mut asked = 0;
        let evict = |_: &PropelError| {
            asked += 1;
            false
        };
        let want = Some(&HotKind::Hugetlbfs);
        let e = pin_hot(s, &mut m.clone(), want, &env, |_| Err(short()), evict).unwrap_err();
        assert_eq!(e, short());
        asked == 1
    };
    assert!(!evicted(&small, true));
    assert!(!evicted(&unread, true), "another start made it since");
    assert!(evicted(&small, false), "its servers have to have 2 MiB pages");
    std::fs::remove_file(s.shm_hot(&small.id)).unwrap();
    assert!(evicted(&small, true), "it has to be made for any");
}

// ---- spawns queued together -----------------------------------------------------------------

/// A tier's or an instance's RAM in the queue scenarios: what a 4-page Fx snapshot's hot file
/// counts for in an eviction ([`mib_of`]).
const UNIT_MIB: u64 = 8;

/// The host of the queue scenarios: `total` MiB for hot tiers (each file in the tmpfs hot dir)
/// and `live` instances. Refusals name RAM in MiB, as the daemon's do.
struct Room {
    store: Store,
    total: u64,
    live: std::sync::Mutex<u64>,
}

impl Room {
    /// Whether `need` MiB fit beside the hot tiers and `live` instances.
    fn check_with(&self, live: u64, need: u64) -> Result<()> {
        let tiers = std::fs::read_dir(self.store.hot_dir(&HotKind::Tmpfs))
            .map(|rd| rd.flatten().count() as u64)
            .unwrap_or(0);
        let available = self.total.saturating_sub((tiers + live) * UNIT_MIB);
        if available >= need {
            return Ok(());
        }
        Err(PropelError::CapacityExhausted {
            unit: "MiB".into(),
            resource: "4 KiB guest RAM".into(),
            need,
            available,
            retry_after_s: 1,
        })
    }

    /// Room for a hot tier and an instance (a plan's or a re-warm's check).
    fn check_warm(&self) -> Result<()> {
        self.check_with(*self.live.lock().unwrap(), 2 * UNIT_MIB)
    }

    /// An instance admitted (its RAM taken), or refused.
    fn admit(&self) -> Result<()> {
        let mut live = self.live.lock().unwrap();
        self.check_with(*live, UNIT_MIB)?;
        *live += 1;
        Ok(())
    }
}

/// A spawn of `snap` as `daemon::supervisor` runs one: planned (pinned; a refusal polled until
/// `deadline`), launched (`queued`), its pin let go waking the gate, then under its turn pinned
/// again and admitted, evicting idle tiers but its own. Sends `snap` on `admitted` once it is.
fn queued_spawn(
    store: &Store,
    gate: &std::sync::Arc<crate::daemon::gate::Gate>,
    room: &Room,
    snap: &str,
    deadline: std::time::Instant,
    planned: &std::sync::Barrier,
    admitted: &std::sync::mpsc::Sender<String>,
) -> Result<(String, crate::fsx::FileLock)> {
    let _store = store.lock_shared().unwrap();
    let evict = |e: &PropelError| evict_one_for(store, &[snap], &PlainDirs, e).is_some();
    let pin = || {
        let mut m = load(store, snap)?;
        pin_hot(store, &mut m, None, &PlainDirs, |_| room.check_warm(), evict)
    };
    let mut plan = loop {
        match pin() {
            Err(e) if e.code() == ErrorCode::CapacityExhausted && std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            r => break r?,
        }
    };
    let record = instance_of(store, &load(store, snap)?, true);
    planned.wait();
    if plan.unpin() {
        gate.released();
    }
    let hot = gate
        .turn(Some(deadline), crate::daemon::gate::Order::Queued)?
        .admit(|| {
            let hot = pin()?;
            crate::instance::with_eviction(|| room.admit(), evict)?;
            Ok(hot)
        })?;
    set_queued(store, &record.0, false);
    drop(hot);
    admitted.send(snap.to_owned()).unwrap();
    Ok(record)
}

/// Two spawns of two snapshots queued together, room for one instance (and, beside it, one hot
/// tier): whichever is the head of the queue is admitted at once — evicting the tier of the
/// spawn queued behind it, which holds nothing it needs — not when the other's
/// `--wait-capacity` runs out. The other waits, and is admitted (its tier re-warmed) once the
/// first instance is killed.
fn two_spawns_queued_together(both_hot: bool) {
    use std::sync::Barrier;
    use std::time::{Duration, Instant};
    let fx = Fx::new();
    let a = fx.with_disk(Some("a"), 1, 1);
    let b = fx.with_disk(Some("b"), 2, 2);
    if !both_hot {
        assert_eq!(evict_hot_as(&fx.store, &b.id, None, &PlainDirs).unwrap(), Some(4));
    }
    // Two tiers and one instance don't fit; one tier and one instance do.
    let room = Room {
        store: fx.store.clone(),
        total: 2 * UNIT_MIB + UNIT_MIB / 2,
        live: std::sync::Mutex::new(0),
    };
    let gate = crate::daemon::gate::Gate::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    // With both tiers hot, both plans finish before either queues (the deadlock's setting);
    // otherwise the second plan waits for room, as the daemon's polls.
    let planned = Barrier::new(if both_hot { 2 } else { 1 });
    let (tx, rx) = std::sync::mpsc::channel();
    let t0 = Instant::now();
    let (first, second) = std::thread::scope(|sc| {
        let (store, gate, room, planned) = (&fx.store, &gate, &room, &planned);
        let (ta, tb) = (tx.clone(), tx);
        let (ida, idb) = (a.id.as_str(), b.id.as_str());
        let first = sc.spawn(move || queued_spawn(store, gate, room, ida, deadline, planned, &ta));
        if !both_hot {
            // The first one is admitted before the second one plans.
            assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), a.id);
        }
        let second = sc.spawn(move || queued_spawn(store, gate, room, idb, deadline, planned, &tb));
        let head_snap = if both_hot {
            rx.recv_timeout(Duration::from_secs(5))
                .expect("the head waited on the spawn queued behind it")
        } else {
            a.id.clone()
        };
        assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
        let (head, other) = if head_snap == a.id {
            (first, second)
        } else {
            (second, first)
        };
        let (id, lock) = head.join().unwrap().unwrap_or_else(|e| panic!("the head: {e}"));
        // The other is refused room while the head runs, and waits: at the head of the queue,
        // or (its tier to warm) in its plan, which polls.
        let t = Instant::now();
        while both_hot && gate.blocked() == 0 {
            assert!(t.elapsed() < Duration::from_secs(5), "the other never blocked");
            std::thread::sleep(Duration::from_millis(2));
        }
        if !both_hot {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(!other.is_finished());
        // The head's instance is killed: its RAM goes back, the gate retries.
        *room.live.lock().unwrap() -= 1;
        drop(lock);
        let _ = std::fs::remove_dir_all(fx.store.instances().join(&id));
        gate.released();
        other.join().unwrap().unwrap_or_else(|e| panic!("the other: {e}"));
        (head_snap, rx.recv().unwrap())
    });
    assert!(
        Instant::now() < deadline,
        "the other didn't need its whole deadline"
    );
    assert_eq!(*room.live.lock().unwrap(), 1);
    let hot = |id: &str| hot_state(&load(&fx.store, id).unwrap());
    assert_ne!(first, second);
    assert_eq!(hot(&second), HotState::Present, "re-warmed for the second");
    assert_eq!(hot(&first), HotState::None, "evicted for it");
    assert_eq!(gate.waiters(), 0);
}

#[test]
fn two_spawns_queued_together_never_wait_on_each_other() {
    two_spawns_queued_together(false);
}

#[test]
fn two_spawns_of_hot_snapshots_queued_together_never_wait_on_each_other() {
    two_spawns_queued_together(true);
}

/// Sets `p`'s mtime `ago` before now (a file or a directory).
#[cfg(unix)]
fn age(p: &Path, ago: std::time::Duration) {
    std::fs::File::open(p)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - ago)
        .unwrap();
}

// prune runs in the Linux daemon (its report names `/`-separated paths).
#[cfg(unix)]
#[test]
fn prune_spares_unreferenced_files_younger_than_its_grace() {
    let fx = Fx::new();
    let s = &fx.store;
    let live = fx.with_disk(Some("live"), 1, 1);
    let hour = std::time::Duration::from_secs(3600);
    // Unreferenced, all just written: an upload a build is about to use (with its index
    // entries), an image, a recipe record, a patched Paperclip and a world.
    let (young, old) = (Sha256Hex([7; 32]), Sha256Hex([9; 32]));
    for b in [young, old] {
        std::fs::write(s.blob(&b), b"blob").unwrap();
    }
    let h512 = |d: u8| crate::digest::Sha512Hex([d; 64]);
    s.record_sha512(&h512(7), &young);
    s.record_sha512(&h512(9), &old);
    let (k_young, k_old) = (Digest([7; 32]), Digest([9; 32]));
    for k in [k_young, k_old] {
        std::fs::write(s.image(&k), b"image").unwrap();
        std::fs::write(s.image_meta(&k), b"{}").unwrap();
        std::fs::create_dir_all(s.recipe_dir(&k)).unwrap();
        std::fs::create_dir_all(s.patched(&k)).unwrap();
        std::fs::write(s.patched_meta(&k), b"{}").unwrap();
    }
    // The old ones were last written an hour ago. The young image is aged too, but not its
    // record: one young keeps both.
    age(&s.blob(&old), hour);
    age(&s.sha512_index(&h512(9)), hour);
    age(&s.image(&k_old), hour);
    age(&s.image(&k_young), hour);
    age(&s.image_meta(&k_old), hour);
    age(&s.recipe_dir(&k_old), hour);
    age(&s.patched(&k_old), hour);
    age(&s.patched_meta(&k_old), hour);

    // The default grace (what a client sends without one): the young ones stay, and the
    // report says so. (Snapshots kept: the fixtures expire before the real clock.)
    let dry = PruneRequest {
        dry_run: true,
        ..PruneRequest::new(true, true)
    };
    let now = Timestamp::now();
    let r = super::prune(s, &dry, None, now, false, &PlainDirs).unwrap();
    let o = k_old.file_stem();
    let mut want = vec![
        (format!("blobs/sha256/{old}"), PruneReason::Unreferenced),
        (format!("blobs/sha512/{}", h512(9)), PruneReason::Unreferenced),
        (format!("images/{o}.ext4"), PruneReason::Unreferenced),
        (format!("images/{o}.json"), PruneReason::Unreferenced),
        (format!("recipes/{o}"), PruneReason::Unreferenced),
        (format!("patched/{o}"), PruneReason::Unreferenced),
        (format!("patched/{o}.json"), PruneReason::Unreferenced),
    ];
    want.sort();
    assert_eq!(reasons(&r), want);
    let [w] = &r.warnings[..] else {
        panic!("{:?}", r.warnings)
    };
    // The young blob (its index entry not counted), image and record, recipe, patched tree and
    // record.
    assert!(
        w.starts_with("kept 6 unreferenced item(s)") && w.contains("last 600 s"),
        "{w}"
    );

    // An hour later (the old ones two hours old), a grace of three keeps them all; one of 0
    // none.
    let later = now + jiff::SignedDuration::from_hours(1);
    let three_hours = PruneRequest {
        grace_s: Some(3 * 3600),
        ..dry.clone()
    };
    let r = super::prune(s, &three_hours, None, later, false, &PlainDirs).unwrap();
    assert!(r.removed.is_empty(), "{:?}", reasons(&r));
    // A later one, the young ones an hour old: past the default grace.
    let r = super::prune(s, &dry, None, later, false, &PlainDirs).unwrap();
    assert_eq!(r.removed.len(), 2 * want.len(), "{:?}", reasons(&r));
    let none = PruneRequest {
        grace_s: Some(0),
        ..PruneRequest::new(true, true)
    };
    let r = super::prune(s, &none, None, now, false, &PlainDirs).unwrap();
    assert_eq!(r.removed.len(), 2 * want.len(), "{:?}", reasons(&r));
    assert!(r.warnings.is_empty());
    assert!(!s.blob(&young).exists() && s.lookup_sha512(&h512(7)).is_none());
    assert!(s.blob(&Sha256Hex([1; 32])).exists(), "the live snapshot's");
    assert_eq!(find(s, "live", None, now).unwrap(), live);
}

/// A hot tier may leave only when nothing is lost by it and nobody else maps it.
#[test]
fn a_hot_tier_leaves_only_when_nothing_else_needs_it() {
    let fx = Fx::new();
    let s = &fx.store;
    let huge = Some(&HotKind::Hugetlbfs);
    let none: &[crate::instance::Listed] = &[];
    let mut m = fx.with_disk(Some("a"), 1, 1);
    assert_eq!(hot_can_leave(s, &m, huge, none, None), Err(HotStays::OtherKind));
    assert_eq!(
        hot_can_leave(s, &m, None, none, None),
        Ok(()),
        "an eviction takes either kind"
    );
    on_hugetlbfs(&fx, &mut m);
    assert_eq!(hot_can_leave(s, &m, huge, none, None), Ok(()));

    // Who maps it: the one tolerated, another live one, one still queued for capacity.
    let list = || crate::instance::list_here(&s.instances());
    let (mine, _a) = instance_of(s, &m, false);
    assert_eq!(hot_can_leave(s, &m, huge, &list(), Some(&mine)), Ok(()));
    assert_eq!(hot_can_leave(s, &m, huge, &list(), None), Err(HotStays::InUse(1)));
    let (other, _b) = instance_of(s, &m, true);
    assert_eq!(
        hot_can_leave(s, &m, huge, &list(), Some(&mine)),
        Ok(()),
        "queued, it maps nothing"
    );
    set_queued(s, &other, false);
    assert_eq!(
        hot_can_leave(s, &m, huge, &list(), Some(&mine)),
        Err(HotStays::InUse(1))
    );

    // What the snapshot itself says.
    let says = |f: &dyn Fn(&mut Manifest)| {
        let mut x = m.clone();
        f(&mut x);
        hot_can_leave(s, &x, huge, none, None).unwrap_err()
    };
    assert_eq!(says(&|x| x.state = SnapshotState::Invalid), HotStays::NotReady);
    assert_eq!(
        says(&|x| x.lifecycle = crate::manifest::Lifecycle::Other("forever".into())),
        HotStays::Unsupported
    );
    assert_eq!(says(&|x| x.artifacts.mem.tiers.hot = None), HotStays::NoHotTier);
    assert_eq!(
        says(&|x| x.artifacts.mem.bytes += 1),
        HotStays::NoHotTier,
        "the wrong size"
    );
    assert_eq!(says(&|x| x.artifacts.mem.tiers.disk = None), HotStays::NoDiskTier);
    assert_eq!(says(&|x| mark_disk_pending(x)), HotStays::DiskPending);
    // A pending disk tier is named only when writing it is all that is missing.
    let mut pending = m.clone();
    mark_disk_pending(&mut pending);
    assert_eq!(
        hot_can_leave(s, &pending, huge, &list(), Some(&mine)),
        Err(HotStays::InUse(1))
    );
    let elsewhere = fx.store.home.join("elsewhere.mem");
    std::fs::copy(s.hugetlb_hot(&m.id), &elsewhere).unwrap();
    assert_eq!(
        says(&|x| {
            let h = x.artifacts.mem.tiers.hot.as_mut().unwrap();
            h.path = elsewhere.to_string_lossy().into_owned();
        }),
        HotStays::OutsideHotDirs
    );
    for (why, says) in [
        (HotStays::DiskPending, "its disk tier isn't written yet"),
        (HotStays::InUse(1), "in use by 1 other instance"),
        (HotStays::InUse(3), "in use by 3 other instances"),
        (HotStays::Locked, "a restore is mapping it"),
    ] {
        assert_eq!(why.to_string(), says);
    }
}

/// A checkpoint takes its parent's hot file over: the parent keeps only its disk tier, the file
/// is the checkpoint's, byte for byte, and an unwritten one goes back as it was.
#[test]
fn a_parents_hot_tier_is_handed_over_and_given_back() {
    let fx = Fx::new();
    let s = &fx.store;
    let mut p = fx.with_disk(Some("p"), 1, 1);
    let from = on_hugetlbfs(&fx, &mut p);
    let memory = std::fs::read(&from).unwrap();
    let (source, _lock) = instance_of(s, &p, false);
    let to = s.hugetlb_hot("snp_NEW");
    let env = Counting::default();

    // A restore mapping it: not waited for, nothing touched.
    let hold = crate::fsx::lock_file_shared(&tier_lock_path(s, &p.id)).unwrap();
    assert_eq!(
        rehome_take(s, &p.id, &source, &to).unwrap().unwrap_err(),
        HotStays::Locked
    );
    assert!(from.exists() && !to.exists());
    drop(hold);
    // Another instance on it.
    let (_, other) = instance_of(s, &p, false);
    let why = rehome_take(s, &p.id, &source, &to).unwrap().unwrap_err();
    assert_eq!(why, HotStays::InUse(1));
    assert_eq!(load(s, &p.id).unwrap(), p);
    drop(other);

    let take = || rehome_take(s, &p.id, &source, &to).unwrap().unwrap();
    let r = take();
    assert_eq!(
        (r.parent.as_str(), r.path.as_path()),
        (p.id.as_str(), to.as_path())
    );
    assert!(!from.exists() && std::fs::read(&to).unwrap() == memory);
    let now = load(s, &p.id).unwrap();
    assert!(now.artifacts.mem.tiers.hot.is_none() && disk_ready(&now) && !is_lost(&now));
    assert!(env.released.borrow().is_empty(), "no page was freed");

    // Refused before it was written: back where it was, the manifest too.
    assert_eq!(rehome_give_back(s, &r, &env, || false), GaveBack::Returned);
    assert!(!to.exists() && std::fs::read(&from).unwrap() == memory);
    assert_eq!(load(s, &p.id).unwrap(), p);
    assert!(env.released.borrow().is_empty());

    // A restore re-warmed the parent meanwhile: ours is removed, its tier left alone.
    let r = take();
    let mut warmed = load(s, &p.id).unwrap();
    let held = ensure_hot(s, &mut warmed, Some(&HotKind::Tmpfs), &env, &mut |_| Ok(())).unwrap();
    assert!(held.warm_ms.is_some());
    drop(held);
    let warmed = load(s, &p.id).unwrap();
    assert_eq!(rehome_give_back(s, &r, &env, || false), GaveBack::Removed);
    assert!(!to.exists() && !from.exists());
    assert_eq!(*env.released.borrow(), [HotKind::Hugetlbfs]);
    assert_eq!(load(s, &p.id).unwrap(), warmed);
    assert_eq!(hot_state(&warmed), HotState::Present);
}

/// A hand-over that can't move the file, or can't wait to give it back, loses nothing.
#[test]
fn a_hand_over_that_fails_leaves_the_parent_whole() {
    let fx = Fx::new();
    let s = &fx.store;
    let mut p = fx.with_disk(Some("p"), 1, 1);
    let from = on_hugetlbfs(&fx, &mut p);
    let (source, _lock) = instance_of(s, &p, false);
    let e = rehome_take(s, &p.id, &source, &s.home.join("no/such/dir.mem")).unwrap_err();
    assert_eq!(e.code(), ErrorCode::Internal, "{e}");
    assert!(from.exists());
    assert_eq!(load(s, &p.id).unwrap(), p, "its record is back");
    // The daemon stops while a restore holds the tier: removed, not waited for.
    let to = s.hugetlb_hot("snp_NEW");
    let r = rehome_take(s, &p.id, &source, &to).unwrap().unwrap();
    let hold = crate::fsx::try_lock_file(&tier_lock_path(s, &p.id))
        .unwrap()
        .unwrap();
    let env = Counting::default();
    assert_eq!(rehome_give_back(s, &r, &env, || true), GaveBack::Removed);
    assert!(!to.exists() && !from.exists());
    assert_eq!(env.released.borrow().len(), 1);
    drop(hold);
    let now = load(s, &p.id).unwrap();
    assert!(hot_state(&now) == HotState::None && disk_ready(&now));
    // Its snapshot gone meanwhile: nothing to give it back to.
    let mut p = fx.with_disk(Some("q"), 2, 2);
    on_hugetlbfs(&fx, &mut p);
    let (source, _lock) = instance_of(s, &p, false);
    let r = rehome_take(s, &p.id, &source, &to).unwrap().unwrap();
    std::fs::remove_dir_all(s.snapshot_dir(&p.id)).unwrap();
    assert_eq!(rehome_give_back(s, &r, &env, || false), GaveBack::Removed);
    assert!(!to.exists());
}

/// A daemon that dies anywhere in a hand-over: whatever file no manifest records is an orphan
/// its next start sweeps, and the parent still restores (from its disk tier).
#[test]
fn a_crash_during_a_hand_over_leaves_only_orphans() {
    for after_rename in [false, true] {
        let fx = Fx::new();
        let s = &fx.store;
        let mut p = fx.with_disk(Some("p"), 1, 1);
        let from = on_hugetlbfs(&fx, &mut p);
        let to = s.hugetlb_hot(&crate::store::snapshot_id());
        let dump = s.disk_dump_staging("op_1");
        std::fs::create_dir_all(&dump).unwrap();
        std::fs::write(dump.join("mem"), b"half a dump").unwrap();
        if after_rename {
            rehome_take(s, &p.id, "ins_x", &to).unwrap().unwrap();
            assert!(to.exists());
        } else {
            let (_hot, _lock) = drop_hot_record(s, &p.id, Some(&HotKind::Hugetlbfs), None)
                .unwrap()
                .unwrap();
            assert!(from.exists());
        }
        crate::daemon::sweep::run(s);
        assert!(!from.exists() && !to.exists(), "after the rename: {after_rename}");
        assert!(!dump.exists(), "the dump on disk goes too");
        let mut now = load(s, &p.id).unwrap();
        assert!(disk_ready(&now));
        let r = ensure_hot(s, &mut now, Some(&HotKind::Tmpfs), &PlainDirs, &mut |_| Ok(())).unwrap();
        assert!(r.warm_ms.is_some());
    }
}

/// `m` as the base of a server whose memory is so large.
fn into_base(fx: &Fx, m: &Manifest, memory_mib: u32) -> Manifest {
    let mut r: ResolvedRecipe = serde_json::from_slice(&recipe_record(Sha256Hex([1; 32]))).unwrap();
    r.vm.memory_mib = memory_mib;
    let mut m = m.clone();
    m.fingerprint.recipe_hash = r.recipe_hash();
    m.fingerprint_hash = m.fingerprint.hash().unwrap();
    m.name = None;
    let base = crate::layers::BaseOf {
        server: crate::layers::server_key(&r),
        ..crate::layers::tests::a_base(&["A"])
    };
    m.extra.extend(base.mark());
    let dir = fx.store.recipe_dir(&m.fingerprint.recipe_hash);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(store::RECIPE_JSON), serde_json::to_vec(&r).unwrap()).unwrap();
    write_manifest(&fx.store, &m).unwrap();
    m
}

#[test]
fn bases_go_by_rules_of_their_own() {
    let fx = Fx::new();
    let s = &fx.store;
    let base = |seed: u8, memory_mib| into_base(&fx, &fx.with_disk(None, seed, seed), memory_mib);
    let bases = [base(1, 1024), base(2, 1024), base(3, 2048), base(4, 3072)];
    for (m, ago) in bases.iter().zip([5, 4, 3, 90]) {
        restored_ago(s, &m.id, ago);
    }
    let host = host_for(&bases[0]);
    // Nobody waits for one of them after a start.
    assert!(prewarm_candidate(s, bases.iter().cloned()).is_none());

    // The older one of a server, and the third's.
    let by_request = |req: PruneRequest| prune(s, &req, Some(&host), now(), &PlainDirs).unwrap();
    let dry = by_request(PruneRequest {
        dry_run: true,
        keep_last: Some(1),
        ..PruneRequest::default()
    });
    let mut want = [&bases[0], &bases[3]].map(|m| (m.id.clone(), PruneReason::Superseded));
    want.sort();
    let mut said = reasons(&dry);
    said.retain(|(_, why)| *why == PruneReason::Superseded);
    said.sort();
    assert_eq!(said, want, "{dry:?}");

    // One that an instance runs from stays for now, as does one that a build has.
    let live = live_instance(s, &bases[0]);
    let held = crate::fsx::lock_file_shared(&tier_lock_path(s, &bases[3].id)).unwrap();
    let drop_one = |short_of| drop_a_base(s, &[], Some(&host), now(), short_of, &PlainDirs);
    assert_eq!(drop_one(None), None);
    drop(held);
    assert_eq!(drop_one(None), Some(bases[3].id.clone()));
    drop(live);
    std::fs::remove_dir_all(s.instances()).unwrap();
    assert_eq!(drop_one(None), Some(bases[0].id.clone()));
    assert_eq!(drop_one(None), None);

    // Whoever prunes, all of them go when the disk is full.
    let go = AtomicBool::new(false);
    let dry = PruneRequest {
        dry_run: true,
        ..PruneRequest::default()
    };
    for short in [false, true] {
        let own = prune_unasked(s, now(), true, short, &PlainDirs, &go).unwrap();
        let asked = super::prune(s, &dry, Some(&host), now(), short, &PlainDirs).unwrap();
        for r in [own, asked] {
            let is_base = |p: &&Pruned| p.reason == PruneReason::Superseded;
            let why: Vec<_> = r
                .removed
                .iter()
                .filter(is_base)
                .map(|p| p.detail.clone())
                .collect();
            let all = vec![Some("a base: the host is short of room".to_owned()); 2];
            assert_eq!(why, if short { all } else { vec![] });
        }
    }
}

/// What a requested prune never removes, or was told to keep, it keeps of the bases too.
#[test]
fn a_requested_prune_keeps_the_bases_that_it_would_keep_as_snapshots() {
    let fx = Fx::new();
    let s = &fx.store;
    let base = into_base(&fx, &fx.with_disk(None, 1, 1), 1024);
    restored_ago(s, &base.id, 1);
    let host = host_for(&base);
    let pruned = |keep_stale, host: &HostFacts| {
        let req = PruneRequest {
            dry_run: true,
            ..PruneRequest::new(false, keep_stale)
        };
        let r = prune(s, &req, Some(host), now(), &PlainDirs).unwrap();
        let mut gone = reasons(&r);
        gone.retain(|(what, _)| what.starts_with("snp_"));
        (gone, r.warnings)
    };
    let nothing = (vec![], vec![]);
    assert_eq!(pruned(false, &host), nothing);
    // Another kernel's: no build here restores it again.
    let mut newer = host.clone();
    newer.host_kernel.release = "7.0.0".into();
    let (gone, _) = pruned(false, &newer);
    assert_eq!(gone, [(base.id.clone(), PruneReason::Superseded)]);
    assert_eq!(pruned(true, &newer), nothing);
    // Another backend's: one does once the host is switched back.
    let mut gvisor = host.clone();
    gvisor.vmm.name = "gvisor".into();
    let (gone, warnings) = pruned(false, &gvisor);
    assert!(gone.is_empty(), "{gone:?}");
    assert!(
        warnings[0].contains("built for the firecracker backend"),
        "{warnings:?}"
    );
    // One that a newer version made is its to judge.
    let mut newer = base.clone();
    newer.state = SnapshotState::Other("dreaming".into());
    write_manifest(s, &newer).unwrap();
    assert_eq!(pruned(false, &host).0, []);
}

/// Whatever is short, a request gets the room of a base before that of anything of a user's.
#[test]
fn a_base_goes_before_the_users_hot_tiers() {
    let fx = Fx::new();
    let s = &fx.store;
    let short = |resource: &str, need: u64| PropelError::CapacityExhausted {
        unit: "MiB".into(),
        resource: resource.into(),
        need,
        available: 0,
        retry_after_s: 1,
    };
    let disk = format!("{}/x", hot::DUMP_SPACE);
    let (user, env) = (fx.with_disk(Some("a"), 1, 1), Counting::default());
    // 6 MiB of RAM, where its hot file has holes, and more than 4 of the disk.
    let base = |seed, memory_mib| {
        let mut m = into_base(&fx, &fx.with_disk(None, seed, seed), memory_mib);
        m.artifacts.mem.bytes = 12 << 20;
        let mut hot = std::fs::File::create(s.shm_hot(&m.id)).unwrap();
        hot.write_all(&vec![1; 6 << 20]).unwrap();
        hot.set_len(12 << 20).unwrap();
        std::fs::write(s.snapshot_dir(&m.id).join("more"), vec![1; 4 << 20]).unwrap();
        write_manifest(s, &m).unwrap();
        m
    };
    let evict =
        |except: &[&str], resource: &str, need| evict_one_for(s, except, &env, &short(resource, need));

    // What a file has data in: its holes give nothing back. Not every system makes some.
    let back = |m: &Manifest| given_back_by(m.artifacts.mem.tiers.hot.as_ref().unwrap());
    let users = crate::hugepool::pages_for_bytes(back(&user)) * crate::backing::HUGEPAGE_MIB;
    let first = base(2, 1024);
    let firsts = back(&first) >> 20;
    if cfg!(target_os = "linux") {
        assert_eq!(firsts, 6);
    }
    // Beside what the user's takes. Of the disk a hot tier in RAM is no part.
    for (resource, all) in [("RAM", users + firsts), (disk.as_str(), users + 4)] {
        assert!(eviction_could_help(s, &[], &env, &short(resource, all)));
        assert!(!eviction_could_help(
            s,
            &[&*first.id],
            &env,
            &short(resource, all)
        ));
        assert_eq!(evict(&[], resource, all + 1), None, "all of it wouldn't do");
    }
    // Two bases: the longer unused first, but not the one that the request starts from.
    let next = base(3, 2048);
    restored_ago(s, &first.id, 2);
    restored_ago(s, &next.id, 9);
    assert_eq!(evict(&[&*next.id], "RAM", 1), Some(first.id));
    assert_eq!(evict(&[], &disk, 1), Some(next.id));
    assert_eq!(evict(&[], "RAM", 1), Some(user.id.clone()));
    assert_eq!(hot_state(&load(s, &user.id).unwrap()), HotState::None);

    // One that takes nothing of what is short stays.
    let mut cold = base(4, 1024);
    evict_idle(s, &cold.id, "a test", &env).unwrap();
    cold = load(s, &cold.id).unwrap();
    assert_eq!(
        (taken_by(s, &cold, Resource::Memory.into()), evict(&[], "RAM", 1)),
        (0, None)
    );
    assert_eq!(
        drop_a_base(s, &[], None, now(), Some(Resource::Disk), &env),
        Some(cold.id)
    );
}

/// A base has a hot tier if a server of it ran. For want of 2 MiB pages alone it is no more use than a user's.
#[test]
fn for_want_of_2_mib_pages_alone_a_base_in_small_ones_stays() {
    let fx = Fx::new();
    let s = &fx.store;
    let base = |seed, memory_mib| {
        let mut m = into_base(&fx, &fx.with_disk(None, seed, seed), memory_mib);
        m.artifacts.mem.bytes = 4 << 20;
        std::fs::write(s.shm_hot(&m.id), vec![1; 4 << 20]).unwrap();
        write_manifest(s, &m).unwrap();
        m
    };
    let (small, mut huge) = (base(1, 1024), base(2, 2048));
    on_hugetlbfs(&fx, &mut huge);
    let short = |resource: &str, need| PropelError::CapacityExhausted {
        unit: "pages".into(),
        resource: resource.into(),
        need,
        available: 0,
        retry_after_s: 1,
    };
    let in_pieces = |need| short("memory (the host could make only 1 of 2 2 MiB pages)", need);
    let env = |falls_back| Counting {
        falls_back,
        ..Counting::default()
    };
    let (falls_back, refuses) = (env(true), env(false));

    // It isn't counted on either.
    let helps = |env: &Counting, e: &PropelError| eviction_could_help(s, &[], env, e);
    assert!(helps(&falls_back, &in_pieces(2)) && !helps(&falls_back, &in_pieces(3)));
    assert!(helps(&falls_back, &short("memory", 4)) && helps(&refuses, &in_pieces(4)));

    let gone = |env: &Counting, e: &PropelError| evict_one_for(s, &[], env, e);
    assert_eq!(gone(&falls_back, &in_pieces(2)), Some(huge.id));
    assert_eq!(gone(&falls_back, &in_pieces(2)), None);
    assert!(s.snapshot_dir(&small.id).exists());
    assert_eq!(gone(&refuses, &in_pieces(2)), Some(small.id));
}

/// Nor may one keep a hibernate, a build or a checkpoint from the disk that these stage a dump on.
#[test]
fn a_base_gives_a_dump_its_space() {
    let fx = Fx::new();
    let s = &fx.store;
    let (user, env) = (fx.with_disk(Some("a"), 1, 1), Counting::default());
    let bases = [2, 3].map(|seed| {
        let m = into_base(&fx, &fx.with_disk(None, seed, seed), u32::from(seed) << 10);
        std::fs::write(s.snapshot_dir(&m.id).join("more"), vec![1; 4 << 20]).unwrap();
        restored_ago(s, &m.id, seed.into());
        m
    });
    let is_there = |m: &Manifest| s.snapshot_dir(&m.id).exists();
    // Refused for as long as more than `left` bases are there.
    let dump = |left: usize, need_mib: u64| {
        with_space_of_bases(s, &env, || {
            let there = bases.iter().filter(|m| is_there(m)).count();
            if there > left {
                return Err(hot::no_dump_space("/x", (need_mib << 20) + (1 << 30), 1 << 30));
            }
            Ok(there)
        })
    };
    // All of them wouldn't do, or RAM is what is short.
    assert!(dump(1, 9).is_err() && bases.iter().all(is_there));
    let ram = || -> Result<()> {
        Err(PropelError::CapacityExhausted {
            unit: "MiB".into(),
            resource: "RAM".into(),
            need: 1,
            available: 0,
            retry_after_s: 1,
        })
    };
    assert!(with_space_of_bases(s, &env, ram).is_err() && bases.iter().all(is_there));
    // One that a build has restored can't go, so the other one alone wouldn't do either.
    let held = crate::fsx::lock_file_shared(&tier_lock_path(s, &bases[0].id)).unwrap();
    assert!(dump(0, 5).is_err() && bases.iter().all(is_there));
    drop(held);
    // The longer unused first, and no more than it takes.
    assert_eq!(dump(1, 5).unwrap(), 1);
    assert!(is_there(&bases[0]) && !is_there(&bases[1]));
    assert_eq!(dump(0, 1).unwrap(), 0);
    // Nothing of a user's goes for it.
    assert!(with_space_of_bases(s, &env, || Err::<(), _>(hot::no_dump_space("/x", 1, 0))).is_err());
    assert_ne!(hot_state(&load(s, &user.id).unwrap()), HotState::None);
}

#[test]
fn what_is_remembered_of_a_server_goes_when_it_wasnt_built_for_long() {
    let fx = Fx::new();
    let s = &fx.store;
    let record = |n: u8, days: u64| {
        let key = crate::digest::Digest([n; 32]);
        crate::layers::remember(s, &key, &key, |_| ()).unwrap();
        let p = s.layers_record(&key);
        let at = std::time::SystemTime::now() - std::time::Duration::from_secs(days * 86_400);
        // Windows lets nobody set it who can only read.
        let f = std::fs::File::options().write(true).open(&p).unwrap();
        f.set_modified(at).unwrap();
        p
    };
    let (old, young) = (record(1, 31), record(2, 29));
    let go = AtomicBool::new(false);
    prune_unasked(s, Timestamp::now(), false, false, &PlainDirs, &go).unwrap();
    assert!(!old.exists() && young.exists());
}
