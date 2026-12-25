use super::*;
use crate::first::{self, First};
use crate::remote::mem::MemStore;
use crate::remote::snapshot_prefix;
use crate::remote::testkit::{self, ID};
use propel_proto::ErrorCode;

fn no() -> AtomicBool {
    AtomicBool::new(false)
}

/// A store holding [`testkit::commit`]'s snapshot, pushed from another host; this host's store
/// empty. Returns (this store, the object store, the source).
fn remote() -> (tempfile::TempDir, Store, MemStore, Source) {
    let (_d, other) = testkit::store();
    let m = testkit::commit(&other);
    let os = MemStore::new();
    crate::remote::push::push(&other, &testkit::cfg(), &os, ID, &no()).unwrap();
    let (d, s) = testkit::store();
    let src = Source {
        store: testkit::cfg().store_id(),
        prefix: snapshot_prefix(&testkit::cfg(), &m.fingerprint_hash, ID),
        public: false,
        trusted: false,
    };
    (d, s, os, src)
}

fn fp_dir() -> String {
    format!("sha256-{}", "ab".repeat(32))
}

#[test]
fn refs_are_ids_keys_or_urls() {
    assert_eq!(PullRef::parse(ID).unwrap(), PullRef::Id(ID.into()));
    let rel = format!("{}/{ID}", fp_dir());
    assert_eq!(
        PullRef::parse(&format!("/{rel}/")).unwrap(),
        PullRef::Rel(rel.clone())
    );
    let url = format!("https://cdn.example.com/x/snapshots/{rel}/");
    let r = PullRef::parse(&url).unwrap();
    assert_eq!(r, PullRef::Url(url.trim_end_matches('/').into()));
    for r in [PullRef::Id(ID.into()), PullRef::Rel(rel), r] {
        assert_eq!(r.id(), ID);
    }
    for bad in [
        "lp-demo",
        "sha256-ab/snp_x",
        &format!("{}/x", fp_dir()),
        &format!("sha256-{}/{ID}", "AB".repeat(32)),
    ] {
        assert_eq!(
            PullRef::parse(bad).unwrap_err().code(),
            ErrorCode::InvalidArgument,
            "{bad}"
        );
    }
}

#[test]
fn pulls_manifest_vmstate_and_index_never_the_chunks() {
    let (_d, s, os, src) = remote();
    os.clear_log();
    let (m, r) = pull(&s, &os, &src, ID, false, &no()).unwrap();
    assert_eq!(
        r.downloaded,
        [
            "manifest.json",
            "vmstate",
            "mem.index.json",
            "boot.log",
            "mem.first.json"
        ]
    );
    assert!(!r.already);
    assert!(
        !os.log().iter().any(|l| l.key.ends_with("mem.chunks")),
        "never mem.chunks"
    );
    let dir = s.snapshot_dir(ID);
    assert!(dir.join("vmstate").exists() && dir.join("mem.index.json").exists());
    assert!(!dir.join("mem.chunks").exists());
    assert_eq!(First::read(&dir, testkit::PAGE), testkit::first());
    let tiers = &m.artifacts.mem.tiers;
    assert_eq!(
        (tiers.hot.as_ref(), tiers.disk.as_ref()),
        (None, None),
        "the remote tier only"
    );
    let t = tiers.remote.as_ref().unwrap();
    assert_eq!(
        (t.store.as_str(), t.key_prefix.as_str(), t.public),
        (src.store.as_str(), src.prefix.as_str(), false)
    );
    assert_eq!(snapshots::load(&s, ID).unwrap(), m, "committed");
    // Again: already here.
    os.clear_log();
    let (_, r) = pull(&s, &os, &src, ID, false, &no()).unwrap();
    assert!(r.already);
    assert_eq!(os.log().len(), 1, "the manifest only");
}

#[test]
fn chunks_pulls_the_whole_memory_into_a_disk_tier() {
    let (_d, s, os, src) = remote();
    let (m, r) = pull(&s, &os, &src, ID, true, &no()).unwrap();
    assert!(r.downloaded.contains(&"mem.chunks".to_owned()));
    assert!(snapshots::disk_ready(&m));
    assert!(crate::eligibility::remote_ready(&m).is_some());
    let restored = crate::pagesource::ChunkSource::open(&s.snapshot_dir(ID)).unwrap();
    let mut img = vec![0; testkit::image().len()];
    crate::pagesource::PageSource::read_at(&restored, 0, &mut img).unwrap();
    assert_eq!(img, testkit::image());
}

#[test]
fn a_lazy_pull_gains_its_chunks_later() {
    let (_d, s, os, src) = remote();
    pull(&s, &os, &src, ID, false, &no()).unwrap();
    let (m, r) = pull(&s, &os, &src, ID, true, &no()).unwrap();
    assert!(!r.already);
    assert_eq!(r.downloaded, ["manifest.json", "mem.index.json", "mem.chunks"]);
    assert!(snapshots::disk_ready(&m));
    assert!(s.snapshot_dir(ID).join("mem.chunks").exists());
    let (_, r) = pull(&s, &os, &src, ID, true, &no()).unwrap();
    assert!(r.already);
}

#[test]
fn a_local_snapshot_gains_the_remote_tier_and_a_different_one_is_refused() {
    let (_d, s, os, src) = remote();
    testkit::commit(&s);
    let (m, r) = pull(&s, &os, &src, ID, false, &no()).unwrap();
    assert!(!r.already);
    assert!(snapshots::disk_ready(&m), "its own disk tier kept");
    assert!(m.artifacts.mem.tiers.remote.is_some());
    let mut other = snapshots::load(&s, ID).unwrap();
    other.artifacts.vmstate.sha256 = crate::digest::Sha256Hex([1; 32]);
    snapshots::write_manifest(&s, &other).unwrap();
    let e = pull(&s, &os, &src, ID, false, &no()).unwrap_err();
    assert!(e.to_string().contains("different snapshot"), "{e}");
}

#[test]
fn everything_is_verified_before_the_commit() {
    type Tamper = fn(&mut Vec<u8>);
    let cases: [(&str, Tamper); 3] = [
        ("vmstate", |b| b[0] ^= 1),
        ("mem.index.json", |b| b.push(b' ')),
        ("mem.chunks", |b| b[0] ^= 1),
    ];
    for (name, f) in cases {
        let (_d, s, os, src) = remote();
        os.tamper(&format!("{}/{name}", src.prefix), f);
        let e = pull(&s, &os, &src, ID, true, &no()).unwrap_err();
        assert_eq!(e.code(), ErrorCode::RemoteFetchFailed, "{name}: {e}");
        assert!(e.to_string().contains(name), "{name}: {e}");
        assert!(snapshots::load(&s, ID).is_err(), "{name}: nothing committed");
        assert!(
            std::fs::read_dir(s.snapshots_dir().join(store::STAGING))
                .map_or(true, |mut d| d.next().is_none())
        );
    }
}

#[test]
fn a_frame_that_doesnt_match_its_index_is_caught_with_a_matching_whole_file_hash() {
    // A store whose manifest pins the tampered chunks' sha256: only the per-frame check sees it.
    let (_d, s, os, src) = remote();
    let key = format!("{}/mem.chunks", src.prefix);
    os.tamper(&key, |b| b[0] ^= 1);
    let raw = os.object(&format!("{}/manifest.json", src.prefix)).unwrap();
    let mut m = Manifest::from_json(&raw).unwrap();
    m.artifacts.mem.tiers.remote.as_mut().unwrap().chunks_sha256 = Sha256Hex::of(&os.object(&key).unwrap());
    os.insert(
        &format!("{}/manifest.json", src.prefix),
        &m.to_json_pretty(),
        jiff::Timestamp::now(),
    );
    let e = pull(&s, &os, &src, ID, true, &no()).unwrap_err();
    assert!(e.to_string().contains("corrupt"), "{e}");
}

#[test]
fn the_manifest_must_be_this_snapshot_with_a_ready_remote_tier() {
    let (_d, s, os, src) = remote();
    let key = format!("{}/manifest.json", src.prefix);
    let good = os.object(&key).unwrap();
    let e = pull(&s, &os, &src, "snp_01JF7Q3XKZ8T2M4N6P8R0S2V4X", false, &no()).unwrap_err();
    assert!(e.to_string().contains("records the id"), "{e}");

    let mut m = Manifest::from_json(&good).unwrap();
    m.artifacts.mem.tiers.remote.as_mut().unwrap().state = crate::manifest::RemoteTierState::Pending;
    os.insert(&key, &m.to_json_pretty(), jiff::Timestamp::now());
    assert!(
        pull(&s, &os, &src, ID, false, &no())
            .unwrap_err()
            .to_string()
            .contains("no ready remote tier")
    );

    let mut m = Manifest::from_json(&good).unwrap();
    m.artifacts.mem.tiers.remote.as_mut().unwrap().compression = "zstd-19".into();
    os.insert(&key, &m.to_json_pretty(), jiff::Timestamp::now());
    let e = pull(&s, &os, &src, ID, false, &no()).unwrap_err();
    assert_eq!(e.code(), ErrorCode::UnsupportedSnapshot, "{e}");

    os.insert(&key, b"{not json", jiff::Timestamp::now());
    assert!(pull(&s, &os, &src, ID, false, &no()).is_err());
    os.delete(&key).unwrap();
    let e = pull(&s, &os, &src, ID, false, &no()).unwrap_err();
    assert_eq!(e.code(), ErrorCode::RemoteFetchFailed);
    assert!(e.to_string().contains("no such object"), "{e}");
}

#[test]
fn a_missing_optional_object_is_no_failure() {
    let (_d, s, os, src) = remote();
    for (name, _) in crate::remote::OPTIONAL {
        os.delete(&format!("{}/{name}", src.prefix)).unwrap();
    }
    let (_, r) = pull(&s, &os, &src, ID, false, &no()).unwrap();
    assert_eq!(r.downloaded, ["manifest.json", "vmstate", "mem.index.json"]);
    for (name, _) in crate::remote::OPTIONAL {
        assert!(!s.snapshot_dir(ID).join(name).exists(), "{name}");
    }
}

#[test]
fn a_list_that_cant_be_used_only_makes_the_wake_slower() {
    let too_large = vec![b' '; first::MAX_BYTES as usize + 1];
    for (bad, kept) in [(&b"{\"format\":"[..], true), (&too_large, false)] {
        let (_d, s, os, src) = remote();
        let key = format!("{}/mem.first.json", src.prefix);
        os.insert(&key, bad, jiff::Timestamp::now());
        pull(&s, &os, &src, ID, false, &no()).unwrap();
        let dir = s.snapshot_dir(ID);
        assert_eq!(dir.join("mem.first.json").exists(), kept);
        assert!(First::read(&dir, testkit::PAGE).is_unknown());
    }
}

#[test]
fn an_optional_object_is_asked_for_once_more_if_that_may_help() {
    // How often it was asked for, and whether it is there.
    let asked = |status, times| {
        let (_d, s, os, src) = remote();
        os.clear_log();
        let with = StoreError::Status {
            key: "k".into(),
            status,
            body: String::new(),
        };
        os.fail_gets("mem.first.json", with, times);
        pull(&s, &os, &src, ID, false, &no()).unwrap();
        let got = s.snapshot_dir(ID).join("mem.first.json").exists();
        assert!(s.snapshot_dir(ID).join("boot.log").exists());
        let log = os.log();
        let n = log.iter().filter(|l| l.key.ends_with("mem.first.json")).count();
        (n, got)
    };
    assert_eq!(asked(503, 0), (1, true));
    assert_eq!(asked(503, 1), (2, true));
    assert_eq!(asked(503, 2), (2, false));
    assert_eq!(asked(403, 1), (1, false), "it won't change its mind");
}

#[test]
fn a_cancelled_pull_commits_nothing() {
    let (_d, s, os, src) = remote();
    let e = pull(&s, &os, &src, ID, false, &AtomicBool::new(true)).unwrap_err();
    assert!(e.to_string().contains("cancelled"), "{e}");
    assert!(snapshots::load(&s, ID).is_err());
}

#[test]
fn locate_finds_an_id_by_listing_or_takes_a_key() {
    let (_d, _s, os, src) = remote();
    let cfg = testkit::cfg();
    assert_eq!(locate(&cfg, &os, &PullRef::Id(ID.into())).unwrap(), src);
    let rel = src.prefix.rsplit_once("/snapshots/").unwrap().1.to_owned();
    assert_eq!(locate(&cfg, &os, &PullRef::Rel(rel)).unwrap(), src);
    let e = locate(&cfg, &os, &PullRef::Id("snp_01JF7Q3XKZ8T2M4N6P8R0S2V4X".into())).unwrap_err();
    assert_eq!(e.code(), ErrorCode::NotFound);
    assert!(locate(&cfg, &os, &PullRef::Url("https://x/y".into())).is_err());
    // The same id under two fingerprints: ambiguous.
    let other = format!("pre/snapshots/sha256-{}/{ID}/manifest.json", "cd".repeat(32));
    os.insert(&other, b"{}", jiff::Timestamp::now());
    let e = locate(&cfg, &os, &PullRef::Id(ID.into())).unwrap_err();
    assert!(e.to_string().contains("2 fingerprints"), "{e}");
    os.set_outage(true);
    assert_eq!(
        locate(&cfg, &os, &PullRef::Id(ID.into())).unwrap_err().code(),
        ErrorCode::RemoteStoreFailed
    );
}

#[test]
fn a_public_url_is_its_own_store() {
    let url = format!("https://cdn.example.com/x/snapshots/{}/{ID}", fp_dir());
    assert_eq!(
        public_source(&url).unwrap(),
        Source {
            store: "https://cdn.example.com".into(),
            prefix: format!("x/snapshots/{}/{ID}", fp_dir()),
            public: true,
            trusted: false,
        }
    );
    assert!(public_source("https://cdn.example.com/x/y").is_err());
}

#[test]
fn read_index_checks_its_pin_and_its_shape() {
    let (_d, s) = testkit::store();
    let m = testkit::commit(&s);
    let path = s.snapshot_dir(ID).join(store::MEM_INDEX);
    let tier = |m: &Manifest| crate::manifest::RemoteTier {
        state: crate::manifest::RemoteTierState::Ready,
        store: String::new(),
        key_prefix: String::new(),
        format: crate::chunks::FORMAT.into(),
        page_bytes: testkit::PAGE,
        compression: crate::chunks::COMPRESSION.into(),
        index_sha256: m.artifacts.mem.tiers.disk.as_ref().unwrap().index_sha256,
        chunks_sha256: Sha256Hex([0; 32]),
        bytes: 0,
        public: false,
        trusted: false,
        extra: Map::new(),
    };
    let t = tier(&m);
    read_index(&path, &t, m.artifacts.mem.bytes).unwrap();
    assert!(read_index(&path, &t, 1).unwrap_err().contains("describes"));
    let mut wrong = t.clone();
    wrong.page_bytes = 2 << 20;
    assert!(read_index(&path, &wrong, m.artifacts.mem.bytes).is_err());
    wrong = t.clone();
    wrong.index_sha256 = Sha256Hex([0; 32]);
    assert!(
        read_index(&path, &wrong, m.artifacts.mem.bytes)
            .unwrap_err()
            .contains("pins")
    );
    assert!(read_index(&s.home.join("missing"), &t, 1).is_err());
    std::fs::write(&path, b"[]").unwrap();
    let mut t = t;
    t.index_sha256 = Sha256Hex::of(b"[]");
    assert!(read_index(&path, &t, 1).is_err(), "not an index");
}

#[test]
fn a_store_serving_more_than_the_manifest_says_is_cut_off() {
    let (_d, s, os, src) = remote();
    os.tamper(&format!("{}/vmstate", src.prefix), |b| {
        b.extend(vec![0u8; 1 << 20])
    });
    let e = pull(&s, &os, &src, ID, false, &no()).unwrap_err();
    assert_eq!(e.code(), ErrorCode::RemoteFetchFailed, "{e}");
    assert!(e.to_string().contains("vmstate"), "{e}");
    assert!(snapshots::load(&s, ID).is_err(), "nothing committed");

    // The writer itself: up to its limit, not a byte past it.
    let mut w = Limited {
        inner: Vec::new(),
        left: 4,
    };
    w.write_all(b"abcd").unwrap();
    assert!(w.write_all(b"e").is_err());
    w.flush().unwrap();
    assert_eq!(w.inner, b"abcd");
}

#[test]
fn chunks_pulled_for_a_snapshot_that_gained_a_disk_tier_meanwhile_are_discarded() {
    let (_d, s, os, src) = remote();
    pull(&s, &os, &src, ID, false, &no()).unwrap();
    // A snapshot already here with a ready disk tier: the chunks aren't wanted at all.
    let (_d2, s2) = testkit::store();
    testkit::commit(&s2);
    let before = std::fs::read(s2.snapshot_dir(ID).join("mem.chunks")).unwrap();
    let (m, _) = pull(&s2, &os, &src, ID, true, &no()).unwrap();
    assert!(snapshots::disk_ready(&m));
    assert_eq!(
        std::fs::read(s2.snapshot_dir(ID).join("mem.chunks")).unwrap(),
        before
    );
    // A disk tier being written when the pull commits stays (its files are someone else's).
    let mut now = snapshots::load(&s, ID).unwrap();
    snapshots::mark_disk_pending(&mut now);
    snapshots::write_manifest(&s, &now).unwrap();
    let (m, _) = pull(&s, &os, &src, ID, true, &no()).unwrap();
    assert!(snapshots::disk_pending(&m), "left to its writer");
    assert!(
        !s.snapshot_dir(ID).join("mem.chunks").exists(),
        "nothing renamed in"
    );
    assert!(
        std::fs::read_dir(s.snapshots_dir().join(store::STAGING)).map_or(true, |mut d| d.next().is_none()),
        "the temp dir is gone"
    );
}

#[test]
fn a_public_source_is_pulled_only_with_its_publisher_trusted() {
    let (_d, s, os, src) = remote();
    let public = Source {
        public: true,
        ..src.clone()
    };
    os.clear_log();
    let e = pull(&s, &os, &public, ID, false, &no()).unwrap_err();
    assert_eq!(e.code(), ErrorCode::InvalidArgument);
    assert!(e.to_string().contains("--trust-publisher"), "{e}");
    assert!(os.log().is_empty(), "nothing is fetched");
    assert!(snapshots::load(&s, ID).is_err(), "nothing is committed");
    let trusted = Source {
        trusted: true,
        ..public
    };
    let (m, _) = pull(&s, &os, &trusted, ID, false, &no()).unwrap();
    let t = m.artifacts.mem.tiers.remote.as_ref().unwrap();
    assert!(t.public && t.trusted);
    assert!(crate::eligibility::trust_reason(&m).is_none());
}

#[test]
fn trust_is_the_pulls_never_the_publishers() {
    let (_d, s) = testkit::store();
    let m = testkit::commit(&s);
    let mut tier = crate::manifest::RemoteTier {
        state: crate::manifest::RemoteTierState::Ready,
        store: "x".into(),
        key_prefix: "y".into(),
        format: crate::chunks::FORMAT.into(),
        page_bytes: testkit::PAGE,
        compression: crate::chunks::COMPRESSION.into(),
        index_sha256: m.artifacts.mem.tiers.disk.as_ref().unwrap().index_sha256,
        chunks_sha256: Sha256Hex([0; 32]),
        bytes: 0,
        public: true,
        // What a crafted manifest would claim.
        trusted: true,
        extra: Map::new(),
    };
    let src = |public, trusted| Source {
        store: "s".into(),
        prefix: "p".into(),
        public,
        trusted,
    };
    let t = local_tier(tier.clone(), &src(true, false));
    assert!(t.public && !t.trusted);
    let t = local_tier(tier.clone(), &src(false, true));
    assert!(!t.public && !t.trusted, "only a public source carries trust");
    tier.trusted = false;
    let t = local_tier(tier, &src(true, true));
    assert!(t.public && t.trusted);
    assert!(check_trust(&src(false, false)).is_ok());
    assert!(check_trust(&src(true, true)).is_ok());
    assert!(check_trust(&src(true, false)).is_err());
}

#[test]
fn a_pulled_manifests_images_become_this_stores_own() {
    let (_d, s) = testkit::store();
    let mut m = crate::manifest::tests::sample();
    // The publisher's paths, and one a crafted manifest would name.
    m.artifacts.images[0].path = "/somewhere/else/rootfs.ext4".into();
    confine_images(&s, &mut m).unwrap();
    assert!(crate::eligibility::images_problem(&s.home, &m).is_none());
    assert_eq!(
        Path::new(&m.artifacts.images[1].path).parent(),
        Some(s.images_dir().as_path())
    );
    for bad in ["/dev/nvme0n1", "/var/lib/propel/volumes/vol_x/disk.ext4"] {
        let mut crafted = crate::manifest::tests::sample();
        crafted.artifacts.images[1].path = bad.into();
        let e = confine_images(&s, &mut crafted).unwrap_err();
        assert_eq!(e.code(), ErrorCode::UnsupportedSnapshot, "{bad}");
    }
}

#[test]
fn pulling_a_public_snapshot_again_with_its_publisher_trusted_makes_it_restorable() {
    let (_d, s, os, src) = remote();
    let trusted = Source {
        public: true,
        trusted: true,
        ..src
    };
    // Pulled before trust was recorded (or by hand): public, untrusted, ineligible.
    let (mut m, _) = pull(&s, &os, &trusted, ID, false, &no()).unwrap();
    m.artifacts.mem.tiers.remote.as_mut().unwrap().trusted = false;
    snapshots::write_manifest(&s, &m).unwrap();
    assert!(crate::eligibility::trust_reason(&m).is_some());

    // Only the same publisher's snapshot is upgraded: a tier from another store or prefix stays.
    let mine = m.artifacts.mem.tiers.remote.clone().unwrap();
    assert!(untrusted_from(
        &m,
        &RemoteTier {
            trusted: true,
            ..mine.clone()
        }
    ));
    assert!(!untrusted_from(
        &m,
        &RemoteTier {
            trusted: false,
            ..mine.clone()
        }
    ));
    assert!(!untrusted_from(
        &m,
        &RemoteTier {
            trusted: true,
            key_prefix: "elsewhere".into(),
            ..mine.clone()
        }
    ));
    assert!(!untrusted_from(
        &m,
        &RemoteTier {
            trusted: true,
            store: "https://other.example.com".into(),
            ..mine
        }
    ));
    // Without trust: refused before anything is fetched.
    let untrusted = Source {
        trusted: false,
        ..trusted.clone()
    };
    assert!(pull(&s, &os, &untrusted, ID, false, &no()).is_err());

    // The remedy the refusal names: pulled again with --trust-publisher.
    let (m3, r) = pull(&s, &os, &trusted, ID, false, &no()).unwrap();
    assert!(!r.already);
    let t = m3.artifacts.mem.tiers.remote.as_ref().unwrap();
    assert!(t.public && t.trusted);
    assert!(crate::eligibility::trust_reason(&snapshots::load(&s, ID).unwrap()).is_none());
    // And once is enough.
    assert!(pull(&s, &os, &trusted, ID, false, &no()).unwrap().1.already);
}

/// Where a snapshot that [`testkit::commit_with`] made is, once it is pushed.
fn pushed(m: &Manifest) -> Source {
    Source {
        store: testkit::cfg().store_id(),
        prefix: snapshot_prefix(&testkit::cfg(), &m.fingerprint_hash, ID),
        public: false,
        trusted: false,
    }
}

#[test]
fn a_layered_snapshot_brings_its_server_image() {
    let (_d, other) = testkit::store();
    let m = testkit::commit_layered(&other);
    let os = MemStore::new();
    let (_, up) = crate::remote::push::push(&other, &testkit::cfg(), &os, ID, &no()).unwrap();
    let names = [
        "vmstate",
        "mem.index.json",
        "mem.chunks",
        "boot.log",
        "mem.first.json",
        "server.ext4",
        "manifest.json",
    ];
    assert_eq!(up.uploaded, names);
    let src = pushed(&m);
    let image = |s: &Store, m: &Manifest| {
        let i = crate::remote::image_of(m).unwrap();
        assert_eq!(Path::new(&i.path).parent(), Some(s.images_dir().as_path()));
        std::fs::read(&i.path).ok()
    };

    // Another host: the image, but no record of it as of one that a build made.
    let (_d, here) = testkit::store();
    let (got, r) = pull(&here, &os, &src, ID, false, &no()).unwrap();
    assert!(r.downloaded.contains(&"server.ext4".to_owned()), "{r:?}");
    assert_eq!(image(&here, &got).unwrap(), testkit::SERVER_DIR);
    assert_eq!(std::fs::read_dir(here.images_dir()).unwrap().count(), 1);

    // Without it the snapshot can't be restored: pulled again, it brings what is missing, and that alone.
    std::fs::remove_file(&crate::remote::image_of(&got).unwrap().path).unwrap();
    let (got, r) = pull(&here, &os, &src, ID, false, &no()).unwrap();
    assert_eq!(r.downloaded, ["manifest.json", "server.ext4"]);
    assert_eq!(image(&here, &got).unwrap(), testkit::SERVER_DIR);
    assert!(pull(&here, &os, &src, ID, false, &no()).unwrap().1.already);

    // One that is here isn't written over: others may use it, and a restore checks it.
    let (_d, has_one) = testkit::store();
    let bases = has_one.base_image(&Sha256Hex::of(testkit::SERVER_DIR));
    std::fs::create_dir_all(has_one.images_dir()).unwrap();
    std::fs::write(bases, "mine").unwrap();
    let (got, r) = pull(&has_one, &os, &src, ID, false, &no()).unwrap();
    assert!(!r.downloaded.contains(&"server.ext4".to_owned()), "{r:?}");
    assert_eq!(image(&has_one, &got).unwrap(), b"mine");

    // What isn't the manifest's: nothing of it stays.
    let key = format!("{}/server.ext4", src.prefix);
    os.delete(&key).unwrap();
    crate::remote::put_bytes(&os, &key, b"another directory!").unwrap();
    let (_d, bad) = testkit::store();
    let e = pull(&bad, &os, &src, ID, false, &no()).unwrap_err();
    assert!(e.to_string().contains("server.ext4: 18 bytes"), "{e}");
    assert!(!bad.images_dir().exists() && snapshots::load(&bad, ID).is_err());
}

/// An older Propel pushed it, which knows of no image that goes with a snapshot.
#[test]
fn a_push_brings_the_image_that_is_missing() {
    let (_d, first) = testkit::store();
    let m = testkit::commit_layered(&first);
    let os = MemStore::new();
    let push = |s: &Store| {
        crate::remote::push::push(s, &testkit::cfg(), &os, ID, &no())
            .unwrap()
            .1
    };
    push(&first);
    let key = format!("{}/server.ext4", pushed(&m).prefix);
    let (_d, second) = testkit::store();
    testkit::commit_layered(&second);
    // The host that pushed it, by what it knows, and another one that has it too.
    for (host, already) in [(&first, false), (&second, false), (&first, true)] {
        if !already {
            os.delete(&key).unwrap();
        }
        let r = push(host);
        let image: &[&str] = if already { &[] } else { &["server.ext4"] };
        assert_eq!(
            (r.already, r.uploaded),
            (already, image.iter().map(|n| (*n).to_owned()).collect())
        );
        assert!(os.head(&key).unwrap().is_some());
    }
}

/// The host that has it makes and removes them as its builds go, and no other could use it for one.
#[test]
fn a_base_stays_where_it_was_made() {
    let (_d, other) = testkit::store();
    let mut m = testkit::commit_layered(&other);
    let os = MemStore::new();
    let push = || crate::remote::push::push(&other, &testkit::cfg(), &os, ID, &no());
    // One that got there all the same.
    m.extra.extend(crate::layers::tests::a_base(&["A"]).mark());
    let (up, _) = push().unwrap();
    let mut up = crate::remote::push::remote_manifest(&up, up.artifacts.mem.tiers.remote.clone().unwrap());
    up.extra.clone_from(&m.extra);
    let src = pushed(&m);
    let key = format!("{}/manifest.json", src.prefix);
    os.delete(&key).unwrap();
    crate::remote::put_bytes(&os, &key, &up.to_json_pretty()).unwrap();
    let (_d, here) = testkit::store();
    let e = pull(&here, &os, &src, ID, false, &no()).unwrap_err();
    assert_eq!(e.code(), ErrorCode::InvalidArgument);
    assert!(e.to_string().contains("can't be pulled: it is a base"), "{e}");
    assert!(snapshots::load(&here, ID).is_err());

    snapshots::write_manifest(&other, &m).unwrap();
    let e = push().unwrap_err();
    assert_eq!(e.code(), ErrorCode::InvalidArgument);
    assert!(e.to_string().contains("can't be pushed: it is a base"), "{e}");
}

/// Whoever pushes writes the manifest: one that calls its image as a build here would call its own doesn't get
/// it there.
#[test]
fn no_snapshot_brings_an_image_for_the_builds_of_this_host() {
    let (_d, other) = testkit::store();
    let bake_key = crate::digest::Digest([7; 32]);
    let m = testkit::commit_with(&other, &other.image(&bake_key));
    assert!(
        crate::layers::is_layered(&m),
        "it says that it has one of its own"
    );
    let os = MemStore::new();
    crate::remote::push::push(&other, &testkit::cfg(), &os, ID, &no()).unwrap();
    let src = pushed(&m);
    crate::remote::put_bytes(&os, &format!("{}/server.ext4", src.prefix), testkit::SERVER_DIR).unwrap();
    let (_d, here) = testkit::store();
    let (_, r) = pull(&here, &os, &src, ID, false, &no()).unwrap();
    assert!(!r.downloaded.contains(&"server.ext4".to_owned()), "{r:?}");
    assert!(!here.image(&bake_key).exists() && !here.image_meta(&bake_key).exists());
}
