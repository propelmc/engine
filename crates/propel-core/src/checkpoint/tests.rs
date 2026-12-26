use super::*;
use crate::digest::Sha256Hex;
use propel_proto::ErrorCode;
use serde_json::Map;

#[test]
fn a_request_is_checked_before_anything_is_looked_up() {
    check_request(&CheckpointRequest::default()).unwrap();
    let named = CheckpointRequest {
        name: Some("midgame".into()),
        spawn: MAX_SPAWN_COUNT,
        ..CheckpointRequest::default()
    };
    check_request(&named).unwrap();
    for bad in ["Midgame", "snp_x", "", "-x"] {
        let r = CheckpointRequest {
            name: Some(bad.into()),
            ..CheckpointRequest::default()
        };
        assert_eq!(
            check_request(&r).unwrap_err().code(),
            ErrorCode::InvalidArgument,
            "{bad}"
        );
    }
    let many = CheckpointRequest {
        spawn: MAX_SPAWN_COUNT + 1,
        ..CheckpointRequest::default()
    };
    let e = check_request(&many).unwrap_err();
    assert_eq!(e.code(), ErrorCode::InvalidArgument);
    assert!(e.to_string().contains("spawn"), "{e}");
}

#[test]
fn a_volume_backed_instance_is_refused_as_durable_ineligible() {
    let e = volume_refused("ins_1", "survival");
    assert_eq!(e.code(), ErrorCode::DurableIneligible);
    assert_eq!(e.http_status(), 409);
    let s = e.to_string();
    assert!(s.contains("survival") && s.contains("hibernate"), "{s}");
}

#[test]
fn automatic_names_take_the_lowest_free_number_after_the_parents_name() {
    assert_eq!(auto_name(Some("lobby"), []), "lobby-snap-1");
    assert_eq!(
        auto_name(Some("lobby"), ["lobby", "lobby-snap-1", "lobby-snap-3"]),
        "lobby-snap-2"
    );
    // Never the parent's own name, whatever else is taken.
    assert_ne!(auto_name(Some("lobby"), ["lobby-snap-1"]), "lobby");
    assert_eq!(auto_name(None, ["snap-1"]), "snap-2");
    assert_eq!(auto_name(Some(""), []), "snap-1");
    // A checkpoint of a checkpoint counts on from the base.
    assert_eq!(auto_name(Some("lobby-snap-1"), ["lobby-snap-1"]), "lobby-snap-2");
    assert_eq!(auto_name(Some("lobby-snap-x"), []), "lobby-snap-x-snap-1");
    assert_eq!(auto_name(Some("lobby-snap-"), []), "lobby-snap-snap-1");
    // A long parent is cut (and a cut that ends in a separator trimmed) to stay a valid name.
    let long = format!("{}-{}", "a".repeat(50), "b".repeat(12));
    let n = auto_name(Some(&long), []);
    assert!(n.len() <= 63, "{n}");
    assert!(n.ends_with("-snap-1") && !n.contains("--"), "{n}");
    crate::recipe::validate_snapshot_name(&n).unwrap();
    let cut_at_dash = format!("{}-xxxxxxxx", "a".repeat(56));
    let n = auto_name(Some(&cut_at_dash), []);
    assert_eq!(n, format!("{}-snap-1", "a".repeat(56)));
    crate::recipe::validate_snapshot_name(&n).unwrap();
}

#[test]
fn nobody_is_online_once_the_status_says_zero_or_says_nothing() {
    assert!(nobody_online(&json!({"players": {"online": 0, "max": 20}})));
    assert!(!nobody_online(&json!({"players": {"online": 2, "max": 20}})));
    assert!(nobody_online(&json!({"version": {"protocol": 777}})));
    assert!(nobody_online(&json!({"players": {"online": "x"}})));
    assert_eq!(online(&json!({"players": {"online": 3}})), Some(3));
    assert_eq!(online(&json!({"players": {"online": "x"}})), None);
    assert_eq!(online(&json!({"version": {}})), None);
}

fn captured<'a>(hot: &'a Path, timings: BTreeMap<String, f64>) -> Captured<'a> {
    Captured {
        id: "snp_01JQ9CHECKPOINT0000000000A".into(),
        name: "midgame".into(),
        instance: "ins_01JQ8000000000000000000001",
        vmstate: FileDigest {
            sha256: Sha256Hex([9; 32]),
            bytes: 4096,
            extra: Map::new(),
        },
        mem_bytes: 2 << 30,
        nonzero_bytes: 900 << 20,
        hot_kind: HotKind::Tmpfs,
        hot_path: hot,
        plan: PLANS[0],
        changed_bytes: 0,
        log_offset: Some(4242),
        guest_uptime_ms: Some(77_000),
        slot: 3,
        metadata_version: 5,
        timings,
        now: "2026-12-12T10:00:00Z".parse().unwrap(),
    }
}

#[test]
fn a_checkpoint_manifest_is_its_parent_with_new_memory_lineage_and_age() {
    let parent = crate::manifest::tests::sample();
    let hot = Path::new("/run/propel/hot/tmpfs/snp_new.mem");
    let mut t = BTreeMap::new();
    t.insert("drain".to_owned(), 21.5);
    let m = manifest(&parent, captured(hot, t)).unwrap();
    assert_eq!(m.id, "snp_01JQ9CHECKPOINT0000000000A");
    assert_eq!(m.name.as_deref(), Some("midgame"));
    assert_eq!(m.lifecycle, Lifecycle::Ephemeral);
    assert_eq!(m.state, SnapshotState::Ready);
    // Same identity: the fingerprint, the images, the guest.
    assert_eq!(m.fingerprint, parent.fingerprint);
    assert_eq!(m.fingerprint_hash, parent.fingerprint_hash);
    assert_eq!(m.artifacts.images, parent.artifacts.images);
    assert_eq!(m.guest, parent.guest);
    // New memory and device state.
    assert_eq!(m.artifacts.vmstate.bytes, 4096);
    assert_eq!(m.artifacts.mem.bytes, 2 << 30);
    assert_eq!(m.artifacts.mem.nonzero_bytes, 900 << 20);
    let h = m.artifacts.mem.tiers.hot.as_ref().unwrap();
    assert_eq!(
        (h.kind.clone(), h.path.as_str()),
        (HotKind::Tmpfs, hot.to_str().unwrap())
    );
    // The parent's age, from now.
    assert_eq!(m.max_age_s, parent.max_age_s);
    assert_eq!(m.created_at.to_string(), "2026-12-12T10:00:00Z");
    assert_eq!(m.expires_at.to_string(), "2026-12-19T10:00:00Z");
    // Stats: where its log starts, its timings; nothing of the parent's build.
    assert_eq!(m.stats[crate::build::SNAPSHOT_LOG_OFFSET], json!(4242));
    assert_eq!(m.stats["checkpoint_drain_ms"], json!(21.5));
    assert_eq!(m.stats["slot"], json!(3));
    assert_eq!(m.stats["snapshot_guest_uptime_ms"], json!(77_000));
    assert!(!m.stats.contains_key("bake_ms"));
    assert_eq!(
        m.extra[LINEAGE],
        json!({"kind": "checkpoint", "parent_snapshot": parent.id,
               "instance": "ins_01JQ8000000000000000000001", "metadata_version": 5})
    );
    // One of a base is nobody's base, and what a layered one's image is stays known.
    let mut base = parent;
    base.extra.extend(crate::layers::tests::a_base(&["Mine"]).mark());
    base.extra
        .insert(crate::layers::LAYERING.into(), json!({"used": true}));
    let m = manifest(&base, captured(hot, BTreeMap::new())).unwrap();
    assert!(!crate::layers::is_base(&m) && crate::layers::is_layered(&m));
}

#[test]
fn restores_push_past_the_metadata_version_a_checkpoint_captured() {
    let parent = crate::manifest::tests::sample();
    // A build's snapshot: its guest never got any, and it is no checkpoint.
    assert_eq!(metadata_version(&parent), 0);
    assert!(!is_checkpoint(&parent));
    let m = manifest(&parent, captured(Path::new("/x"), BTreeMap::new())).unwrap();
    assert_eq!(metadata_version(&m), 5);
    assert!(is_checkpoint(&m));
    // A lineage without the field (or with garbage in it) reads as 0, still a checkpoint.
    let mut odd = m.clone();
    odd.extra.insert(
        LINEAGE.into(),
        json!({"kind": "checkpoint", "metadata_version": "x"}),
    );
    assert_eq!(metadata_version(&odd), 0);
    assert!(is_checkpoint(&odd));
}

#[test]
fn the_lineage_and_a_pending_disk_tier_survive_the_manifests_round_trip() {
    let mut parent = crate::manifest::tests::sample();
    // A parent built with the disk tier: the checkpoint's own is written in the background.
    crate::snapshots::mark_disk_pending(&mut parent);
    let hot = Path::new("/run/propel/hot/hugetlbfs/snp_new.mem");
    let mut c = captured(hot, BTreeMap::new());
    c.hot_kind = HotKind::Hugetlbfs;
    c.log_offset = None;
    let m = manifest(&parent, c).unwrap();
    assert!(crate::snapshots::disk_pending(&m));
    assert!(!m.stats.contains_key(crate::build::SNAPSHOT_LOG_OFFSET));
    let back = Manifest::from_json(&m.to_json_pretty()).unwrap();
    assert_eq!(back, m);
    assert_eq!(back.extra[LINEAGE]["kind"], "checkpoint");

    // Without one, none.
    let mut plain = crate::manifest::tests::sample();
    plain.artifacts.mem.tiers.disk = None;
    let m = manifest(&plain, captured(hot, BTreeMap::new())).unwrap();
    assert!(m.artifacts.mem.tiers.disk.is_none());
}

#[test]
fn a_parent_with_an_unrepresentable_fingerprint_fails_to_seal() {
    let mut parent = crate::manifest::tests::sample();
    parent.fingerprint.extra.insert("huge".into(), json!(u64::MAX));
    let e = manifest(&parent, captured(Path::new("/x"), BTreeMap::new())).unwrap_err();
    assert_eq!(e.code(), ErrorCode::Internal);
}

#[test]
fn the_room_a_checkpoint_admits_is_its_staging_copy_and_its_forks() {
    let pages = Reservation::Hugepages {
        pages: 1024,
        fc_pid: None,
    };
    let ram = Reservation::Ram {
        bytes: 2 << 30,
        fc_pid: None,
    };
    assert_eq!(room(pages, 0, 2 << 30), (0, 2 << 30));
    assert_eq!(room(pages, 3, 2 << 30), (3072, 2 << 30));
    assert_eq!(room(ram, 0, 2 << 30), (0, 2 << 30));
    assert_eq!(room(ram, 2, 2 << 30), (0, 6 << 30));
}

const GIB: u64 = 1 << 30;

#[test]
fn a_checkpoint_prefers_keeping_the_parents_hot_tier_then_speed() {
    let order: Vec<_> = PLANS.iter().map(|p| (p.hot, p.staging)).collect();
    assert_eq!(
        order,
        [
            (CheckpointHot::Fresh, DumpStaging::Ram),
            (CheckpointHot::Fresh, DumpStaging::Disk),
            (CheckpointHot::Parent, DumpStaging::Ram),
            (CheckpointHot::Parent, DumpStaging::Disk),
        ]
    );
    assert_eq!(PLANS.map(MemPlan::is_fast), [true, false, false, false]);
    // A 4 KiB host's tmpfs dump becomes the hot tier: nothing takes less.
    assert_eq!(plans(&HotKind::Hugetlbfs), PLANS);
    assert_eq!(plans(&HotKind::Tmpfs), &PLANS[..1]);
    assert_eq!(
        PLANS[3].to_string(),
        "the parent's hot tier handed over, the memory staged on disk"
    );
    assert_eq!(PLANS[0].to_string(), "a new hot tier, the memory staged in RAM");
    assert_eq!(
        serde_json::to_value(PLANS[3].to_api(7)).unwrap(),
        json!({"hot": "parent", "staging": "disk", "changed_bytes": 7})
    );
}

#[test]
fn each_memory_plan_admits_exactly_what_it_takes() {
    let mem = 2 * GIB;
    let dump = mem + crate::instance::VMSTATE_ROOM;
    let huge = HotKind::Hugetlbfs;
    let room = |pages, ram, disk| PlanRoom { pages, ram, disk };
    assert_eq!(
        PLANS.map(|p| plan_room(p, &huge, mem)),
        [
            room(1024, dump, 0),
            room(1024, 0, mem),
            room(0, dump, 0),
            room(0, 0, mem),
        ]
    );
    // On tmpfs the RAM copy becomes the hot tier: one memory's worth, not two.
    assert_eq!(plan_room(PLANS[0], &HotKind::Tmpfs, mem), room(0, dump, 0));
}

fn short(resource: &str) -> PropelError {
    PropelError::CapacityExhausted {
        unit: "MiB".into(),
        resource: resource.into(),
        need: 2560,
        available: 1736,
        retry_after_s: 5,
    }
}

/// What a refusal says that [`crate::hugepool::in_pieces`] knows by it.
const IN_PIECES: &str = "memory (the host could make only 3 of 1024 2 MiB pages)";

/// A host with so many pages, RAM and disk bytes; what was asked of it, in order.
struct Small<'a> {
    store: &'a Store,
    pages: u64,
    ram: u64,
    disk: u64,
    /// Pages and RAM an idle tier gives when it is evicted.
    idle: Option<(u64, u64)>,
    /// The parent's disk tier is written when it is asked to be.
    finishes: Option<&'a dyn Fn()>,
    /// [`PlanCtx::falls_back`].
    falls_back: bool,
    /// The pages it hasn't the 2 MiB pool can't grow by, though their memory is there.
    in_pieces: bool,
    asked: Vec<String>,
    held: usize,
}

impl PlanHost for Small<'_> {
    type Room = u64;
    type Fresh = ();
    type Dump = ();
    fn store(&self) -> &Store {
        self.store
    }
    fn hold(&mut self, pages: u64, ram: u64, holds: &[Claim]) -> Result<Vec<u64>> {
        self.asked.push(format!("hold {pages} pages, {} MiB", ram >> 20));
        if pages > self.pages && self.in_pieces {
            return Err(short(IN_PIECES));
        }
        if pages > self.pages || ram > self.ram {
            return Err(short("RAM"));
        }
        self.held += holds.len();
        Ok((0..holds.len() as u64).collect())
    }
    fn let_go(&mut self, rooms: Vec<u64>) {
        self.held -= rooms.len();
    }
    fn evict(&mut self, except: &[&str], _: &PropelError) -> bool {
        let Some((pages, ram)) = self.idle.take() else {
            return false;
        };
        self.asked.push(format!("evict one but {except:?}"));
        self.pages += pages;
        self.ram += ram;
        true
    }
    fn fresh_hot(&mut self, _: &PlanCtx<'_>) -> Result<()> {
        self.asked.push("fresh".into());
        Ok(())
    }
    fn dump_on_disk(&mut self, bytes: u64) -> Result<()> {
        self.asked.push(format!("disk {} MiB", bytes >> 20));
        if bytes > self.disk {
            return Err(short("disk"));
        }
        Ok(())
    }
    fn finish_disk_tier(&mut self, id: &str) -> Result<()> {
        self.asked.push(format!("finish {id}"));
        if let Some(f) = self.finishes {
            f();
        }
        Ok(())
    }
}

/// A store with parent `p` on hugetlbfs, its disk tier ready.
fn parent() -> (crate::snapshots::tests::Fx, Manifest) {
    use crate::snapshots::tests::{Fx, on_hugetlbfs};
    let fx = Fx::new();
    let mut p = fx.with_disk(Some("p"), 1, 1);
    on_hugetlbfs(&fx, &mut p);
    (fx, p)
}

fn small(store: &Store, pages: u64, ram: u64, disk: u64) -> Small<'_> {
    Small {
        store,
        pages,
        ram,
        disk,
        idle: None,
        finishes: None,
        falls_back: false,
        in_pieces: false,
        asked: Vec::new(),
        held: 0,
    }
}

/// [`admit`] of a 2 GiB checkpoint of `p`'s one instance, `forks` beside it.
fn admit_2_gib(h: &mut Small<'_>, p: &Manifest, kind: &HotKind, forks: u32) -> Result<Admitted<u64, (), ()>> {
    let to = h.store.hot_path(kind, "snp_NEW");
    let c = PlanCtx {
        parent: &p.id,
        source: "ins_x",
        kind,
        hot_path: &to,
        mem: 2 * GIB,
        fork: &Claim::from(Reservation::Hugepages {
            pages: 1024,
            fc_pid: None,
        }),
        forks,
        falls_back: h.falls_back,
    };
    admit(h, &c)
}

#[test]
fn the_first_memory_plan_that_fits_is_admitted() {
    let huge = HotKind::Hugetlbfs;
    let dump = crate::instance::dump_bytes(2 * GIB);
    for (i, (pages, ram, disk)) in [
        (1024, dump, 0),
        (1024, 0, 2 * GIB),
        (0, dump, 2 * GIB),
        (0, 0, 2 * GIB),
    ]
    .into_iter()
    .enumerate()
    {
        let (fx, p) = parent();
        let mut h = small(&fx.store, pages, ram, disk);
        let a = admit_2_gib(&mut h, &p, &huge, 0).unwrap();
        assert_eq!(a.plan, PLANS[i], "{:?}", h.asked);
        assert_eq!(a.dump.is_some(), a.plan.on_disk());
        assert_eq!(a.staging_room.is_some(), !a.plan.on_disk());
        assert_eq!(
            h.held,
            usize::from(!a.plan.on_disk()),
            "nothing of a refused plan"
        );
        let now = crate::snapshots::load(&fx.store, &p.id).unwrap();
        assert_eq!(matches!(a.hot, NewHot::Parent(_)), a.plan.takes_parent());
        assert_eq!(now.artifacts.mem.tiers.hot.is_none(), a.plan.takes_parent());
    }
}

#[test]
fn an_idle_tier_is_evicted_before_the_next_plan_is_tried_and_never_the_parents() {
    let (fx, p) = parent();
    let mut h = small(&fx.store, 0, 0, 0);
    h.idle = Some((3 * 1024, 3 * GIB));
    let a = admit_2_gib(&mut h, &p, &HotKind::Hugetlbfs, 2).unwrap();
    assert!(a.plan.is_fast());
    // The forks' pages are admitted, and held, with it.
    assert_eq!((a.fork_rooms.len(), h.held), (2, 3));
    assert_eq!(
        h.asked,
        [
            "hold 3072 pages, 2064 MiB".to_owned(),
            format!("evict one but [{:?}]", p.id),
            "hold 3072 pages, 2064 MiB".into(),
            "fresh".into()
        ]
    );
}

#[test]
fn a_parent_that_must_stay_is_asked_once_and_named_in_the_refusal() {
    let (fx, mut p) = parent();
    p.artifacts.mem.tiers.disk = None;
    crate::snapshots::write_manifest(&fx.store, &p).unwrap();
    let mut h = small(&fx.store, 0, 0, 2 * GIB);
    let e = admit_2_gib(&mut h, &p, &HotKind::Hugetlbfs, 0).unwrap_err();
    assert_eq!(e.http_status(), short("RAM").http_status());
    let s = e.to_string();
    assert!(
        s.contains("2560") && s.contains("can't be handed over: it has no disk tier"),
        "{s}"
    );
    assert_eq!(h.held, 0);
    assert!(!h.asked.iter().any(|a| a.starts_with("finish")), "{:?}", h.asked);

    // A tmpfs hot tier is never handed over, and the refusal doesn't speak of it.
    let mut h = small(&fx.store, 0, 0, 2 * GIB);
    let e = admit_2_gib(&mut h, &p, &HotKind::Tmpfs, 0).unwrap_err();
    assert_eq!(e.to_string(), short("RAM").to_string());
    assert_eq!(h.asked.len(), 1, "{:?}", h.asked);
}

#[test]
fn a_parents_disk_tier_still_being_written_is_finished_once() {
    let (fx, ready) = parent();
    let mut p = ready.clone();
    crate::snapshots::mark_disk_pending(&mut p);
    crate::snapshots::write_manifest(&fx.store, &p).unwrap();
    // It doesn't end in time: refused, saying so.
    let mut h = small(&fx.store, 0, 0, 2 * GIB);
    let e = admit_2_gib(&mut h, &p, &HotKind::Hugetlbfs, 0).unwrap_err();
    assert!(e.to_string().contains("isn't written yet"), "{e}");
    let finished = |h: &Small<'_>| h.asked.iter().filter(|a| a.starts_with("finish")).count();
    assert_eq!(finished(&h), 1);
    // Written, the tier is taken.
    let write = || crate::snapshots::write_manifest(&fx.store, &ready).unwrap();
    let mut h = small(&fx.store, 0, 0, 2 * GIB);
    h.finishes = Some(&write);
    let a = admit_2_gib(&mut h, &p, &HotKind::Hugetlbfs, 0).unwrap();
    assert_eq!((a.plan, finished(&h)), (PLANS[3], 1));
}

/// By that refusal it is tried in small pages. The last plan's says something else, which the first had.
#[test]
fn a_checkpoint_short_of_2_mib_pages_alone_says_so_whatever_the_last_plan_was_short_of() {
    let (fx, ready) = parent();
    let dump = crate::instance::dump_bytes(2 * GIB);
    let mut h = small(&fx.store, 0, dump, 0);
    h.in_pieces = true;
    let mut p = ready.clone();
    p.artifacts.mem.tiers.disk = None;
    crate::snapshots::write_manifest(&fx.store, &p).unwrap();
    let e = admit_2_gib(&mut h, &p, &HotKind::Hugetlbfs, 0).unwrap_err();
    assert!(h.asked.last().unwrap().starts_with("disk"), "{:?}", h.asked);
    assert!(crate::hugepool::in_pieces(&e).is_some(), "{e}");
    assert_eq!(h.held, 0);
}

/// Where small pages do, the parent's disk tier isn't waited for to have its 2 MiB ones.
#[test]
fn a_disk_tier_is_not_finished_for_2_mib_pages_where_there_are_small_ones() {
    let (fx, ready) = parent();
    let mut p = ready.clone();
    crate::snapshots::mark_disk_pending(&mut p);
    crate::snapshots::write_manifest(&fx.store, &p).unwrap();
    let finished = |falls_back, in_pieces| {
        let mut h = small(&fx.store, 0, 0, 2 * GIB);
        (h.falls_back, h.in_pieces) = (falls_back, in_pieces);
        admit_2_gib(&mut h, &p, &HotKind::Hugetlbfs, 0).unwrap_err();
        h.asked.iter().any(|a| a.starts_with("finish"))
    };
    assert!(!finished(true, true));
    // Nobody makes it in small ones, or what is short is memory of any kind.
    assert!(finished(false, true));
    assert!(finished(true, false));
}

#[test]
fn a_successor_off_2_mib_pages_counts_on_those_that_go_back() {
    use MemoryBacking::{File4k, Hugetlb2m, Uffd4k};
    let d = tempfile::tempdir().unwrap();
    let pool = |others: u64, grown: u64| {
        let files = [
            ("nr_hugepages", others + grown),
            ("surplus_hugepages", 0),
            ("grown", grown),
        ];
        for (name, pages) in files {
            std::fs::write(d.path().join(name), pages.to_string()).unwrap();
        }
        crate::hugepool::Pool {
            sysfs: d.path().to_owned(),
            grown_file: d.path().join("grown"),
            fixed: false,
            meminfo: None,
            vm: None,
            defragment_every: crate::hugepool::DEFRAGMENT_EVERY,
        }
    };
    assert!(leaves_the_pool(Hugetlb2m, Uffd4k));
    for (was, on) in [
        (Hugetlb2m, Hugetlb2m),
        (Uffd4k, Uffd4k),
        (Uffd4k, Hugetlb2m),
        (File4k, File4k),
    ] {
        assert!(!leaves_the_pool(was, on), "{was:?} {on:?}");
        assert!(!needs_room_beside(was, on, &pool(512, 0)));
    }
    // Of an administrator's pool nothing goes back, however much larger Propel made it.
    assert!(needs_room_beside(Hugetlb2m, Uffd4k, &pool(512, 0)));
    assert!(needs_room_beside(Hugetlb2m, Uffd4k, &pool(512, 4096)));
    let own = pool(0, 1024);
    assert!(!needs_room_beside(Hugetlb2m, Uffd4k, &own));
    std::fs::remove_file(own.sysfs.join("nr_hugepages")).unwrap();
    assert!(
        needs_room_beside(Hugetlb2m, Uffd4k, &own),
        "nobody knows whose they are"
    );
}

#[test]
fn an_error_that_is_no_refusal_ends_the_admission() {
    let (fx, mut p) = parent();
    p.id = "snp_GONE".into();
    let mut h = small(&fx.store, 0, 0, 2 * GIB);
    let e = admit_2_gib(&mut h, &p, &HotKind::Hugetlbfs, 0).unwrap_err();
    assert_ne!(e.code(), ErrorCode::CapacityExhausted, "{e}");
}

/// The parent's uploaded memory isn't the checkpoint's: restored from it, the instance would be
/// back where its parent was.
#[test]
fn a_checkpoint_never_inherits_its_parents_remote_tier() {
    let mut parent = crate::manifest::tests::sample();
    parent.artifacts.mem.tiers.remote = Some(crate::snapshots::tests::remote_tier(
        crate::manifest::RemoteTierState::Ready,
    ));
    let m = manifest(&parent, captured(Path::new("/x"), BTreeMap::new())).unwrap();
    assert!(m.artifacts.mem.tiers.remote.is_none());
}

/// Pulled, or pushed with `--drop-local`, its parent has no disk tier here, but it isn't memory-only.
/// The checkpoint's memory is nowhere else: hot alone, a reboot would lose it and no push would take it.
#[test]
fn a_checkpoint_of_a_snapshot_only_in_the_store_gets_a_disk_tier() {
    let mut parent = crate::manifest::tests::sample();
    parent.artifacts.mem.tiers = crate::manifest::Tiers {
        hot: None,
        disk: None,
        remote: Some(crate::snapshots::tests::remote_tier(
            crate::manifest::RemoteTierState::Ready,
        )),
        ..parent.artifacts.mem.tiers
    };
    let m = manifest(&parent, captured(Path::new("/x"), BTreeMap::new())).unwrap();
    assert!(crate::snapshots::disk_pending(&m));
    assert!(m.artifacts.mem.tiers.remote.is_none());
}

/// Its late plugins are in its memory alone, and its server image is its base's. A host that pulled it has that
/// image, and neither its memory nor the base.
#[test]
fn a_checkpoint_of_a_layered_snapshot_from_the_store_can_be_pushed_itself() {
    use crate::remote::{image_of, mem::MemStore, pull, push, snapshot_prefix, testkit};
    let (os, no) = (MemStore::new(), std::sync::atomic::AtomicBool::new(false));
    let (_d, built) = testkit::store();
    let cfg = testkit::cfg();
    let m = testkit::commit_layered(&built);
    push::push(&built, &cfg, &os, &m.id, &no).unwrap();

    let (_d, here) = testkit::store();
    let src = pull::Source {
        store: cfg.store_id(),
        prefix: snapshot_prefix(&cfg, &m.fingerprint_hash, &m.id),
        public: false,
        trusted: false,
    };
    let (parent, _) = pull::pull(&here, &os, &src, &m.id, false, &no).unwrap();
    let m = manifest(&parent, captured(Path::new("/x"), BTreeMap::new())).unwrap();
    assert!(crate::snapshots::disk_pending(&m) && crate::layers::is_layered(&m));
    let image = image_of(&m).unwrap();
    assert_eq!(Some(image), image_of(&parent));
    assert_eq!(std::fs::read(&image.path).unwrap(), testkit::SERVER_DIR);
}

#[test]
fn a_checkpoint_manifest_records_its_memory_plan() {
    let parent = crate::manifest::tests::sample();
    let hot = Path::new("/run/propel/hugetlbfs/snp_new.mem");
    let m = manifest(
        &parent,
        Captured {
            hot_kind: HotKind::Hugetlbfs,
            plan: PLANS[3],
            changed_bytes: 1196 << 20,
            ..captured(hot, BTreeMap::new())
        },
    )
    .unwrap();
    let v = serde_json::to_value(&m).unwrap().to_string();
    for want in [
        "\"checkpoint_hot\":\"parent\"",
        "\"staging\":\"disk\"",
        &format!("\"checkpoint_changed_bytes\":{}", 1196u64 << 20),
    ] {
        assert!(v.contains(want), "{want} in {v}");
    }
}
