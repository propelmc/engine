use super::*;
use crate::digest::Sha256Hex;
use crate::manifest::tests::sample;
use crate::volume::{self, VolumeOps};
use std::path::Path;

struct Copy;

impl VolumeOps for Copy {
    fn clone_image(&self, src: &Path, dst: &Path) -> crate::Result<()> {
        std::fs::copy(src, dst)
            .map(drop)
            .map_err(crate::PropelError::internal)
    }
    fn grow(&self, _img: &Path, _mib: u64) -> crate::Result<()> {
        Ok(())
    }
}

fn host() -> HostFacts {
    let f = sample().fingerprint;
    HostFacts {
        vmm: f.vmm,
        host_kernel: f.host_kernel,
        cpu_fingerprint: f.cpu_fingerprint,
        arch: crate::manifest::Arch::X86_64,
        assets_hash: f.assets_hash,
    }
}

struct Env {
    d: tempfile::TempDir,
    store: Store,
    vol: VolumeRecord,
    rootfs: InstalledFile,
}

fn env() -> Env {
    let d = tempfile::tempdir().unwrap();
    let store = Store::new(&d.path().join("home"), &d.path().join("run"));
    let img = store.image(&crate::digest::Digest([1; 32]));
    std::fs::create_dir_all(store.images_dir()).unwrap();
    std::fs::write(&img, vec![1u8; 1 << 20]).unwrap();
    let mut t = sample();
    t.artifacts.images[1].path = img.display().to_string();
    t.artifacts.images[1].bytes = 1 << 20;
    let vol = volume::create(&store, &t, Some("smp"), 8, &Copy).unwrap();
    let rootfs_path = crate::assets::AssetStore::new(&store.home).rootfs(&t.fingerprint.assets_hash);
    std::fs::create_dir_all(rootfs_path.parent().unwrap()).unwrap();
    std::fs::write(&rootfs_path, b"root").unwrap();
    let rootfs = InstalledFile {
        sha256: Sha256Hex::of(b"root"),
        bytes: 4,
        path: rootfs_path,
    };
    Env {
        d,
        store,
        vol,
        rootfs,
    }
}

const UFFD: Option<MemoryBacking> = Some(MemoryBacking::Uffd4k);

/// What the server asked for first when it last woke.
fn asked() -> crate::first::First {
    crate::first::First::unknown(2 << 20).next(vec![1, 0])
}

/// Hibernates `e.vol` at its current generation: a committed snapshot and the volume pointing
/// at it, as a hibernate leaves them.
fn hibernate(e: &Env) -> Manifest {
    hibernate_as(e, None)
}

/// [`hibernate`], its memory kept as a hot tier of `kept`.
fn hibernate_as(e: &Env, kept: Option<&HotKind>) -> Manifest {
    let lease = volume::acquire(&e.store, &e.vol.id).unwrap();
    let g = lease.advance("ins_01JQ9Z0000000000000000000A").unwrap();
    let v = lease.record().unwrap();
    let mut m = hibernate_manifest(
        &v,
        g,
        &host(),
        &e.rootfs,
        "ins_01JQ9Z0000000000000000000A",
        Some(42),
        5,
    );
    let vmstate = e.d.path().join("vmstate");
    std::fs::write(&vmstate, b"state").unwrap();
    // Staged on disk, as a hibernate short of RAM does (a build's tests cover RAM).
    let staged = crate::staging::Staged::on_disk(&e.store, "hibernate-x", 4 << 20).unwrap();
    let mem = staged.dir().mem();
    let f = std::fs::OpenOptions::new().write(true).open(&mem).unwrap();
    // (As the VM host does: on macOS the file made ahead is empty.)
    f.set_len(4 << 20).unwrap();
    crate::fsx::write_all_at(&f, &[9], 3 << 20).unwrap();
    let files = crate::vm::SnapshotFiles {
        vmstate: vmstate.clone(),
        mem,
        pages_meta: None,
        create_ms: 1.0,
        never_loaded: 0,
    };
    let report = crate::snapshots::commit_hibernate(
        &e.store,
        &mut m,
        &vmstate,
        staged.dump(&files),
        Some(&asked()),
        &crate::store::op_id(),
        kept.map(|k| {
            (
                k,
                &crate::snapshots::hot::PlainDirs as &dyn crate::snapshots::hot::HotEnv,
            )
        }),
    )
    .unwrap();
    assert_eq!(
        matches!(report, crate::snapshots::HibernateReport::Kept(n) if n == 2 << 20),
        kept.is_some()
    );
    assert_eq!(m.stats["staging"], "disk");
    assert_eq!(m.artifacts.mem.nonzero_bytes, 2 << 20);
    lease.sleep(&m.id).unwrap();
    m
}

#[test]
fn the_hibernate_manifest_binds_the_snapshot_to_the_volume_generation() {
    let e = env();
    let m = hibernate_manifest(&e.vol, 7, &host(), &e.rootfs, "ins_x", None, 3);
    assert!(crate::store::is_snapshot_id(&m.id));
    assert_ne!(m.id, e.vol.template.id);
    assert_eq!((m.name.clone(), m.lifecycle.clone()), (None, Lifecycle::Durable));
    assert_eq!(m.fingerprint.disk_mode, DiskMode::DurableVolume);
    let g = m.fingerprint.disk_generation.as_ref().unwrap();
    assert_eq!((g.volume_id.as_str(), g.generation), (e.vol.id.as_str(), 7));
    assert_eq!(m.artifacts.images.len(), 1);
    assert_eq!(m.artifacts.images[0].role, ImageRole::Rootfs);
    assert_eq!(m.max_age_s, HIBERNATE_MAX_AGE_S);
    assert_eq!(m.stats[STAT_VOLUME], json!(e.vol.id));
    assert!(!m.stats.contains_key(crate::build::SNAPSHOT_LOG_OFFSET));
    assert_eq!(m.extra["lineage"]["kind"], "hibernate");
    assert_eq!(crate::checkpoint::metadata_version(&m), 3);
    assert_eq!(ports(&e.vol), [25565, 8123]);
    assert_eq!(egress(&e.vol), LaunchEgress::None);
    let mut nat = e.vol.clone();
    nat.template.guest.egress = crate::recipe::Egress::Nat;
    assert_eq!(egress(&nat), LaunchEgress::Nat);
}

/// With nobody through the forwarder, the server's own count decides (players behind a network
/// group's proxy); a status without one is unknown, never 0, and no status an error of its own. The
/// server isn't asked while the forwarder has players.
#[test]
fn a_hibernate_counts_the_players_the_server_lists_too() {
    let status =
        |n: serde_json::Value| Ok(json!({"version": {"protocol": 774}, "players": {"online": n, "max": 20}}));
    assert_eq!(players_online(0, || status(json!(2))), Ok(Some(2)));
    assert_eq!(players_online(3, || panic!("asked")), Ok(Some(3)));
    // A status without a usable count says nothing: a plain hibernate refuses on it.
    assert_eq!(players_online(0, || status(json!("x"))), Ok(None));
    assert_eq!(players_online(0, || Ok(json!({"version": {}}))), Ok(None));
    assert_eq!(players_online(0, || status(json!(0))), Ok(Some(0)));
    let busy = || crate::vm::silent("ins_1", std::time::Duration::from_secs(10));
    assert_eq!(players_online(0, || Err(busy())), Err(busy()));
}

/// A player only the server lists is asked about again until the deadline (one who just left
/// drops off its list); forwarded players and a silent server count at once.
#[test]
fn a_hibernate_waits_briefly_for_players_only_the_server_lists() {
    use std::time::{Duration, Instant};
    let later = Instant::now() + Duration::from_secs(60);
    let poll = Duration::from_millis(1);
    let script = |answers: Vec<(usize, Option<usize>)>| {
        let mut it = answers.into_iter();
        let asked = std::rc::Rc::new(std::cell::Cell::new(0));
        let n = std::rc::Rc::clone(&asked);
        (
            move || {
                n.set(n.get() + 1);
                Ok(it.next().expect("asked too often"))
            },
            asked,
        )
    };
    // Left: the server's list empties.
    let (ask, asked) = script(vec![(0, Some(1)), (0, Some(1)), (0, Some(0))]);
    assert_eq!(players_settled(ask, later, poll), Ok(Some(0)));
    assert_eq!(asked.get(), 3);
    // Forwarded, or nobody can say: at once.
    let (ask, asked) = script(vec![(2, Some(2))]);
    assert_eq!(players_settled(ask, later, poll), Ok(Some(2)));
    assert_eq!(asked.get(), 1);
    let (ask, _) = script(vec![(0, None)]);
    assert_eq!(players_settled(ask, later, poll), Ok(None));
    // One who joined through the forwarder meanwhile ends the wait.
    let (ask, _) = script(vec![(0, Some(1)), (1, Some(1))]);
    assert_eq!(players_settled(ask, later, poll), Ok(Some(1)));
    // Still listed at the deadline (behind a proxy): counted.
    let mut asked = 0;
    let n = players_settled(
        || {
            asked += 1;
            Ok((0, Some(1)))
        },
        Instant::now() + Duration::from_millis(20),
        poll,
    );
    assert_eq!(n, Ok(Some(1)));
    assert!(asked > 1);
}

/// A re-attach (a new record at 0) restoring a snapshot whose guest served version 5 pushes 6;
/// a record ahead of it wins, and a cold boot has only the record to go past.
#[test]
fn a_restore_pushes_past_the_metadata_version_its_snapshot_serves() {
    let e = env();
    let m = hibernate(&e);
    let restore = WakePath::Restore(Box::new(m), MemoryBacking::Uffd4k);
    assert_eq!(next_metadata_version(0, &restore), 6);
    assert_eq!(next_metadata_version(9, &restore), 10);
    assert_eq!(next_metadata_version(0, &WakePath::ColdBoot("x".into())), 1);
    assert_eq!(next_metadata_version(4, &WakePath::ColdBoot("x".into())), 5);
}

#[test]
fn a_committed_snapshot_is_disk_tier_only_and_restorable_from_chunks() {
    let e = env();
    let m = hibernate(&e);
    let loaded = crate::snapshots::load(&e.store, &m.id).unwrap();
    assert_eq!(loaded, m);
    assert!(m.artifacts.mem.tiers.hot.is_none());
    let disk = m.artifacts.mem.tiers.disk.as_ref().unwrap();
    assert_eq!(disk.state, crate::manifest::DiskTierState::Ready);
    assert_eq!(m.artifacts.mem.bytes, 4 << 20);
    assert_eq!(
        m.artifacts.mem.nonzero_bytes,
        2 << 20,
        "one 2 MiB page holds data"
    );
    assert_eq!(m.stats[crate::build::SNAPSHOT_LOG_OFFSET], json!(42));
    // The chunks serve the memory back, page for page.
    let dir = e.store.snapshot_dir(&m.id);
    assert_eq!(crate::first::First::read(&dir, 2 << 20), asked());
    let src = crate::pagesource::ChunkSource::open(&dir).unwrap();
    use crate::pagesource::PageSource;
    assert_eq!(src.len(), 4 << 20);
    let mut buf = vec![0u8; 4096];
    src.read_at(3 << 20, &mut buf).unwrap();
    assert_eq!(buf[0], 9);
    // Nothing is left in staging.
    assert_eq!(
        std::fs::read_dir(e.store.snapshot_staging("x").parent().unwrap())
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn a_wake_restores_only_the_committed_eligible_snapshot() {
    let e = env();
    let h = host();
    let cold = |p: WakePath| match p {
        WakePath::ColdBoot(why) => why,
        WakePath::Restore(m, _) => panic!("restored {}", m.id),
    };
    // A fresh volume has nothing to restore.
    let why = cold(wake_path(&e.store, &e.vol, InstanceState::Asleep, &h, UFFD));
    assert!(why.contains("no committed"), "{why}");
    let m = hibernate(&e);
    let v = volume::load(&e.store, &e.vol.id).unwrap();
    match wake_path(&e.store, &v, InstanceState::Asleep, &h, UFFD) {
        WakePath::Restore(r, _) => assert_eq!(r.id, m.id),
        WakePath::ColdBoot(why) => panic!("{why}"),
    }
    assert!(cold(wake_path(&e.store, &v, InstanceState::Stopped, &h, UFFD)).contains("stopped"));
    assert!(cold(wake_path(&e.store, &v, InstanceState::Asleep, &h, None)).contains("userfaultfd"));
    // Another host: ineligible.
    let mut other = h.clone();
    other.host_kernel.release = "other".into();
    assert!(cold(wake_path(&e.store, &v, InstanceState::Asleep, &other, UFFD)).contains("not eligible"));
    // The generation moved (a writer advanced it): stale, never restored.
    let lease = volume::acquire(&e.store, &e.vol.id).unwrap();
    lease.advance("ins_01JQ9Z0000000000000000000B").unwrap();
    drop(lease);
    let moved = volume::load(&e.store, &e.vol.id).unwrap();
    let why = cold(wake_path(&e.store, &moved, InstanceState::Asleep, &h, UFFD));
    assert!(why.contains("fingerprint.disk_generation"), "{why}");
    // A deleted snapshot falls back to a cold boot.
    std::fs::remove_dir_all(e.store.snapshot_dir(&m.id)).unwrap();
    let why = cold(wake_path(&e.store, &v, InstanceState::Asleep, &h, UFFD));
    assert!(why.contains(&m.id), "{why}");
}

#[test]
fn a_hibernate_may_keep_its_memory_on_disk_for_the_wake_to_map() {
    assert_eq!(wake_backing(&HotKind::Disk, false), Some(MemoryBacking::File4k));
    assert_eq!(wake_backing(&HotKind::Tmpfs, true), UFFD);
    assert_eq!(wake_backing(&HotKind::Hugetlbfs, false), None);

    let e = env();
    let m = hibernate_as(&e, Some(&HotKind::Disk));
    let hot = m.artifacts.mem.tiers.hot.as_ref().unwrap();
    assert_eq!(hot.kind, HotKind::Disk);
    assert_eq!(
        std::path::Path::new(&hot.path),
        e.store.hot_path(&HotKind::Disk, &m.id)
    );
    let mem = std::fs::read(&hot.path).unwrap();
    assert_eq!((mem.len(), mem[3 << 20]), (4 << 20, 9));
    // Its disk tier is a background job's; until then the wake has the hot file.
    assert!(crate::snapshots::disk_pending(&m));
    let v = volume::load(&e.store, &e.vol.id).unwrap();
    let wake = || {
        wake_path(
            &e.store,
            &v,
            InstanceState::Asleep,
            &host(),
            Some(MemoryBacking::File4k),
        )
    };
    assert!(matches!(wake(), WakePath::Restore(r, _) if r.id == m.id));
    std::fs::remove_file(&hot.path).unwrap();
    assert!(matches!(wake(), WakePath::ColdBoot(why) if why.contains("not eligible")));
}

#[test]
fn prune_retires_hibernate_snapshots_by_generation_never_by_count() {
    let e = env();
    let first = hibernate(&e);
    let second = hibernate(&e);
    let store = &e.store;
    let prune = |req: &propel_proto::api::PruneRequest| {
        crate::snapshots::prune(
            store,
            req,
            Some(&host()),
            Timestamp::now(),
            false,
            &crate::snapshots::hot::PlainDirs,
        )
        .unwrap()
    };
    let removed = |r: &crate::snapshots::PruneReport| -> Vec<String> {
        r.removed
            .iter()
            .filter(|p| p.what.starts_with("snp_") || p.what.contains("snp_"))
            .map(|p| p.what.clone())
            .collect()
    };
    // --keep-last never counts them: both survive (the first is stale, but --keep-stale keeps it).
    let r = prune(&propel_proto::api::PruneRequest {
        keep_last: Some(1),
        keep_stale: true,
        ..Default::default()
    });
    assert!(removed(&r).is_empty(), "{:?}", r.removed);
    // With the volume's record unreadable, nothing says which one it commits: both are kept.
    let rec = store.home.join("volumes").join(&e.vol.id).join("volume.json");
    let good = std::fs::read(&rec).unwrap();
    std::fs::write(&rec, b"{").unwrap();
    let r = prune(&propel_proto::api::PruneRequest::default());
    assert!(removed(&r).is_empty(), "{:?}", r.removed);
    assert!(
        r.warnings
            .iter()
            .any(|w| w.contains(&first.id) && w.contains("unreadable")),
        "{:?}",
        r.warnings
    );
    std::fs::write(&rec, good).unwrap();
    // A plain prune removes the superseded one (its generation moved on, so it is stale) and
    // keeps the committed one.
    let r = prune(&propel_proto::api::PruneRequest::default());
    let gone = removed(&r);
    assert!(gone.iter().any(|w| w.contains(&first.id)), "{gone:?}");
    assert!(!gone.iter().any(|w| w.contains(&second.id)), "{gone:?}");
    assert!(crate::snapshots::load(store, &second.id).is_ok());
    // On another host (an upgrade moved the kernel) the committed one is stale, yet the volume
    // still names it: kept, with a warning, as `rm` refuses it.
    let mut other = host();
    other.host_kernel.release = "other".into();
    let r = crate::snapshots::prune(
        store,
        &propel_proto::api::PruneRequest::default(),
        Some(&other),
        Timestamp::now(),
        false,
        &crate::snapshots::hot::PlainDirs,
    )
    .unwrap();
    assert!(removed(&r).is_empty(), "{:?}", r.removed);
    assert!(
        r.warnings
            .iter()
            .any(|w| w.contains(&second.id) && w.contains("volume")),
        "{:?}",
        r.warnings
    );
    assert!(crate::snapshots::load(store, &second.id).is_ok());
}

#[test]
fn an_asleep_wake_needs_the_store_its_snapshot_s_memory_is_only_in() {
    use crate::manifest::{RemoteTier, RemoteTierState};
    let e = env();
    let h = host();
    // Nothing committed, or a snapshot restorable here: no store needed.
    assert_eq!(store_needed(&e.store, &e.vol, InstanceState::Asleep, &h), None);
    let mut m = hibernate(&e);
    let v = volume::load(&e.store, &e.vol.id).unwrap();
    assert_eq!(store_needed(&e.store, &v, InstanceState::Asleep, &h), None);
    // Its memory only in an object store this daemon has no credentials for.
    m.artifacts.mem.tiers.disk = None;
    m.artifacts.mem.tiers.remote = Some(RemoteTier {
        state: RemoteTierState::Ready,
        store: "https://s3.example.com/bkt".into(),
        key_prefix: "propel/snapshots/fp/x".into(),
        format: crate::chunks::FORMAT.into(),
        page_bytes: crate::chunks::DEFAULT_PAGE_BYTES,
        compression: crate::chunks::COMPRESSION.into(),
        index_sha256: Sha256Hex([1; 32]),
        chunks_sha256: Sha256Hex([2; 32]),
        bytes: 1,
        public: false,
        trusted: false,
        extra: Default::default(),
    });
    crate::snapshots::write_manifest(&e.store, &m).unwrap();
    assert_eq!(
        store_needed(&e.store, &v, InstanceState::Asleep, &h),
        Some(m.id.clone())
    );
    // Only an asleep instance is held back; a daemon with that store restores it.
    assert_eq!(store_needed(&e.store, &v, InstanceState::Stopped, &h), None);
    let there = e
        .store
        .clone()
        .with_remote(Some("https://s3.example.com/bkt".into()));
    assert_eq!(store_needed(&there, &v, InstanceState::Asleep, &h), None);
    // Another reason besides (another host): a cold boot, as before.
    let mut other = h.clone();
    other.host_kernel.release = "other".into();
    assert_eq!(store_needed(&e.store, &v, InstanceState::Asleep, &other), None);
}

/// Awake a server has a memory of its own: what isn't zero of it is loaded, or all where nobody knows.
#[test]
fn a_wake_is_counted_with_what_it_loads() {
    let e = env();
    let mut m = hibernate(&e);
    m.artifacts.mem.nonzero_bytes = 830 << 20;
    let loads = |m: &Manifest, backing| WakePath::Restore(Box::new(m.clone()), backing).loads();
    assert_eq!(loads(&m, MemoryBacking::Uffd4k), Loads::Bytes(830 << 20));
    assert_eq!(loads(&m, MemoryBacking::File4k), Loads::Nothing);
    m.artifacts.mem.nonzero_bytes = 0;
    assert_eq!(loads(&m, MemoryBacking::Uffd4k), Loads::Whole);
    assert_eq!(WakePath::ColdBoot("x".into()).loads(), Loads::Whole);
}
