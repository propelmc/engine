use super::*;

fn store() -> (tempfile::TempDir, Store) {
    let d = tempfile::tempdir().unwrap();
    let s = Store::new(&d.path().join("home"), &d.path().join("run"));
    (d, s)
}

#[test]
fn the_layout_matches_the_spec() {
    let s = Store::new(Path::new("/var/lib/propel"), Path::new(RUN_DIR));
    let key: Digest = format!("sha256:{}", "ab".repeat(32)).parse().unwrap();
    let sha = Sha256Hex([0xcd; 32]);
    let cases = [
        (
            s.blob(&sha),
            format!("/var/lib/propel/blobs/sha256/{}", "cd".repeat(32)),
        ),
        (
            s.image(&key),
            format!("/var/lib/propel/images/sha256-{}.ext4", "ab".repeat(32)),
        ),
        (
            s.image_meta(&key),
            format!("/var/lib/propel/images/sha256-{}.json", "ab".repeat(32)),
        ),
        (
            s.image_tmp("op_1"),
            "/var/lib/propel/images/.tmp-op_1.ext4".into(),
        ),
        (
            s.recipe_dir(&key),
            format!("/var/lib/propel/recipes/sha256-{}", "ab".repeat(32)),
        ),
        (s.snapshot_dir("snp_X"), "/var/lib/propel/snapshots/snp_X".into()),
        (
            s.snapshot_staging("op_1"),
            "/var/lib/propel/snapshots/.staging/op_1".into(),
        ),
        (s.shm_staging("op_1"), "/run/propel/shm/staging/op_1".into()),
        (s.shm_hot("snp_X"), "/run/propel/shm/hot/snp_X.mem".into()),
        (s.dump_staging("op_1"), "/run/propel/dump/op_1".into()),
        (
            s.mem_staging(&HotKind::Hugetlbfs, "op_1"),
            "/run/propel/dump/op_1".into(),
        ),
        (
            s.mem_staging(&HotKind::Tmpfs, "op_1"),
            "/run/propel/shm/staging/op_1".into(),
        ),
        (s.verified_dir(), "/var/lib/propel/verified".into()),
        (s.hugetlb_hot("snp_X"), "/run/propel/hugetlbfs/snp_X.mem".into()),
        (s.instances(), "/run/propel/instances".into()),
        (s.lock_file(), "/var/lib/propel/store.lock".into()),
    ];
    for (got, want) in cases {
        assert_eq!(got, PathBuf::from(want));
    }
}

#[test]
fn blobs_are_content_addressed_and_verified() {
    let (d, s) = store();
    let src = d.path().join("a.jar");
    std::fs::write(&src, b"hello").unwrap();
    let (sha, n) = s.put_blob_file(&src).unwrap();
    assert_eq!(n, 5);
    assert_eq!(sha, Sha256Hex::of(b"hello"));
    assert_eq!(std::fs::read(s.blob(&sha)).unwrap(), b"hello");
    // Idempotent.
    assert_eq!(s.put_blob_file(&src).unwrap().0, sha);
    let sha512 = crate::digest::Sha512Hex(sha2::Sha512::digest(b"hello").into());
    let ok = Check {
        sha256: Some(sha),
        sha512: Some(sha512),
        size: Some(5),
        ..Check::default()
    };
    s.ingest(&b"hello"[..], &ok).unwrap();
    let bad = [
        (Check { size: Some(4), ..ok }, "expected 4 bytes, got more;"),
        (Check { size: Some(9), ..ok }, "expected 9 bytes, got only 5"),
        (
            Check {
                sha256: Some(Sha256Hex([0; 32])),
                ..ok
            },
            "sha256 mismatch",
        ),
        (
            Check {
                sha512: Some(crate::digest::Sha512Hex([0; 64])),
                ..ok
            },
            "sha512 mismatch",
        ),
    ];
    for (c, needle) in bad {
        match s.ingest(&b"hello"[..], &c) {
            Err(VerifyError::Mismatch(m)) => assert!(m.contains(needle), "{needle}: {m}"),
            other => panic!("{needle}: {other:?}"),
        }
    }
    // No temp file is left behind by any of the failures.
    let names: Vec<_> = std::fs::read_dir(s.blobs_dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, [sha.to_string()]);
    let e = s.put_blob_file(&d.path().join("missing")).unwrap_err();
    assert!(e.to_string().contains("missing"), "{e}");
}

#[test]
fn a_blob_written_in_one_pass_is_hashed_as_written() {
    let (_d, s) = store();
    let sha = s
        .put_blob_with(|w| w.write_all(b"world").map_err(PropelError::internal))
        .unwrap();
    assert_eq!(sha, Sha256Hex::of(b"world"));
    assert_eq!(std::fs::read(s.blob(&sha)).unwrap(), b"world");
    // Again: the existing blob is kept and the temp file goes.
    assert_eq!(
        s.put_blob_with(|w| w.write_all(b"world").map_err(PropelError::internal))
            .unwrap(),
        sha
    );
    // A failing writer leaves nothing behind.
    let e = s
        .put_blob_with(|_| Err(PropelError::internal("boom")))
        .unwrap_err();
    assert!(e.to_string().contains("boom"));
    let names: Vec<_> = std::fs::read_dir(s.blobs_dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, [sha.to_string()]);
}

struct FailingReader;
impl Read for FailingReader {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("reset"))
    }
}

#[test]
fn a_broken_source_is_a_read_error() {
    let (_d, s) = store();
    assert!(matches!(
        s.ingest(FailingReader, &Check::default()),
        Err(VerifyError::Read(_))
    ));
}

#[test]
fn builds_share_the_lock_and_maintenance_takes_it_alone() {
    let (_d, s) = store();
    let a = s.lock_shared().unwrap();
    let b = s.lock_shared().unwrap();
    let c = s.try_lock_shared().unwrap();
    // Exclusive: one try, refused at once, in API terms.
    let t = Instant::now();
    let e = s.lock_exclusive().unwrap_err();
    assert!(t.elapsed() < Duration::from_secs(1), "not waited for");
    assert_eq!(e.code(), propel_proto::ErrorCode::InUse);
    let msg = e.to_string();
    assert!(
        msg.contains(holders_of(LockKind::Shared)) && msg.contains("retry"),
        "{msg}"
    );
    assert!(!msg.contains("propel-engine"), "{msg}");
    drop((a, b, c));
    let x = s.lock_exclusive().unwrap();
    // Shared, one try: refused at once.
    let msg = s.try_lock_shared().unwrap_err().to_string();
    assert!(msg.contains(holders_of(LockKind::Exclusive)), "{msg}");
    assert!(!msg.contains("propel-engine"), "{msg}");
    drop(x);
    s.lock_shared().unwrap();
}

#[test]
fn a_shared_hold_waits_for_an_exclusive_one_for_its_patience_only() {
    let (_d, s) = store();
    let held = s.lock_exclusive().unwrap();
    // Given up after its patience, having said once that it waits.
    let mut said = 0;
    let t = Instant::now();
    let e = s
        .lock_within(LockKind::Shared, Duration::from_millis(120), || said += 1)
        .unwrap_err();
    assert!(t.elapsed() >= Duration::from_millis(120), "{:?}", t.elapsed());
    assert_eq!(said, 1);
    let PropelError::InUse { kind, .. } = &e else {
        panic!("{e:?}")
    };
    assert_eq!(kind, "store");
    // Released once it says it waits: taken.
    let (tx, rx) = std::sync::mpsc::channel();
    let waiter = std::thread::spawn({
        let s = s.clone();
        move || {
            s.lock_within(LockKind::Shared, STORE_WAIT, move || tx.send(()).unwrap())
                .map(drop)
        }
    });
    rx.recv().unwrap();
    drop(held);
    waiter.join().unwrap().unwrap();
    // Free at once: never says it waits.
    let mut said = 0;
    drop(s.lock_within(LockKind::Shared, STORE_WAIT, || said += 1).unwrap());
    assert_eq!(said, 0);
}

#[test]
fn a_cancel_ends_a_wait_for_the_store() {
    let (_d, s) = store();
    let held = s.lock_exclusive().unwrap();
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let t = Instant::now();
    let e = crate::boot::with_cancel(cancel, || s.lock_shared()).unwrap_err();
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    assert!(e.to_string().contains("waiting for the snapshot store"), "{e}");
    drop(held);
}

#[cfg(unix)]
#[test]
fn a_root_owned_store_says_to_use_sudo() {
    let (_d, s) = store();
    std::fs::create_dir_all(&s.home).unwrap();
    std::fs::write(s.lock_file(), b"").unwrap();
    crate::fsx::chmod(&s.lock_file(), 0o444).unwrap();
    // Root ignores the mode; the error only exists for a normal user.
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        let e = s.lock_shared().unwrap_err();
        assert_eq!(e.code(), propel_proto::ErrorCode::EnvUnsupported);
        assert!(
            e.to_string().contains("belongs to root") && format!("{e:?}").contains("sudo"),
            "{e:?}"
        );
    }
}

#[test]
fn ulids_sort_by_time_and_ids_validate() {
    assert_eq!(ulid_at(0, [0; 10]), "0".repeat(26));
    assert_eq!(ulid_at((1 << 48) - 1, [0xff; 10]), format!("7{}", "Z".repeat(25)));
    let a = ulid_at(1_765_288_931_000, [1; 10]);
    let b = ulid_at(1_765_288_931_001, [0; 10]);
    assert!(a < b);
    let id = snapshot_id();
    assert!(is_snapshot_id(&id), "{id}");
    assert_ne!(id, snapshot_id());
    assert!(op_id().starts_with("op_"));
    for bad in [
        "snp_",
        "snp_../../etc",
        "snp_01JF7Q3XKZ8T2M4N6P8R0S2V4",
        "x_01JF7Q3XKZ8T2M4N6P8R0S2V4W",
    ] {
        assert!(!is_snapshot_id(bad), "{bad}");
    }
    assert!(is_snapshot_id("snp_01JF7Q3XKZ8T2M4N6P8R0S2V4W"));
}

#[test]
fn derived_names_round_trip() {
    let s = Store::new(Path::new("/var/lib/propel"), Path::new(RUN_DIR));
    let key = Digest([0xab; 32]);
    let stem = key.file_stem();
    assert_eq!(stem, format!("sha256-{}", "ab".repeat(32)));
    assert_eq!(Digest::from_file_stem(&stem), Some(key));
    assert_eq!(Digest::from_file_stem("sha256-zz"), None);
    assert_eq!(Digest::from_file_stem(&"ab".repeat(32)), None);
    for name in [format!("{stem}.ext4"), format!("{stem}.json")] {
        assert_eq!(Store::image_key(&name).as_ref(), Some(&stem), "{name}");
        assert_eq!(Store::is_image(&name), name.ends_with(".ext4"));
    }
    assert_eq!(Store::image_key("README"), None);
    assert_eq!(Store::image_key(&format!("{stem}.txt")), None);
    // One by whose name no version before it finds an image.
    let bases = s.base_image(&key.into());
    let name = bases.file_name().unwrap().to_string_lossy();
    assert_eq!(name, format!("base-{}.ext4", "ab".repeat(32)));
    assert!(Store::is_image(&name) && Digest::from_file_stem(name.strip_suffix(".ext4").unwrap()).is_none());
    for bad in ["base-ab.ext4".to_owned(), name.replace(".ext4", ".json")] {
        assert_eq!(Store::image_key(&bad), None, "{bad}");
    }
    let tmp = s.image_tmp("op_1");
    assert!(Store::is_image_tmp(&tmp.file_name().unwrap().to_string_lossy()));
    assert!(!Store::is_image_tmp(&format!("{stem}.ext4")));
    assert_eq!(
        s.bake_lock(&key),
        Path::new(RUN_DIR).join(format!("locks/bake-{}.lock", key.hex()))
    );
    for kind in [HotKind::Hugetlbfs, HotKind::Tmpfs] {
        let p = s.hot_path(&kind, "snp_X");
        assert_eq!(p.parent().unwrap(), s.hot_dir(&kind));
        assert!(s.is_hot_path(&p), "{}", p.display());
    }
    assert_eq!(s.hot_path(&HotKind::Hugetlbfs, "snp_X"), s.hugetlb_hot("snp_X"));
    assert_eq!(s.hot_path(&HotKind::Tmpfs, "snp_X"), s.shm_hot("snp_X"));
    assert!(!s.is_hot_path(Path::new("/etc/passwd")));
    assert!(!s.is_hot_path(&s.shm_hot_dir()));
    assert_eq!(op_suffix("op_01ABC"), "01ABC");
    assert_eq!(op_suffix("x"), "x");
}

#[test]
fn a_blob_checked_by_sha512_is_found_by_it_while_it_is_there() {
    let (_d, s) = store();
    let sha256 = Sha256Hex::of(b"jar");
    let sha512 = Sha512Hex(sha2::Sha512::digest(b"jar").into());
    assert_eq!(s.lookup_sha512(&sha512), None);
    // Ingested without one, it isn't known by it.
    s.ingest(&b"jar"[..], &Check::default()).unwrap();
    assert_eq!(s.lookup_sha512(&sha512), None);
    let want = Check {
        sha512: Some(sha512),
        ..Check::default()
    };
    s.ingest(&b"jar"[..], &want).unwrap();
    assert_eq!(s.lookup_sha512(&sha512), Some(sha256));
    assert_eq!(
        s.sha512_index(&sha512),
        s.home.join("blobs/sha512").join(sha512.to_string())
    );
    // A content that fails its check is not recorded.
    let other = Sha512Hex([7; 64]);
    let bad = Check {
        sha512: Some(other),
        ..Check::default()
    };
    s.ingest(&b"jar"[..], &bad).unwrap_err();
    assert_eq!(s.lookup_sha512(&other), None);
    // Neither an unreadable entry nor one whose blob was removed is an answer.
    std::fs::write(s.sha512_index(&other), b"not a digest").unwrap();
    assert_eq!(s.lookup_sha512(&other), None);
    std::fs::remove_file(s.blob(&sha256)).unwrap();
    assert_eq!(s.lookup_sha512(&sha512), None);
}

#[test]
fn a_blob_checked_by_sha1_is_found_by_it_too() {
    let (_d, s) = store();
    let sha1: [u8; 20] = sha1::Sha1::digest(b"jar").into();
    let want = Check {
        sha1: Some(sha1),
        ..Check::default()
    };
    assert_eq!(s.lookup_sha1(&sha1), None);
    let (sha256, _) = s.ingest(&b"jar"[..], &want).unwrap();
    assert_eq!(s.lookup_sha1(&sha1), Some(sha256));
    assert_eq!(
        s.sha1_index(&sha1),
        s.home.join("blobs/sha1").join(hex::encode(sha1))
    );
    std::fs::remove_file(s.blob(&sha256)).unwrap();
    assert_eq!(s.lookup_sha1(&sha1), None);
}

#[cfg(unix)]
#[test]
fn an_index_that_cannot_be_written_never_fails_an_ingest() {
    let (_d, s) = store();
    std::fs::create_dir_all(s.home.join("blobs")).unwrap();
    std::fs::write(s.sha512_index_dir(), b"in the way").unwrap();
    let want = Check {
        sha512: Some(Sha512Hex(sha2::Sha512::digest(b"jar").into())),
        ..Check::default()
    };
    let (sha, _) = s.ingest(&b"jar"[..], &want).unwrap();
    assert!(s.blob(&sha).is_file());
    assert_eq!(s.lookup_sha512(&want.sha512.unwrap()), None);
}

#[test]
fn an_open_blob_is_read_whole_even_when_it_is_removed_meanwhile() {
    let (_d, s) = store();
    let sha = Sha256Hex::of(b"jar");
    let e = s.open_blob(&sha).unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::NotFound);
    assert!(e.to_string().contains(&format!("blob \"sha256:{sha}\"")), "{e}");
    s.ingest(&b"jar"[..], &Check::default()).unwrap();
    let (mut f, bytes) = s.open_blob(&sha).unwrap();
    // (Windows keeps an open file from being removed.)
    if cfg!(unix) {
        std::fs::remove_file(s.blob(&sha)).unwrap();
    }
    let mut got = Vec::new();
    std::io::Read::read_to_end(&mut f, &mut got).unwrap();
    assert_eq!((&got[..], bytes), (&b"jar"[..], 3));
}

// The daemon (Linux) renews blobs: Windows opens a read-only file without the right to stamp it.
#[cfg(unix)]
#[test]
fn a_renewed_blob_is_as_young_as_a_fresh_upload() {
    let (_d, s) = store();
    let sha = s
        .put_blob_with(|w| {
            w.write_all(b"jar").unwrap();
            Ok(())
        })
        .unwrap();
    let hour_ago = std::time::SystemTime::now() - Duration::from_secs(3600);
    std::fs::File::open(s.blob(&sha))
        .unwrap()
        .set_modified(hour_ago)
        .unwrap();
    s.renew_blob(&sha);
    let age = std::fs::metadata(s.blob(&sha))
        .unwrap()
        .modified()
        .unwrap()
        .elapsed()
        .unwrap();
    assert!(age < Duration::from_secs(60), "{age:?}");
    assert_eq!(
        std::fs::read(s.blob(&sha)).unwrap(),
        b"jar",
        "only its time changed"
    );
    // One that isn't there: nothing to do.
    s.renew_blob(&Sha256Hex([5; 32]));
}

#[cfg(unix)]
#[test]
fn a_run_directory_must_leave_room_for_its_sockets() {
    // As deep as it may be, a server's socket can be made in it, and one byte deeper it can't.
    let d = tempfile::tempdir_in("/tmp").unwrap();
    let deep = |n: usize| d.path().join("r".repeat(n));
    let most = (1..200)
        .take_while(|n| run_dir_fits(&deep(*n)).is_ok())
        .last()
        .unwrap();
    for (n, fits) in [(most, true), (most + 1, false)] {
        let sock = longest_socket(&deep(n));
        std::fs::create_dir_all(sock.parent().unwrap()).unwrap();
        assert_eq!(std::os::unix::net::UnixListener::bind(&sock).is_ok(), fits, "{n}");
    }
    let e = run_dir_fits(&deep(most + 1)).unwrap_err().to_string();
    let len = deep(most).as_os_str().len();
    assert!(
        e.contains(&format!("at most {len} bytes")) && e.contains("PROPEL_RUN_DIR"),
        "{e}"
    );
}
