use super::*;
use crate::manifest::ImageRole;
use crate::manifest::tests::sample;
use std::cell::RefCell;

/// Copies and grows with plain file operations, recording what it was asked.
#[derive(Default)]
struct Fake {
    calls: RefCell<Vec<String>>,
    fail_grow: bool,
}

impl VolumeOps for Fake {
    fn clone_image(&self, src: &Path, dst: &Path) -> Result<()> {
        self.calls.borrow_mut().push(format!("clone {}", src.display()));
        std::fs::copy(src, dst)
            .map(drop)
            .map_err(|e| PropelError::io("copy", src, e))
    }
    fn grow(&self, img: &Path, mib: u64) -> Result<()> {
        self.calls.borrow_mut().push(format!("grow {mib}"));
        if self.fail_grow {
            return Err(PropelError::Internal("resize2fs failed".into()));
        }
        std::fs::File::options()
            .write(true)
            .open(img)
            .and_then(|f| f.set_len(mib << 20))
            .map_err(|e| PropelError::io("grow", img, e))
    }
}

struct Env {
    _d: tempfile::TempDir,
    store: Store,
    template: Manifest,
}

fn env() -> Env {
    let d = tempfile::tempdir().unwrap();
    let store = Store::new(&d.path().join("home"), &d.path().join("run"));
    let img = store.image(&crate::digest::Digest([7; 32]));
    std::fs::create_dir_all(store.images_dir()).unwrap();
    std::fs::write(&img, vec![7u8; 3 << 20]).unwrap();
    let mut template = sample();
    let server = template
        .artifacts
        .images
        .iter_mut()
        .find(|i| i.role == ImageRole::Server)
        .unwrap();
    server.path = img.display().to_string();
    server.bytes = 3 << 20;
    Env {
        _d: d,
        store,
        template,
    }
}

#[test]
fn create_clones_the_server_image_grows_it_and_starts_at_generation_zero() {
    let e = env();
    let ops = Fake::default();
    let v = create(&e.store, &e.template, Some("smp"), 16, &ops).unwrap();
    assert!(is_volume_id(&v.id));
    assert_eq!(
        ops.calls.borrow().as_slice(),
        [
            format!("clone {}", e.template.artifacts.images[1].path),
            "grow 16".into()
        ]
    );
    assert_eq!(
        (v.generation, v.lease.clone(), v.committed_snapshot.clone()),
        (0, None, None)
    );
    assert_eq!(v.bytes, 16 << 20);
    assert_eq!(v.cloned_from.as_ref().unwrap().snapshot, e.template.id);
    assert_eq!(v.server.as_ref().unwrap().kind, "paper");
    assert_eq!(v.template, e.template);
    let disk_bytes = std::fs::read(disk(&e.store, &v.id)).unwrap();
    assert_eq!(&disk_bytes[..4], &[7, 7, 7, 7]);
    assert_eq!(load(&e.store, &v.id).unwrap(), v);
    // Nothing of the staging dir is left (the names lock stays).
    let names: Vec<_> = std::fs::read_dir(e.store.home.join("volumes"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n != NAMES_LOCK)
        .collect();
    assert_eq!(names, std::slice::from_ref(&v.id));
    let view = v.view(Some("ins_x".into()));
    assert_eq!(
        (view.id.as_str(), view.instance.as_deref()),
        (v.id.as_str(), Some("ins_x"))
    );
    assert_eq!(v.label(), "smp");
}

#[test]
fn create_refuses_bad_names_sizes_templates_and_cleans_up_a_failure() {
    let e = env();
    let ops = Fake::default();
    let first = create(&e.store, &e.template, None, 8, &ops).unwrap();
    assert_eq!(first.label(), first.id);
    create(&e.store, &e.template, Some("smp"), 8, &ops).unwrap();
    let code = |r: Result<VolumeRecord>| r.unwrap_err().code();
    use propel_proto::ErrorCode as C;
    assert_eq!(
        code(create(&e.store, &e.template, Some("smp"), 8, &ops)),
        C::NameConflict
    );
    assert_eq!(
        code(create(&e.store, &e.template, Some("Bad Name"), 8, &ops)),
        C::InvalidArgument
    );
    assert_eq!(
        code(create(&e.store, &e.template, Some("vol_x"), 8, &ops)),
        C::InvalidArgument
    );
    assert_eq!(
        code(create(&e.store, &e.template, None, 2, &ops)),
        C::InvalidArgument
    );
    assert_eq!(
        code(create(&e.store, &e.template, None, MAX_MIB + 1, &ops)),
        C::InvalidArgument
    );
    let mut durable = e.template.clone();
    durable.lifecycle = Lifecycle::Durable;
    assert_eq!(
        code(create(&e.store, &durable, None, 8, &ops)),
        C::InvalidArgument
    );
    let mut checkpoint = e.template.clone();
    checkpoint.extra.insert(
        crate::checkpoint::LINEAGE.into(),
        serde_json::json!({"kind": "checkpoint", "parent_snapshot": "snp_x"}),
    );
    let err = create(&e.store, &checkpoint, None, 8, &ops).unwrap_err();
    assert_eq!(err.code(), C::DurableIneligible);
    assert!(err.to_string().contains("built snapshot it came from"), "{err}");
    for (kind, needle) in [
        (crate::recipe::ServerType::Folia, "region's own thread"),
        (crate::recipe::ServerType::Velocity, "no world"),
    ] {
        let mut t = e.template.clone();
        t.guest.server.kind = kind;
        let err = create(&e.store, &t, None, 8, &ops).unwrap_err();
        assert_eq!(err.code(), C::DurableIneligible);
        assert!(err.to_string().contains(needle), "{err}");
    }
    for kind in [
        crate::recipe::ServerType::Purpur,
        crate::recipe::ServerType::Fabric,
    ] {
        assert_eq!(durable_refusal(&kind), None);
    }
    let mut imageless = e.template.clone();
    imageless.artifacts.images.retain(|i| i.role != ImageRole::Server);
    assert_eq!(
        code(create(&e.store, &imageless, None, 8, &ops)),
        C::InvalidArgument
    );
    let mut gone = e.template.clone();
    gone.artifacts.images[1].path = e
        .store
        .image(&crate::digest::Digest([0x99; 32]))
        .display()
        .to_string();
    assert_eq!(code(create(&e.store, &gone, None, 8, &ops)), C::NotFound);
    // Whoever has to make that image first finds out before what would be refused with it too.
    let early = |t: &Manifest, name, size| check_new(&e.store, t, name, size).map_err(|e| e.code());
    assert_eq!(early(&gone, Some("other"), 8), Ok(()));
    assert_eq!(early(&gone, Some("smp"), 8), Err(C::NameConflict));
    for (name, size) in [(Some("Bad Name"), 8), (None, 2), (None, MAX_MIB + 1)] {
        assert_eq!(early(&gone, name, size), Err(C::InvalidArgument));
    }
    assert_eq!(early(&checkpoint, None, 8), Err(C::DurableIneligible));
    // A manifest naming any other host file (another tenant's volume, a device) as its server
    // image is never copied from, even when that file exists.
    for elsewhere in [
        e.store.home.join("volumes/vol_other/disk.ext4"),
        e.store.images_dir().join("../volumes/vol_other/disk.ext4"),
        e.store.images_dir().join("x.ext4"),
        std::path::PathBuf::from("/dev/sda"),
    ] {
        let mut crafted = e.template.clone();
        crafted.artifacts.images[1].path = elsewhere.display().to_string();
        let err = create(&e.store, &crafted, None, 8, &ops).unwrap_err();
        assert_eq!(err.code(), C::InvalidArgument, "{elsewhere:?}");
        assert!(err.to_string().contains("not one this store holds"), "{err}");
    }
    let failing = Fake {
        fail_grow: true,
        ..Fake::default()
    };
    assert_eq!(
        code(create(&e.store, &e.template, None, 8, &failing)),
        C::Internal
    );
    assert_eq!(list(&e.store).len(), 2, "the failed creation left nothing");
    assert_eq!(sweep_staging(&e.store), 0);
    std::fs::create_dir_all(e.store.home.join("volumes/.staging-vol_x")).unwrap();
    assert_eq!(sweep_staging(&e.store), 1);
}

#[test]
fn find_resolves_ids_prefixes_and_names() {
    let e = env();
    let ops = Fake::default();
    let a = create(&e.store, &e.template, Some("smp"), 8, &ops).unwrap();
    let b = create(&e.store, &e.template, Some("lobby"), 8, &ops).unwrap();
    assert_eq!(find(&e.store, &a.id).unwrap().id, a.id);
    assert_eq!(find(&e.store, "lobby").unwrap().id, b.id);
    // Both were made in the same millisecond or close: their shared prefix is ambiguous.
    let shared: String =
        a.id.chars()
            .zip(b.id.chars())
            .take_while(|(x, y)| x == y)
            .map(|p| p.0)
            .collect();
    let unique = &a.id[..=shared.len()];
    assert_eq!(find(&e.store, unique).unwrap().id, a.id, "a unique prefix");
    if shared.len() >= 8 {
        assert_eq!(
            find(&e.store, &shared).unwrap_err().code(),
            propel_proto::ErrorCode::InvalidArgument
        );
    }
    assert_eq!(
        find(&e.store, "nope").unwrap_err().code(),
        propel_proto::ErrorCode::NotFound
    );
    assert_eq!(
        find(&e.store, "vol_ZZZZZZ").unwrap_err().code(),
        propel_proto::ErrorCode::NotFound
    );
    assert_eq!(
        load(&e.store, "x").unwrap_err().code(),
        propel_proto::ErrorCode::NotFound
    );
    let missing = crate::store::new_id(ID_PREFIX);
    assert_eq!(
        load(&e.store, &missing).unwrap_err().code(),
        propel_proto::ErrorCode::NotFound
    );
    // A corrupt or foreign record is an internal error, and the listing skips it.
    std::fs::write(record_path(&e.store, &b.id), b"{").unwrap();
    assert_eq!(
        load(&e.store, &b.id).unwrap_err().code(),
        propel_proto::ErrorCode::Internal
    );
    let mut other = a.clone();
    other.schema = "propel.volume/v9".into();
    save(&e.store, &other).unwrap();
    assert!(
        load(&e.store, &a.id)
            .unwrap_err()
            .to_string()
            .contains("propel.volume/v9")
    );
    assert!(list(&e.store).is_empty());
}

/// An unreadable record may be the volume a name means: lookups by name or prefix and named
/// creations refuse rather than say `not_found` (a spawn would then make a second world).
#[test]
fn an_unreadable_record_makes_name_lookups_and_named_creations_fail_closed() {
    let e = env();
    let ops = Fake::default();
    let a = create(&e.store, &e.template, Some("smp"), 8, &ops).unwrap();
    let b = create(&e.store, &e.template, Some("lobby"), 8, &ops).unwrap();
    // A creation is staged elsewhere: none in progress counts.
    std::fs::create_dir_all(e.store.home.join("volumes").join(format!("{STAGING_PREFIX}x"))).unwrap();
    assert!(scan(&e.store).complete());
    assert!(scan(&e.store).fail_closed("x").is_ok());
    assert_eq!(scan(&e.store).unsure(), None);
    std::fs::write(record_path(&e.store, &b.id), b"{").unwrap();
    let s = scan(&e.store);
    assert_eq!(s.ok.iter().map(|v| &v.id).collect::<Vec<_>>(), [&a.id]);
    assert_eq!(s.broken.len(), 1);
    // Readable ones still resolve; anything else is refused, naming the broken record.
    assert_eq!(find(&e.store, "smp").unwrap().id, a.id);
    assert_eq!(find(&e.store, &a.id).unwrap().id, a.id);
    for arg in ["lobby", "nope", &b.id[..14]] {
        let err = find(&e.store, arg).unwrap_err();
        assert_eq!(err.code(), propel_proto::ErrorCode::Internal, "{arg}");
        assert!(
            err.to_string().contains(&b.id) && err.to_string().contains("volumes rm"),
            "{err}"
        );
    }
    let err = create(&e.store, &e.template, Some("lobby"), 8, &ops).unwrap_err();
    assert!(err.to_string().contains("is free"), "{err}");
    // Unnamed creations don't depend on names; a second broken one is counted.
    let c = create(&e.store, &e.template, None, 8, &ops).unwrap();
    std::fs::write(record_path(&e.store, &c.id), b"[").unwrap();
    let err = scan(&e.store).fail_closed("go on").unwrap_err();
    assert!(err.to_string().contains("and 1 more; repair it"), "{err}");
    // Removable by its full id; a readable or missing one is refused here.
    assert_eq!(
        rm_unreadable(&e.store, &a.id).unwrap_err().code(),
        propel_proto::ErrorCode::InvalidArgument
    );
    assert_eq!(
        rm_unreadable(&e.store, &crate::store::new_id(ID_PREFIX))
            .unwrap_err()
            .code(),
        propel_proto::ErrorCode::NotFound
    );
    let held = acquire(&e.store, &a.id).unwrap();
    std::fs::write(record_path(&e.store, &a.id), b"{").unwrap();
    assert_eq!(
        rm_unreadable(&e.store, &a.id).unwrap_err().code(),
        propel_proto::ErrorCode::InUse
    );
    drop(held);
    // Volumes are the Linux daemon's; Windows can't rename a directory with a file open in it.
    #[cfg(unix)]
    {
        rm_unreadable(&e.store, &a.id).unwrap();
        rm_unreadable(&e.store, &b.id).unwrap();
        rm_unreadable(&e.store, &c.id).unwrap();
        assert!(scan(&e.store).broken.is_empty() && scan(&e.store).ok.is_empty());
        assert!(!dir(&e.store, &b.id).exists());
    }
}

/// A published volume always has its record: a directory without one (a deleted or lost
/// `volume.json`) may still hold a world, so it is broken, never a volume that isn't there.
#[test]
fn a_volume_directory_without_its_record_is_broken_not_missing() {
    let e = env();
    let ops = Fake::default();
    let a = create(&e.store, &e.template, Some("smp"), 8, &ops).unwrap();
    std::fs::remove_file(record_path(&e.store, &a.id)).unwrap();
    let err = load(&e.store, &a.id).unwrap_err();
    assert_eq!(err.code(), propel_proto::ErrorCode::Internal, "{err}");
    assert!(err.to_string().contains("missing"), "{err}");
    let s = scan(&e.store);
    assert!(s.ok.is_empty() && !s.complete());
    assert_eq!(s.broken[0].0, a.id);
    assert_eq!(
        s.unsure().unwrap(),
        format!("volume {} (its record is unreadable)", a.id)
    );
    // Its name can't be taken by a second world; a lookup by it refuses.
    assert_eq!(
        find(&e.store, "smp").unwrap_err().code(),
        propel_proto::ErrorCode::Internal
    );
    assert!(create(&e.store, &e.template, Some("smp"), 8, &ops).is_err());
    // A volume that never existed is still `not_found`.
    let none = crate::store::new_id(ID_PREFIX);
    assert_eq!(
        load(&e.store, &none).unwrap_err().code(),
        propel_proto::ErrorCode::NotFound
    );
    // `volumes rm ID --force` removes it (on the Linux daemon: see above).
    #[cfg(unix)]
    {
        rm_unreadable(&e.store, &a.id).unwrap();
        assert!(!dir(&e.store, &a.id).exists() && scan(&e.store).complete());
    }
}

/// A volumes directory that can't be listed hides every volume: name lookups, named creations
/// and the snapshots a volume may pin all fail closed, never "no volumes".
#[test]
fn a_volumes_directory_that_cannot_be_listed_fails_closed() {
    let e = env();
    // None made yet: complete and empty.
    assert!(scan(&e.store).complete() && scan(&e.store).ok.is_empty());
    let root = e.store.home.join("volumes");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::write(&root, b"not a directory").unwrap();
    let s = scan(&e.store);
    assert!(s.ok.is_empty() && s.broken.is_empty() && !s.complete());
    assert!(s.listing.as_deref().unwrap().contains("volumes"), "{s:?}");
    assert!(s.unsure().unwrap().starts_with("an unlisted volume"));
    let err = s.fail_closed("find volume \"w\"").unwrap_err();
    assert_eq!(err.code(), propel_proto::ErrorCode::Internal);
    assert!(err.to_string().contains("couldn't be listed"), "{err}");
    assert_eq!(
        find(&e.store, "w").unwrap_err().code(),
        propel_proto::ErrorCode::Internal
    );
}

#[test]
fn the_lease_advances_before_write_and_is_single_writer() {
    let e = env();
    let v = create(&e.store, &e.template, None, 8, &Fake::default()).unwrap();
    assert_eq!(
        facts(&e.store, &v.id),
        Some(VolumeFacts {
            generation: 0,
            leased: false
        })
    );
    let lease = acquire(&e.store, &v.id).unwrap();
    assert_eq!(lease.id(), v.id);
    // One writer: a second acquire (another thread or process) is refused.
    let e2 = acquire(&e.store, &v.id).unwrap_err();
    assert_eq!(e2.code(), propel_proto::ErrorCode::InUse);
    assert_eq!(e2.to_string(), held(&v.id).to_string());
    // Tried without waiting: nothing while it is held.
    let t = std::time::Instant::now();
    assert!(try_acquire(&e.store, &v.id).unwrap().is_none());
    assert!(t.elapsed() < LOCK_PATIENCE);
    assert_eq!(
        try_acquire(&e.store, "vol_nope").unwrap_err().code(),
        propel_proto::ErrorCode::NotFound
    );
    assert_eq!(lease.advance("ins_a").unwrap(), 1);
    let r = load(&e.store, &v.id).unwrap();
    assert_eq!(
        (r.generation, r.lease.as_ref().unwrap().instance.as_str()),
        (1, "ins_a")
    );
    assert_eq!(
        facts(&e.store, &v.id),
        Some(VolumeFacts {
            generation: 1,
            leased: true
        })
    );
    let probe = StoreProbe(&e.store);
    assert_eq!(probe.volume(&v.id), facts(&e.store, &v.id));
    assert_eq!(probe.size(&disk(&e.store, &v.id)), Some(8 << 20));
    lease.sleep("snp_h").unwrap();
    let r = lease.record().unwrap();
    assert_eq!(
        (r.generation, r.lease.clone(), r.committed_snapshot.as_deref()),
        (1, None, Some("snp_h"))
    );
    assert_eq!(lease.advance("ins_a").unwrap(), 2);
    lease.release().unwrap();
    let r = lease.record().unwrap();
    assert_eq!(
        (r.generation, r.lease.clone(), r.committed_snapshot.clone()),
        (2, None, None)
    );
    drop(lease);
    // A lease that never advanced (its wake refused before the fork) keeps the committed
    // snapshot: the disk is still the one it was taken with.
    let lease = acquire(&e.store, &v.id).unwrap();
    assert!(!lease.advanced());
    lease.sleep("snp_h2").unwrap();
    drop(lease);
    let lease = acquire(&e.store, &v.id).unwrap();
    lease.release().unwrap();
    assert_eq!(
        lease.record().unwrap().committed_snapshot.as_deref(),
        Some("snp_h2")
    );
    lease.advance("ins_a").unwrap();
    assert!(lease.advanced());
    lease.release().unwrap();
    assert_eq!(lease.record().unwrap().committed_snapshot, None);
    drop(lease);
    // Free again at once.
    drop(try_acquire(&e.store, &v.id).unwrap().unwrap());
    drop(acquire(&e.store, &v.id).unwrap());
    acquire(&e.store, &v.id).unwrap();
    assert_eq!(
        acquire(&e.store, "vol_nope").unwrap_err().code(),
        propel_proto::ErrorCode::NotFound
    );
}

#[test]
fn reconcile_releases_only_dead_writers_leases() {
    let e = env();
    let ops = Fake::default();
    let a = create(&e.store, &e.template, None, 8, &ops).unwrap();
    let b = create(&e.store, &e.template, None, 8, &ops).unwrap();
    let c = create(&e.store, &e.template, None, 8, &ops).unwrap();
    for (v, ins) in [(&a, "ins_dead"), (&b, "ins_live"), (&c, "ins_held")] {
        acquire(&e.store, &v.id).unwrap().advance(ins).unwrap();
    }
    let held = acquire(&e.store, &c.id).unwrap();
    let released = release_stale(&e.store, &|i| i == "ins_live");
    assert_eq!(released, std::slice::from_ref(&a.id));
    assert_eq!(load(&e.store, &a.id).unwrap().lease, None);
    assert_eq!(
        load(&e.store, &a.id).unwrap().generation,
        1,
        "the generation stays moved"
    );
    assert!(load(&e.store, &b.id).unwrap().lease.is_some());
    assert!(
        load(&e.store, &c.id).unwrap().lease.is_some(),
        "a held lock is skipped"
    );
    drop(held);
}

// Volumes are the Linux daemon's; Windows can't rename a directory with a file open in it.
#[cfg(unix)]
#[test]
fn rm_refuses_a_held_volume_and_removes_the_rest() {
    let e = env();
    let v = create(&e.store, &e.template, None, 8, &Fake::default()).unwrap();
    let lease = acquire(&e.store, &v.id).unwrap();
    assert_eq!(
        rm(&e.store, &v.id).unwrap_err().code(),
        propel_proto::ErrorCode::InUse
    );
    drop(lease);
    assert_eq!(rm(&e.store, &v.id).unwrap(), 8 << 20);
    assert!(!dir(&e.store, &v.id).exists());
    // Nothing of it is left behind, staging included.
    assert_eq!(sweep_staging(&e.store), 0);
    assert_eq!(
        rm(&e.store, &v.id).unwrap_err().code(),
        propel_proto::ErrorCode::NotFound
    );
    assert!(list(&Store::new(Path::new("/nonexistent/propel"), Path::new("/x"))).is_empty());
    assert_eq!(
        sweep_staging(&Store::new(Path::new("/nonexistent/propel"), Path::new("/x"))),
        0
    );
}

#[test]
#[cfg(target_os = "linux")]
fn e2fs_volumes_clone_sparse_and_grow_a_real_image() {
    if ["mke2fs", "e2fsck", "resize2fs"]
        .iter()
        .any(|t| crate::tool::e2fsprogs(t).is_err())
    {
        return; // e2fsprogs is a documented host requirement; CI has it
    }
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("src.ext4");
    let args: Vec<String> = ["-q", "-F", "-t", "ext4", &src.display().to_string(), "8M"]
        .map(String::from)
        .to_vec();
    crate::tool::e2fs("mke2fs", &args, &[0]).unwrap();
    let dst = d.path().join("dst.ext4");
    E2fsVolumes.clone_image(&src, &dst).unwrap();
    E2fsVolumes.grow(&dst, 16).unwrap();
    assert_eq!(std::fs::metadata(&dst).unwrap().len(), 16 << 20);
    assert!(E2fsVolumes.clone_image(&d.path().join("missing"), &dst).is_err());
    assert!(E2fsVolumes.grow(&d.path().join("missing"), 16).is_err());
}

#[test]
fn a_volume_backed_instance_refuses_with_a_way_forward() {
    use propel_proto::ErrorCode;
    use propel_proto::api::InstanceState;
    let e = reset_refused("ins_a", "world");
    assert_eq!(e.code(), ErrorCode::DurableIneligible);
    let m = e.to_string();
    assert!(m.starts_with("instance ins_a: it writes volume world"), "{m}");
    assert!(
        m.contains("propel-engine hibernate") && m.contains("propel-engine spawn --volume world"),
        "{m}"
    );
    let e = no_volume("ins_a");
    assert_eq!(e.code(), ErrorCode::DurableIneligible);
    assert!(e.to_string().contains("spawn it with `--volume NAME`"));
    let e = not_ready("ins_a", InstanceState::Asleep);
    assert_eq!(e.code(), ErrorCode::DurableIneligible);
    assert_eq!(
        e.to_string(),
        "instance ins_a: is asleep; only a ready instance hibernates"
    );
    nobody_online("ins_a", Some(0)).unwrap();
    let e = nobody_online("ins_a", Some(2)).unwrap_err();
    assert_eq!(e.code(), ErrorCode::InUse);
    assert!(
        e.to_string().contains("2 connected player(s); pass --kick"),
        "{}",
        e
    );
    let e = nobody_online("ins_a", None).unwrap_err();
    assert_eq!(e.code(), ErrorCode::InUse);
    assert!(
        e.to_string()
            .contains("status doesn't say how many); pass --kick"),
        "{e}"
    );
}

#[test]
fn a_lock_held_for_a_moment_is_waited_for_and_a_held_one_is_in_use() {
    let e = env();
    let v = create(&e.store, &e.template, None, 8, &Fake::default()).unwrap();
    // A writer letting go: the lock goes within the patience.
    let held = acquire(&e.store, &v.id).unwrap();
    let t = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(50));
        drop(held);
    });
    let lease = acquire(&e.store, &v.id).unwrap();
    t.join().unwrap();
    let t0 = std::time::Instant::now();
    let err = acquire(&e.store, &v.id).unwrap_err();
    assert_eq!(err.code(), propel_proto::ErrorCode::InUse);
    assert!(t0.elapsed() >= LOCK_PATIENCE);
    drop(lease);
}

/// Clones like [`Fake`], but another creation publishes `name` while this one copies.
struct Racing<'a> {
    store: &'a Store,
    template: &'a Manifest,
    name: &'a str,
}

impl VolumeOps for Racing<'_> {
    fn clone_image(&self, src: &Path, dst: &Path) -> Result<()> {
        create(self.store, self.template, Some(self.name), 8, &Fake::default())?;
        Fake::default().clone_image(src, dst)
    }
    fn grow(&self, img: &Path, mib: u64) -> Result<()> {
        Fake::default().grow(img, mib)
    }
}

#[test]
fn two_creations_of_one_name_publish_one_volume() {
    let e = env();
    let racing = Racing {
        store: &e.store,
        template: &e.template,
        name: "w",
    };
    let err = create(&e.store, &e.template, Some("w"), 8, &racing).unwrap_err();
    assert_eq!(err.code(), propel_proto::ErrorCode::NameConflict);
    let named: Vec<_> = list(&e.store)
        .into_iter()
        .filter(|v| v.name.as_deref() == Some("w"))
        .collect();
    assert_eq!(named.len(), 1);
    // The loser's staging directory went with it.
    assert_eq!(sweep_staging(&e.store), 0);
}
