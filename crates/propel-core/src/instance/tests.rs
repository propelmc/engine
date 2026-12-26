use super::testing::{put, record};
use super::*;
use crate::room::Loads;
use propel_proto::api::RoomPolicy;

const A: &str = "ins_01JQ7Z0000000000000000000A";
const B: &str = "ins_01JQ7Z1111111111111111111B";
const C: &str = "ins_01JQ8Z2222222222222222222C";

#[test]
fn ids_are_prefixed_ulids() {
    let id = instance_id();
    assert!(is_instance_id(&id), "{id}");
    assert_ne!(instance_id(), id);
    assert!(!is_instance_id("ins_short"));
    assert!(!is_instance_id("snp_01JQ7Z0000000000000000000A"));
    assert!(!is_instance_id("ins_01JQ7Z000000000000000000-A"));
}

#[test]
fn the_record_flattens_the_api_object_and_round_trips() {
    let r = record(A, Some("lobby-1"), InstanceState::Ready);
    let v = serde_json::to_value(&r).unwrap();
    assert_eq!(v["id"], A);
    assert_eq!(v["state"], "ready");
    assert_eq!(v["memory_backing"], "hugetlb-2m");
    assert_eq!(v["holder_pid"], 41);
    assert_eq!(v["log_offset"], 7);
    let back: Record = serde_json::from_value(v).unwrap();
    assert_eq!(back, r);
}

pub(super) fn spec() -> SpawnSpec {
    SpawnSpec {
        up_by_line: None,
        id: A.into(),
        name: None,
        owner: None,
        snapshot: "snp_X".into(),
        snapshot_name: Some("lobby".into()),
        program: "/fc".into(),
        vmstate: "/v".into(),
        hot: "/h".into(),
        memory_backing: MemoryBacking::Uffd4k,
        backing_reason: None,
        mem_mib: 2048,
        loads: Loads::Bytes(830 << 20),
        nonzero_bytes: 830 << 20,
        ports: vec![25565, 8100],
        egress: propel_proto::guest::LaunchEgress::Nat,
        slot: None,
        clock_offset_ms: 0,
        clock_from: Default::default(),
        inject_entropy: true,
        wait_ready: true,
        timeout_ms: 60_000,
        started_mono_ns: 1,
        warm_ms: Some(812.5),
        queued_ms: None,
        log_offset: None,
        created_at: None,
        run_dir: "/run/propel".into(),
        cgroup: true,
        chunks: None,
        huge_blocks: false,
        drives: Vec::new(),
        volume_disk: None,
        keep_slot: false,
        metadata: None,
        metadata_version: 1,
        pages: None,
        gvisor: None,
    }
}

/// A daemon that has small pages to go to, and the refusal it goes to them for.
fn falling_back() -> (crate::backing::BackingDecision, PropelError) {
    let backing = crate::backing::BackingDecision {
        fallback: Some(MemoryBacking::Uffd4k),
        ..crate::backing::BackingDecision::only(MemoryBacking::Hugetlb2m, "")
    };
    let refused = PropelError::CapacityExhausted {
        unit: "pages".into(),
        resource: "memory (the host could make only 5 of 1024 2 MiB pages)".into(),
        need: 1024,
        available: 5,
        retry_after_s: 1,
    };
    (backing, refused)
}

/// What a server is let in on is what it is counted as and restored from, with all that its start loads there.
#[test]
fn a_server_that_falls_back_takes_what_one_on_small_pages_needs() {
    use crate::manifest::HotKind;
    let (backing, refused) = falling_back();
    let huge = SpawnSpec {
        memory_backing: MemoryBacking::Hugetlb2m,
        loads: Loads::of_restore(MemoryBacking::Hugetlb2m, 830 << 20),
        ..spec()
    };
    let small = spec();
    assert_ne!(huge.loads, small.loads);
    let mut s = huge.clone();
    let mut asked = Vec::new();
    let got = s.take(&backing, &|| None, &mut |s| {
        asked.push((s.memory_backing, s.loads, s.reservation(RoomPolicy::Expected)));
        match s.memory_backing {
            MemoryBacking::Hugetlb2m => Err(refused.clone()),
            _ => Ok(7),
        }
    });
    assert_eq!(got, Ok(7));
    let of = |s: &SpawnSpec| (s.memory_backing, s.loads, s.reservation(RoomPolicy::Expected));
    assert_eq!(asked, [of(&huge), of(&small)]);
    assert!(matches!(asked[1].2, Reservation::Server { loads, .. } if loads == 830 << 20));
    let why = "the host could make only 5 of 1024 2 MiB pages";
    assert_eq!((of(&s), s.backing_reason.as_deref()), (of(&small), Some(why)));

    // In 2 MiB pages, or on small ones since its plan: as it is.
    let mut s = huge.clone();
    assert_eq!(s.take(&backing, &|| None, &mut |_| Ok(())), Ok(()));
    assert_eq!(s, huge);
    let mut its = SpawnSpec {
        backing_reason: Some(crate::backing::ITS_SNAPSHOT.into()),
        ..small
    };
    let before = its.clone();
    assert_eq!(its.take(&backing, &|| None, &mut |_| Ok(())), Ok(()));
    assert_eq!(its, before);

    // Refused there too: it waits, and is tried on 2 MiB pages again.
    let mut s = huge.clone();
    let short = PropelError::internal("short");
    let got = s.take(&backing, &|| None, &mut |s| {
        Err::<(), _>(match s.memory_backing {
            MemoryBacking::Hugetlb2m => refused.clone(),
            _ => short.clone(),
        })
    });
    assert_eq!((got, s), (Err(short), huge.clone()));

    // Its snapshot went to small pages as it waited, and there isn't the memory to copy that.
    let short = PropelError::CapacityExhausted {
        unit: "pages".into(),
        resource: "memory".into(),
        need: 2048,
        available: 1500,
        retry_after_s: 1,
    };
    for (hot, want) in [
        (Some(HotKind::file()), Ok(())),
        (Some(HotKind::Hugetlbfs), Err(short.clone())),
    ] {
        let mut s = huge.clone();
        let got = s.take(&backing, &|| hot.clone(), &mut |s| match s.memory_backing {
            MemoryBacking::Hugetlb2m => Err(short.clone()),
            _ => Ok(()),
        });
        assert_eq!(got, want);
        assert_eq!(of(&s), of(if want.is_ok() { &its } else { &huge }));
    }
}

/// Its record says what it is on, not what it was planned on.
#[test]
fn an_admitted_servers_record_says_what_it_is_on() {
    let mut r = testing::record(A, None, InstanceState::Starting);
    r.queued = true;
    r.instance.memory_backing = MemoryBacking::Hugetlb2m;
    let s = SpawnSpec {
        backing_reason: Some("in pieces".into()),
        ..spec()
    };
    r.admitted(&s);
    assert!(!r.queued);
    let of = crate::backing::On::of(&r.instance);
    assert_eq!(
        (of.backing, of.reason.as_deref()),
        (MemoryBacking::Uffd4k, Some("in pieces"))
    );
    r.admitted(&SpawnSpec {
        memory_backing: MemoryBacking::Hugetlb2m,
        ..spec()
    });
    let of = crate::backing::On::of(&r.instance);
    assert_eq!((of.backing, of.reason), (MemoryBacking::Hugetlb2m, None));
}

#[test]
fn a_restored_guest_gets_its_root_filesystem_then_its_server_or_volume() {
    let mut a = crate::manifest::tests::sample().artifacts;
    let drive = |path: &str, read_only| Drive {
        path: path.into(),
        read_only,
    };
    let of = |role: &str| {
        let i = a.images.iter().find(|i| i.role.as_str() == role).unwrap();
        drive(&i.path, true)
    };
    let (rootfs, server) = (of("rootfs"), of("server"));
    // In the guest's order whatever the manifest's.
    for _ in 0..2 {
        assert_eq!(drives(&a, false), [rootfs.clone(), server.clone()]);
        assert_eq!(drives(&a, true), [rootfs.clone(), drive("vol.ext4", false)]);
        a.images.reverse();
    }
}

#[test]
fn volume_backed_records_persist_across_daemons() {
    let d = tempfile::tempdir().unwrap();
    let store = crate::store::Store::new(&d.path().join("home"), &d.path().join("run"));
    assert!(persisted(&store).is_empty());
    let mut r = initial_record(&spec());
    r.instance.volume = Some("vol_1".into());
    r.instance.state = InstanceState::Asleep;
    assert!(r.is_kept());
    persist(&store, &r).unwrap();
    let mut b = r.clone();
    b.instance.id = "ins_01JQ9Z0000000000000000000B".into();
    b.instance.state = InstanceState::Stopped;
    persist(&store, &b).unwrap();
    assert_eq!(persisted(&store), vec![r.clone(), b.clone()]);
    // A record under another id's name, a stray file and garbage are skipped.
    let dir = persisted_dir(&store);
    std::fs::copy(
        dir.join(format!("{A}.json")),
        dir.join("ins_01JQ9Z0000000000000000000C.json"),
    )
    .unwrap();
    std::fs::write(dir.join("notes.txt"), b"x").unwrap();
    std::fs::write(dir.join("ins_01JQ9Z0000000000000000000D.json"), b"{").unwrap();
    assert_eq!(persisted(&store).len(), 2);
    forget(&store, A).unwrap();
    forget(&store, A).unwrap();
    forget(&store, "../../etc/passwd").unwrap();
    assert_eq!(persisted(&store), vec![b]);
    let mut bad = r;
    bad.instance.id = "../x".into();
    assert!(persist(&store, &bad).is_err());
}

#[test]
fn durable_spec_fields_are_optional_on_the_wire() {
    let mut s = spec();
    let v = serde_json::to_value(&s).unwrap();
    assert!(v.get("chunks").is_none() && v.get("volume_disk").is_none());
    s.chunks = Some("/var/lib/propel/snapshots/snp_H".into());
    s.volume_disk = Some("/var/lib/propel/volumes/vol_1/disk.ext4".into());
    let v = serde_json::to_value(&s).unwrap();
    assert_eq!(serde_json::from_value::<SpawnSpec>(v).unwrap(), s);
}

#[test]
fn the_spawn_spec_round_trips_and_refuses_unknown_fields() {
    let s = spec();
    let v = serde_json::to_value(&s).unwrap();
    assert_eq!(v["hot"], "/h");
    assert_eq!(serde_json::from_value::<SpawnSpec>(v.clone()).unwrap(), s);
    let mut bad = v;
    bad["surprise"] = serde_json::json!(1);
    assert!(serde_json::from_value::<SpawnSpec>(bad).is_err());
}

fn mkdir(root: &Path, id: &str, r: Option<&Record>) {
    put(root, id, r, false);
}

#[test]
fn listing_reads_records_and_reports_dead_holders_as_crashed() {
    let root = tempfile::tempdir().unwrap();
    let ready = record(A, Some("lobby-1"), InstanceState::Ready);
    mkdir(root.path(), A, Some(&ready));
    mkdir(root.path(), B, None);
    mkdir(root.path(), C, Some(&record(C, None, InstanceState::Failed)));
    mkdir(root.path(), "stray", None);
    std::fs::write(root.path().join(C).join(RECORD), b"{torn").unwrap();
    let live = |d: &Path| d.ends_with(A) || d.ends_with(B);
    let all = list(root.path(), &live);
    assert_eq!(all.iter().map(|l| l.id.as_str()).collect::<Vec<_>>(), [A, B, C]);
    assert_eq!(all[0].state(), InstanceState::Ready);
    assert_eq!(all[0].name(), Some("lobby-1"));
    assert_eq!(all[0].snapshot(), Some("snp_01JQ7Z0000000000000000000A"));
    assert_eq!(all[1].state(), InstanceState::Starting, "live, no record yet");
    assert_eq!(all[1].view(), None);
    assert_eq!(all[2].state(), InstanceState::Crashed, "unreadable and not live");

    let dead = list(root.path(), &|_| false);
    assert_eq!(
        dead[0].state(),
        InstanceState::Crashed,
        "ready, but the holder is gone"
    );
    assert_eq!(dead[0].view().unwrap().state, InstanceState::Crashed);
    mkdir(root.path(), C, Some(&record(C, None, InstanceState::Failed)));
    let dead = list(root.path(), &|_| false);
    assert_eq!(dead[2].state(), InstanceState::Failed, "a recorded failure stays");
    assert!(list(&root.path().join("missing"), &live).is_empty());
}

#[test]
fn find_takes_ids_prefixes_and_names() {
    let root = tempfile::tempdir().unwrap();
    mkdir(
        root.path(),
        A,
        Some(&record(A, Some("lobby"), InstanceState::Ready)),
    );
    mkdir(
        root.path(),
        B,
        Some(&record(B, Some("lobby"), InstanceState::Ready)),
    );
    mkdir(
        root.path(),
        C,
        Some(&record(C, Some("arena"), InstanceState::Ready)),
    );
    let all = list(root.path(), &|d: &Path| !d.ends_with(B));
    assert_eq!(find(&all, A).unwrap().id, A);
    assert_eq!(find(&all, "ins_01jq8z").unwrap().id, C, "case-insensitive prefix");
    let e = find(&all, "ins_01JQ7Z").unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::InvalidArgument);
    assert!(e.to_string().contains("matches 2 instances"), "{e}");
    assert_eq!(find(&all, "arena").unwrap().id, C);
    assert_eq!(find(&all, "lobby").unwrap().id, A, "the live one first");
    let e = find(&all, "ins_01").unwrap_err();
    assert_eq!(
        e.code(),
        propel_proto::ErrorCode::NotFound,
        "too short to be a prefix"
    );
    assert_eq!(
        find(&all, "nope").unwrap_err().code(),
        propel_proto::ErrorCode::NotFound
    );
    let all = list(root.path(), &|_| true);
    assert_eq!(
        find(&all, "lobby").unwrap().id,
        B,
        "the newest when both are live"
    );
}

fn whole(b: MemoryBacking, mem_mib: u32) -> Reservation {
    crate::room::of_server(RoomPolicy::Full, b, mem_mib, Loads::Nothing)
}

const MIB: u64 = 1 << 20;

/// A server of 2 GiB, counted as expected, whose start loads `loads` MiB.
fn server(loads: u64, fc_pid: Option<u32>) -> Reservation {
    Reservation::Server {
        bytes: 2 << 30,
        loads: loads * MIB,
        fc_pid,
    }
}

#[test]
fn a_reservation_keeps_what_it_is_for_as_its_process_starts() {
    assert_eq!(
        whole(MemoryBacking::Hugetlb2m, 2049),
        Reservation::Hugepages {
            pages: 1025,
            fc_pid: None
        }
    );
    let json = |r: Reservation| serde_json::to_value(r.with_pid(9)).unwrap();
    for (r, on_disk) in [
        (
            whole(MemoryBacking::Hugetlb2m, 4),
            serde_json::json!({"resource": "hugepages", "pages": 2, "fc_pid": 9}),
        ),
        (
            whole(MemoryBacking::Uffd4k, 1),
            serde_json::json!({"resource": "ram", "bytes": 1 << 20, "fc_pid": 9}),
        ),
        (
            server(3, None),
            serde_json::json!({"resource": "server", "bytes": 2u64 << 30, "loads": 3 << 20, "fc_pid": 9}),
        ),
    ] {
        assert_eq!(json(r), on_disk);
        assert_eq!(
            serde_json::from_value::<Reservation>(on_disk).unwrap(),
            r.with_pid(9)
        );
    }
    // Once its server answers it has loaded what it was to load, all of it or not. The others count as before.
    let up = server(1536, Some(9)).started();
    assert_eq!(up.left(1000 * MIB), (0, 512 * MIB));
    assert_eq!(server(1536, Some(9)).left(1000 * MIB), (0, 1048 * MIB));
    for b in [
        MemoryBacking::Hugetlb2m,
        MemoryBacking::Uffd4k,
        MemoryBacking::Memfd,
    ] {
        assert_eq!(whole(b, 2048).started(), whole(b, 2048));
    }
}

#[test]
fn a_refusal_says_why_a_server_counts_with_less_than_its_memory() {
    let sys = PoolHost {
        ram: Some(2000 * MIB),
        pool: 0.into(),
        grown: 0.into(),
        writes: Default::default(),
    };
    let with = |r: Reservation, holes| {
        admit_on(&sys, &|| (0, 1000 * MIB + 1), r, holes)
            .unwrap_err()
            .to_string()
    };
    let refused = |r| with(r, 0);
    assert_eq!(
        refused(server(0, None)),
        "capacity exhausted: 4 KiB guest RAM (512 MiB for it + 1001 MiB promised to other VMs and copies, \
         not yet used, + 512 MiB kept free for the host; a server of 2048 MiB counts with 512 MiB to grow) \
         needs 2025 MiB, 2000 MiB available"
    );
    let e = refused(server(830, None));
    assert!(
        e.contains("(1342 MiB for it + ")
            && e.contains(
                "; a server of 2048 MiB counts with the 830 MiB its start loads and 512 MiB to grow)"
            )
            && e.contains("needs 2855 MiB"),
        "{e}"
    );
    // Its hot file's part is its own, not something promised to others.
    let e = with(server(0, None), 420 * MIB);
    assert!(
        e.contains("(932 MiB for it + 1001 MiB promised to other VMs")
            && e.contains(
                "; a server of 2048 MiB counts with 512 MiB to grow; 420 MiB of it for what is still empty in \
                 its snapshot's memory)"
            )
            && e.contains("needs 2445 MiB"),
        "{e}"
    );
    let e = refused(server(2048, None));
    assert!(
        e.contains("(2048 MiB for it + ") && e.contains("; its start may take all of its 2048 MiB)"),
        "{e}"
    );
    // Whole after all: nothing to explain.
    for r in [server(1536, None), whole(MemoryBacking::File4k, 2048)] {
        let e = refused(r);
        assert!(
            e.contains("(2048 MiB for it + ") && !e.contains("counts with"),
            "{e}"
        );
    }
}

/// Each server on a hot file may fill other holes of it than the rest; while it is written, anything may.
#[test]
fn the_holes_of_a_hot_file_are_promised_to_each_server_on_it() {
    use std::slice::from_ref;
    let file = |name: &str| match name {
        "a.mem" => Some((2048 * MIB, 1200 * MIB)),
        "b.mem" => Some((2048 * MIB, 100 * MIB)),
        _ => None,
    };
    let on = |name: &str| {
        let path = Path::new("/run/x").join(name);
        Claim::restoring(server(0, None), MemoryBacking::File4k, &path)
    };
    let promised = |held: &[Claim]| promised_to_holes(held, &file) / MIB;
    let share = |held: &[Claim], new: &Claim| share_of_holes(held, new, &file) / MIB;
    let (a, b, woken) = (on("a.mem"), on("b.mem"), Claim::from(server(830, None)));
    assert_eq!(promised(&[]), 0);
    assert_eq!(promised(from_ref(&a)), 512);
    assert_eq!(
        promised(&[a.clone(), b.clone(), woken.clone(), a.clone()]),
        1024 + 100
    );
    assert_eq!(promised(&vec![a.clone(); 3]), 1200, "no more than there are");
    // What one more takes on.
    assert_eq!(share(&[], &a), 512);
    assert_eq!(share(&[a.clone(), b.clone()], &a), 512);
    assert_eq!(share(&[a.clone(), a.clone()], &a), 176);
    assert_eq!(share(&vec![a.clone(); 3], &a), 0);
    assert_eq!(share(&vec![a.clone(); 3], &b), 100);
    assert_eq!(share(from_ref(&a), &woken), 0, "it maps none");
    // A file that isn't there yet, or not in RAM.
    assert_eq!((promised(&[on("c.mem")]), share(&[], &on("c.mem"))), (0, 0));
    // One being written: all it lacks, whoever waits for it.
    let filling = Claim::filling("a.mem");
    assert_eq!(filling.res.need(), (0, 0));
    assert_eq!(promised(from_ref(&filling)), 1200);
    assert_eq!(promised(&[a.clone(), filling]), 1200);
    // Counted whole, one server may fill all of it.
    let whole = whole(MemoryBacking::File4k, 2048);
    let whole = Claim::restoring(whole, MemoryBacking::File4k, Path::new("a.mem"));
    assert_eq!(promised(from_ref(&whole)), 1200);
    assert_eq!(share(&[], &whole), 1200);
    // Another backing's servers don't map it.
    let uffd = Claim::restoring(server(830, None), MemoryBacking::Uffd4k, Path::new("a.mem"));
    assert_eq!(uffd, woken);
}

/// A server that maps its hot file fills that file's holes; one that gets its memory another way maps none.
#[test]
fn a_spawn_names_the_hot_file_that_its_server_maps() {
    let of = |f: &dyn Fn(&mut SpawnSpec)| {
        let mut s = SpawnSpec {
            hot: "/run/propel/shm/hot/snp_X.mem".into(),
            memory_backing: MemoryBacking::File4k,
            loads: Loads::Nothing,
            ..spec()
        };
        f(&mut s);
        for room in [RoomPolicy::Expected, RoomPolicy::Full] {
            assert_eq!(s.claim(room).res, s.reservation(room));
        }
        s.claim(RoomPolicy::Expected).hot
    };
    assert_eq!(of(&|_| ()), Some(HotUse::Maps("snp_X.mem".into())));
    assert_eq!(of(&|s| s.memory_backing = MemoryBacking::Uffd4k), None);
    assert_eq!(of(&|s| s.chunks = Some("/s".into())), None, "a volume's chunks");
    assert_eq!(of(&|s| s.hot = PathBuf::new()), None, "a cold boot");
}

/// What a server may fill of its hot file, and what of that nobody is promised yet: of its own file, whatever
/// runs on others.
#[test]
fn the_holes_of_a_servers_own_hot_file_are_what_it_may_fill() {
    let file = |name: &str| matches!(name, "a.mem" | "b.mem").then_some((1024 * MIB, 1000 * MIB));
    let on = |name: &str| Claim::restoring(server(0, None), MemoryBacking::File4k, Path::new(name));
    let (a, b, woken) = (on("a.mem"), on("b.mem"), Claim::from(server(830, None)));
    let of = |held: &[Claim], server: &Claim| {
        let h = holes_of(held, server, &file);
        (h.all / MIB, h.promised / MIB)
    };
    assert_eq!(of(std::slice::from_ref(&a), &a), (1000, 256));
    let mut held = vec![a.clone(), woken.clone()];
    held.extend(vec![b.clone(); 4]);
    assert_eq!(of(&held, &a), (1000, 256), "four on another file change nothing");
    assert_eq!(of(&held, &b), (1000, 1000));
    held.push(a.clone());
    assert_eq!(of(&held, &a), (1000, 512));
    assert_eq!(of(&held, &woken), (0, 0), "it maps none");
    assert_eq!(of(&[on("c.mem")], &on("c.mem")), (0, 0), "not in RAM");
}

/// A live server touches all of its memory only where what it lacks of it is there.
#[test]
fn a_server_may_touch_all_of_its_memory_where_there_is_room_for_it() {
    let headroom = RAM_HEADROOM_MIB * MIB;
    let limit = 2048 * MIB;
    let expected = server(0, None);
    let whole = whole(MemoryBacking::File4k, 2048);
    let ask = |left, others, res: &Reservation, used, all, promised| {
        let live = || (0, others + res.left(used).1 + promised);
        all_of_on(
            &PoolHost::with_ram(left),
            &live,
            res,
            used,
            Holes { all, promised },
        )
    };
    // Expected to use a part: what it isn't promised yet has to fit beside what all are promised.
    let used = 300 * MIB;
    for others in [0, 700 * MIB] {
        for (all, promised) in [(0, 0), (900 * MIB, 512 * MIB)] {
            let enough = limit - used + all + others + headroom;
            let rest = limit - used - 512 * MIB + all - promised;
            assert_eq!(ask(enough, others, &expected, used, all, promised), Ok(rest));
            assert!(ask(enough - 1, others, &expected, used, all, promised).is_err());
        }
    }
    // It went beyond its share, so that nobody looked whether there is room for the rest: that is asked now.
    let used = 1600 * MIB;
    let enough = limit - used + headroom;
    assert_eq!(ask(enough, 0, &expected, used, 0, 0), Ok(0));
    assert!(ask(enough - 1, 0, &expected, used, 0, 0).is_err());
    // Counted whole, there was room as it started, and others are promised theirs beside it: it only has to be
    // there still. A woken server on a host that other programs filled is saved as it is.
    let (used, others) = (990 * MIB, 4096 * MIB);
    for holes in [0, 900 * MIB] {
        let enough = limit - used + holes + crate::room::SHORT_BELOW;
        assert_eq!(ask(enough, others, &whole, used, holes, holes), Ok(0));
        assert!(ask(enough - 1, others, &whole, used, holes, holes).is_err());
        assert!(ask(100 * MIB, others, &whole, used, holes, holes).is_err());
    }
    // One that has all of it takes nothing, however little is left.
    for res in [expected, whole] {
        assert_eq!(ask(0, others, &res, limit, 0, 0), Ok(0));
        assert_eq!(
            ask(0, others, &res, limit + 5 * MIB, 0, 0),
            Ok(0),
            "Firecracker's own on top"
        );
        assert!(ask(0, others, &res, limit, 1, 1).is_err(), "but for its hot file");
    }
    let pooled = Reservation::Hugepages {
        pages: 1024,
        fc_pid: None,
    };
    assert_eq!(ask(0, 0, &pooled, 0, 0, 0), Ok(0));
}

/// Firecracker's guest memory on a hugetlbfs hot file after a restore, in the kernel's
/// `show_numa_map` format (`fs/proc/task_mmu.c`): `huge` vmas count in huge pages, `anon=` are
/// the copy-on-write ones. A 1 GiB hugetlb vma doesn't count against the 2 MiB pool.
const NUMA_MAPS: &str = "\
55d0b6a00000 default file=/usr/local/bin/firecracker mapped=180 N0=180 kernelpagesize_kB=4
7f2a40000000 default file=/run/propel/hugetlbfs/snp_01JQ.mem huge dirty=37 mapped=412 anon=37 N0=412 kernelpagesize_kB=2048
7f2b40000000 default file=/run/propel/hugetlbfs/snp_01JQ.mem huge mapped=3 N0=3 kernelpagesize_kB=2048
7f2c00000000 default anon=812 dirty=812 N0=812 kernelpagesize_kB=4
7f2d00000000 default huge anon=5 dirty=5 N0=5 kernelpagesize_kB=1048576
";

#[test]
fn hugetlb_consumption_is_the_anon_2m_pages() {
    assert_eq!(hugetlb_anon_pages(NUMA_MAPS), 37);
    assert_eq!(hugetlb_anon_pages(""), 0);
}

#[test]
fn ram_consumption_and_availability_parse() {
    let status = "Name:\tfirecracker\nVmRSS:\t 2101248 kB\nRssAnon:\t 1048576 kB\nRssFile:\t    2048 kB\n";
    assert_eq!(anon_bytes(status), 1 << 30);
    assert_eq!(anon_bytes("VmRSS: 1 kB\n"), 0);
    assert_eq!(anon_bytes("RssAnon: x kB\n"), 0);
    let meminfo = "MemTotal:       16303448 kB\nMemFree:          912344 kB\nMemAvailable:    8388608 kB\n";
    assert_eq!(mem_available(meminfo), Some(8 << 30));
    assert_eq!(mem_available("MemTotal: 1 kB\n"), None);
}

#[test]
fn outstanding_is_the_unconsumed_promise_per_resource() {
    let live = [
        Reservation::Hugepages {
            pages: 1024,
            fc_pid: Some(1),
        },
        Reservation::Hugepages {
            pages: 1024,
            fc_pid: Some(2),
        },
        Reservation::Ram {
            bytes: 2 << 30,
            fc_pid: Some(3),
        },
        Reservation::Ram {
            bytes: 1 << 30,
            fc_pid: None,
        },
        // Room to grow by, for as long as it has any, and what it hasn't loaded yet.
        server(830, Some(4)),
        server(0, Some(5)),
    ];
    let used = |r: &Reservation| match r {
        Reservation::Hugepages { fc_pid: Some(1), .. } => 100,
        Reservation::Hugepages { fc_pid: Some(2), .. } => 5000,
        Reservation::Ram { fc_pid: Some(3), .. } => 1 << 30,
        Reservation::Server { fc_pid: Some(4), .. } => 400 * MIB,
        Reservation::Server { fc_pid: Some(5), .. } => 1800 * MIB,
        _ => 0,
    };
    let servers = (430 + 512) * MIB + 248 * MIB;
    assert_eq!(outstanding(&live, &used), (924, (1 << 30) + (1 << 30) + servers));
    assert_eq!(outstanding(&[], &used), (0, 0));
}

#[test]
fn ram_admission_needs_the_promise_the_others_and_headroom() {
    let gib = 1u64 << 30;
    let headroom = RAM_HEADROOM_MIB << 20;
    ram_admits(4 * gib + headroom, 2 * gib, 2 * gib, RamUse::Guest4k).unwrap();
    let e = ram_admits(4 * gib + headroom - 1, 2 * gib, 2 * gib, RamUse::Guest4k).unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::CapacityExhausted);
    assert_eq!(
        e.to_string(),
        "capacity exhausted: 4 KiB guest RAM (2048 MiB for it + 2048 MiB promised to other VMs \
         and copies, not yet used, + 512 MiB kept free for the host) needs 4608 MiB, 4607 MiB \
         available"
    );
    // Each part is rounded up, and the sum is theirs.
    let e = ram_admits(0, 1, 1, RamUse::Guest4k).unwrap_err().to_string();
    assert!(
        e.contains("(1 MiB for it + 1 MiB promised") && e.contains("needs 514 MiB"),
        "{e}"
    );
    // Nothing promised: nothing said of it.
    let e = ram_admits(gib, 0, 4112 << 20, RamUse::Build).unwrap_err();
    assert_eq!(
        e.to_string(),
        "capacity exhausted: build RAM (4112 MiB for it + 512 MiB kept free for the host) needs \
         4624 MiB, 1024 MiB available"
    );
    // Each use names its own resource, never another backend's.
    for (what, name) in [
        (RamUse::Sandbox, "gVisor sandbox RAM"),
        (RamUse::CheckpointStaging, "checkpoint staging RAM"),
        (RamUse::HibernateStaging, "hibernate staging RAM"),
        (RamUse::Build, "build RAM"),
        (RamUse::TmpfsHot, "tmpfs hot tier RAM"),
    ] {
        let e = ram_admits(0, 0, gib, what).unwrap_err();
        let s = e.to_string();
        assert!(s.starts_with(&format!("capacity exhausted: {name} (")), "{s}");
        assert!(!s.contains("4 KiB guest") || what == RamUse::Guest4k, "{s}");
    }
    assert_eq!(
        RamUse::of(&whole(MemoryBacking::Uffd4k, 1)),
        Some(RamUse::Guest4k)
    );
    assert_eq!(RamUse::of(&whole(MemoryBacking::Memfd, 1)), Some(RamUse::Sandbox));
    assert_eq!(RamUse::of(&whole(MemoryBacking::Hugetlb2m, 1)), None);
}

#[test]
fn eviction_retries_only_capacity_refusals_while_something_goes() {
    let short = || PropelError::CapacityExhausted {
        unit: "pages".into(),
        resource: "2 MiB hugepages".into(),
        need: 2,
        available: 1,
        retry_after_s: 1,
    };
    // Two evictions make room.
    let (tries, evictions) = (std::cell::Cell::new(0), std::cell::Cell::new(0));
    let r = with_eviction(
        || {
            tries.set(tries.get() + 1);
            if tries.get() < 3 { Err(short()) } else { Ok(7) }
        },
        |e| {
            assert_eq!(e.code(), propel_proto::ErrorCode::CapacityExhausted);
            evictions.set(evictions.get() + 1);
            true
        },
    );
    assert_eq!((r.unwrap(), tries.get(), evictions.get()), (7, 3, 2));
    // Nothing left to evict: the refusal stands.
    let e = with_eviction(|| Err::<(), _>(short()), |_| false).unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::CapacityExhausted);
    // Any other error ends it at once, nothing evicted.
    let evicted = std::cell::Cell::new(false);
    let e = with_eviction(
        || Err::<(), _>(PropelError::Internal("x".into())),
        |_| {
            evicted.set(true);
            true
        },
    )
    .unwrap_err();
    assert_eq!(
        (e.code(), evicted.get()),
        (propel_proto::ErrorCode::Internal, false)
    );
}

#[test]
fn a_held_lock_is_live_and_a_released_one_is_not() {
    let d = tempfile::tempdir().unwrap();
    assert!(!lock_held(d.path()), "no lock file");
    let l = crate::fsx::try_lock_file(&d.path().join(HOLDER_LOCK))
        .unwrap()
        .unwrap();
    assert!(lock_held(d.path()));
    assert!(lock_held(d.path()), "a probe doesn't disturb it");
    drop(l);
    assert!(!lock_held(d.path()));
}

#[test]
fn dependents_are_the_live_instances_of_a_snapshot() {
    let root = tempfile::tempdir().unwrap();
    let snp = "snp_01JQ7Z0000000000000000000A";
    mkdir(root.path(), A, Some(&record(A, None, InstanceState::Ready)));
    mkdir(root.path(), B, Some(&record(B, None, InstanceState::Ready)));
    let _l = crate::fsx::try_lock_file(&root.path().join(A).join(HOLDER_LOCK))
        .unwrap()
        .unwrap();
    assert_eq!(dependents(root.path(), snp), [A], "B's holder is gone");
    assert!(dependents(root.path(), "snp_other").is_empty());
    assert_eq!(list_here(root.path()).len(), 2);
}

#[test]
fn rm_force_kills_running_instances_but_not_spawns_in_flight() {
    let snp = "snp_01JQ7Z0000000000000000000A";
    let at = |id: &str, state, live| Listed {
        id: id.to_owned(),
        dir: PathBuf::from("/run/propel/instances").join(id),
        record: Some(record(id, None, state)),
        live,
    };
    let all = [
        at(A, InstanceState::Ready, true),
        at(B, InstanceState::Killing, true),
        // Queued for capacity (or restoring): it holds the store until it reports.
        at(C, InstanceState::Starting, true),
        // Exited: nothing to kill.
        at("ins_01JQ9Z3333333333333333333D", InstanceState::Crashed, false),
        Listed {
            id: "ins_01JQ9Z4444444444444444444E".into(),
            dir: PathBuf::from("/x"),
            record: None,
            live: true,
        },
    ];
    assert_eq!(force_victims(&all, snp), [A, B]);
    assert!(force_victims(&all, "snp_other").is_empty());
    // A plain rm still sees the spawn in flight as a dependent.
    assert_eq!(dependents_in(&all, snp).count(), 3);
}

#[test]
fn a_volumes_cold_boot_never_holds_its_template() {
    let snp = "snp_01JQ7Z0000000000000000000A";
    let vol = |cold_boot| {
        let mut r = record(A, None, InstanceState::Ready);
        r.instance.volume = Some("vol_01JQ7Z0000000000000000000A".into());
        r.cold_boot = cold_boot;
        Listed {
            id: A.to_owned(),
            dir: PathBuf::from("/x"),
            record: Some(r),
            live: true,
        }
    };
    let cold = [vol(true)];
    assert_eq!(dependents_in(&cold, snp).count(), 0);
    assert!(force_victims(&cold, snp).is_empty());
    // A restore from its hibernate snapshot reads it.
    let restored = [vol(false)];
    assert_eq!(force_victims(&restored, snp), [A]);
}

#[test]
fn the_load_body_resumes_and_names_the_backend() {
    let vmstate = Path::new("/var/lib/propel/snapshots/snp_X/vmstate");
    let huge = Path::new("/run/propel/hugetlbfs/snp_X.mem");
    assert_eq!(
        load_body(vmstate, MemoryBacking::Hugetlb2m, huge),
        serde_json::json!({"snapshot_path": "/var/lib/propel/snapshots/snp_X/vmstate",
               "mem_backend": {"backend_type": "File", "backend_path": "/run/propel/hugetlbfs/snp_X.mem"},
               "resume_vm": true})
    );
    let tmp = Path::new("/run/propel/shm/hot/snp_X.mem");
    assert_eq!(
        mem_backend(MemoryBacking::File4k, tmp),
        serde_json::json!({"backend_type": "File", "backend_path": "/run/propel/shm/hot/snp_X.mem"})
    );
    assert_eq!(
        load_body(vmstate, MemoryBacking::Uffd4k, tmp)["mem_backend"],
        serde_json::json!({"backend_type": "Uffd", "backend_path": "uffd.sock"}),
        "the socket is relative to the instance dir"
    );
}

#[test]
fn the_monotonic_clock_moves_forward() {
    let a = mono_ns();
    // Windows' tick count moves in steps of up to ~16 ms.
    std::thread::sleep(std::time::Duration::from_millis(40));
    let b = mono_ns();
    assert!(a > 0 && b - a >= 2_000_000, "{a} {b}");
}

#[test]
fn the_recorder_keeps_the_file_and_the_memory_copy_in_step() {
    let d = tempfile::tempdir().unwrap();
    let mut r = record(A, None, InstanceState::Starting);
    let rec = Recorder::new(d.path(), r.clone());
    assert_eq!(rec.dir(), d.path());
    assert_eq!(read_record(d.path()), Some(r.clone()));
    r.instance.state = InstanceState::Ready;
    rec.put(&r);
    assert_eq!(rec.clone().get(), r);
    assert_eq!(read_record(d.path()), Some(r));
}

#[test]
fn a_first_record_is_starting_with_the_specs_knobs() {
    let mut s = spec();
    s.slot = Some(5);
    s.name = Some("lobby-1".into());
    let r = initial_record(&s);
    assert_eq!(r.instance.state, InstanceState::Starting);
    assert_eq!(r.instance.slot, Some(5));
    assert_eq!(r.instance.timings_ms.warm, Some(812.5));
    assert_eq!(r.instance.name.as_deref(), Some("lobby-1"));
    assert_eq!(r.holder_pid, std::process::id());
    assert!(r.inject_entropy && r.clock_offset_ms == 0);
    assert!(r.instance.created_at.parse::<jiff::Timestamp>().is_ok());
    // One that carries another on has been up as long as that one.
    s.created_at = Some("2026-12-09T00:00:00Z".into());
    assert_eq!(initial_record(&s).instance.created_at, "2026-12-09T00:00:00Z");
}

#[test]
fn several_instances_number_their_name() {
    assert_eq!(instance_name(Some("lobby"), 0, 1).as_deref(), Some("lobby"));
    assert_eq!(instance_name(Some("lobby"), 2, 4).as_deref(), Some("lobby-3"));
    assert_eq!(instance_name(None, 0, 4), None);
}

#[test]
fn auto_names_take_the_lowest_free_numbers_and_stay_valid() {
    assert_eq!(auto_names(Some("survival"), [], 1), ["survival-1"]);
    assert_eq!(
        auto_names(Some("survival"), ["survival-1", "survival-3", "skyblock-2"], 3),
        ["survival-2", "survival-4", "survival-5"]
    );
    // Freed numbers come back; other bases don't count.
    assert_eq!(auto_names(Some("a"), ["a-2", "b-1"], 1), ["a-1"]);
    // An unnamed snapshot (or an empty name) gets the default base.
    assert_eq!(auto_names(None, ["srv-1"], 2), ["srv-2", "srv-3"]);
    assert_eq!(auto_names(Some(""), [], 1), ["srv-1"]);
    assert!(auto_names(Some("x"), [], 0).is_empty());
    // A 63-character base is cut so `<base>-<n>` still passes name validation.
    let long = "a".repeat(63);
    for n in auto_names(Some(&long), [], 12) {
        assert!(n.len() <= 63, "{n}");
        crate::build::check_name(&n).unwrap();
    }
    let ten = auto_names(Some(&long), [], 10);
    assert_eq!(ten[9], format!("{}-10", "a".repeat(60)));
}

#[test]
fn an_instances_dir_is_under_the_run_dirs_instances() {
    assert_eq!(
        dir_of(Path::new("/run/propel"), A),
        crate::store::instances_dir(Path::new("/run/propel")).join(A)
    );
}

#[test]
fn the_recorder_owns_the_metadata_put_never_overwrites_it() {
    let d = tempfile::tempdir().unwrap();
    let mut r = record(A, None, InstanceState::Starting);
    r.metadata = Some(serde_json::json!({"team": "red"}));
    let rec = Recorder::new(d.path(), r.clone());
    // The instance thread's own copy (stale metadata) doesn't clobber what `set_mds` set.
    rec.set_mds(Some(serde_json::json!({"team": "blue"})), 2);
    r.instance.state = InstanceState::Ready;
    r.metadata = None;
    r.metadata_version = 0;
    // What it wrote comes back: the copy a caller persists or keeps carries the metadata.
    let merged = rec.put(&r);
    assert_eq!(merged.instance.state, InstanceState::Ready);
    assert_eq!(
        (merged.metadata.clone(), merged.metadata_version),
        (Some(serde_json::json!({"team": "blue"})), 2)
    );
    let got = rec.get();
    assert_eq!(got, merged);
    assert_eq!(got.instance.state, InstanceState::Ready);
    assert_eq!(
        (got.metadata, got.metadata_version),
        (Some(serde_json::json!({"team": "blue"})), 2)
    );
    let on_disk = read_record(d.path()).unwrap();
    assert_eq!(on_disk.metadata_version, 2);
    assert_eq!(on_disk.metadata_or_empty(), serde_json::json!({"team": "blue"}));
}

#[test]
fn a_record_names_itself_to_the_metadata_service() {
    let mut s = spec();
    s.slot = Some(5);
    s.name = Some("lobby-1".into());
    s.metadata = Some(serde_json::json!([1]));
    let r = initial_record(&s);
    assert_eq!(
        (r.metadata.clone(), r.metadata_version),
        (Some(serde_json::json!([1])), 0)
    );
    let m = r.mds_instance();
    assert_eq!(
        (m.id.as_str(), m.name.as_deref(), m.snapshot.as_str(), m.slot),
        (
            r.instance.id.as_str(),
            Some("lobby-1"),
            r.instance.snapshot.as_str(),
            Some(5)
        )
    );
    assert_eq!(m.created_at, r.instance.created_at);
    assert_eq!(
        record(A, None, InstanceState::Ready).metadata_or_empty(),
        serde_json::json!({})
    );
    // Version 0 (never pushed) stays out of state.json; the spec's version defaults to 1.
    assert!(
        serde_json::to_value(&r)
            .unwrap()
            .get("metadata_version")
            .is_none()
    );
    let back: SpawnSpec = serde_json::from_value({
        let mut v = serde_json::to_value(&s).unwrap();
        v.as_object_mut().unwrap().remove("metadata_version");
        v
    })
    .unwrap();
    assert_eq!(back.metadata_version, 1);
    assert!(check_metadata(&serde_json::json!({"k": "v"})).is_ok());
    let big = serde_json::json!({"k": "x".repeat(64 << 10)});
    assert_eq!(
        check_metadata(&big).unwrap_err().code(),
        propel_proto::ErrorCode::InvalidArgument
    );
}

#[test]
fn a_gvisor_sandbox_reserves_ram_and_counts_its_cgroup() {
    let r = whole(MemoryBacking::Memfd, 2048);
    assert_eq!(
        r,
        Reservation::Sandbox {
            bytes: 2 << 30,
            pid: None
        }
    );
    let r = r.with_pid(7);
    assert_eq!(
        serde_json::to_value(r).unwrap(),
        serde_json::json!({"resource": "sandbox", "bytes": 2u64 << 30, "pid": 7})
    );
    // RAM, like a 4 KiB guest: what its cgroup doesn't hold yet is still promised.
    let used = |r: &Reservation| match r {
        Reservation::Sandbox { pid: Some(7), .. } => 3 << 29,
        _ => 0,
    };
    assert_eq!(outstanding(&[r], &used), (0, 1 << 29));
    assert_eq!(
        cgroup_of("0::/propel/instances/ins_1\n"),
        Some("propel/instances/ins_1")
    );
    assert_eq!(cgroup_of("1:name=systemd:/x\n0::/a/b\n"), Some("a/b"));
    assert_eq!(cgroup_of("0::/\n"), None, "the root: nothing to read");
    assert_eq!(cgroup_of("1:cpu:/x\n"), None, "cgroup v1 only");
    // Only a sandbox's own cgroup counts: the service's holds every sandbox's usage.
    let id = instance_id();
    let own = format!("0::/propel/instances/{id}\n");
    assert_eq!(
        sandbox_cgroup(&own),
        Some(format!("propel/instances/{id}").as_str())
    );
    let build = "0::/propel/instances/bld-01JQ7Z0000000000000000000A\n";
    assert_eq!(
        sandbox_cgroup(build),
        Some("propel/instances/bld-01JQ7Z0000000000000000000A")
    );
    assert_eq!(sandbox_cgroup("0::/system.slice/propel.service\n"), None);
    assert_eq!(sandbox_cgroup("0::/\n"), None);
    // Its anon and shmem (the memfd), never its page cache.
    let stat = "anon 1048576\nfile 999999999\nkernel 4096\nshmem 2097152\nshmem_thp 0\nfile_mapped 7\n";
    assert_eq!(sandbox_bytes(stat), 3 << 20);
    assert_eq!(sandbox_bytes("anon x\nfile 5\n"), 0);
    assert_eq!(sandbox_bytes(""), 0);
    // A sandbox's memory file is named like a file backing's (never loaded by Firecracker).
    assert_eq!(
        mem_backend(MemoryBacking::Memfd, Path::new("/h")),
        serde_json::json!({"backend_type": "File", "backend_path": "/h"})
    );
}

#[test]
fn a_gvisor_spawn_spec_records_its_backend() {
    use propel_proto::api::BackendId;
    let mut s = spec();
    assert_eq!(s.backend(), crate::vm::MICROVMS);
    assert_eq!(initial_record(&s).instance.backend, crate::vm::MICROVMS);
    s.memory_backing = MemoryBacking::Memfd;
    s.gvisor = Some(GvisorRestore {
        runsc: "/r/runsc".into(),
        root: "/r/roots/r-1".into(),
        pages_meta: "/s/pages_meta.img".into(),
        image_dir: "/run/propel/shm/gvisor/ins_1".into(),
        vcpus: 2,
        run_mib: 256,
        tmp_mib: 64,
    });
    assert_eq!(s.backend(), BackendId::Gvisor);
    let r = initial_record(&s);
    assert_eq!(
        (r.instance.backend, r.instance.memory_backing),
        (BackendId::Gvisor, MemoryBacking::Memfd)
    );
    // It round-trips (the supervisor's spec file), and is left out when absent.
    let v = serde_json::to_value(&s).unwrap();
    assert_eq!(v["gvisor"]["vcpus"], 2);
    let back: SpawnSpec = serde_json::from_value(v).unwrap();
    assert_eq!(back.gvisor, s.gvisor);
    assert!(serde_json::to_value(spec()).unwrap().get("gvisor").is_none());
}

/// A host of plain numbers: the pool's pages come out of `MemAvailable`, a page is free unless held.
struct PoolHost {
    /// `None`: `/proc/meminfo` doesn't say.
    ram: Option<u64>,
    pool: std::cell::Cell<u64>,
    grown: std::cell::Cell<u64>,
    /// Every `nr_hugepages` written.
    writes: std::cell::RefCell<Vec<u64>>,
}

impl PoolHost {
    /// One with `ram` available and no pool.
    fn with_ram(ram: u64) -> PoolHost {
        PoolHost {
            ram: Some(ram),
            pool: 0.into(),
            grown: 0.into(),
            writes: Default::default(),
        }
    }
}

impl crate::hugepool::PoolSys for PoolHost {
    fn total(&self) -> Result<u64> {
        Ok(self.pool.get())
    }
    fn persistent(&self) -> Result<u64> {
        Ok(self.pool.get())
    }
    fn usable(&self) -> Result<u64> {
        Ok(self.pool.get())
    }
    fn set_total(&self, n: u64) -> Result<()> {
        self.pool.set(n);
        self.writes.borrow_mut().push(n);
        Ok(())
    }
    fn grown(&self) -> u64 {
        self.grown.get()
    }
    fn set_grown(&self, n: u64) -> Result<()> {
        self.grown.set(n);
        Ok(())
    }
    fn fixed(&self) -> bool {
        false
    }
    fn mem_available(&self) -> Option<u64> {
        Some(self.ram? - self.pool.get() * crate::hugepool::PAGE_BYTES)
    }
    fn defragment(&self, _: crate::hugepool::Defragment) -> bool {
        false
    }
    fn compact_again(&self) -> bool {
        false
    }
    fn compacting_helps(&self) {}
}

/// The pages the last instance left behind are still there for the hot tier of the build (or the
/// checkpoint) that is admitted next, unless its VM needs their RAM.
#[test]
fn a_ram_admission_takes_idle_hugepages_only_when_short() {
    let gib = 1u64 << 30;
    let pages = 2 * gib / crate::hugepool::PAGE_BYTES;
    let host = |ram| PoolHost {
        ram: Some(ram),
        pool: pages.into(),
        grown: pages.into(),
        writes: Default::default(),
    };
    let none = || (0, 0);
    // A build's VM and staging copy fit beside the pool: it is not touched, and neither does the
    // hot tier after them have to grow it.
    let h = host(8 * gib);
    room_on(&h, &none, 0, 4 * gib, RamUse::Build).unwrap();
    crate::hugepool::ensure_usable(&h, &|| pages, &|| 0, 64).unwrap();
    assert_eq!((h.pool.get(), h.writes.borrow().len()), (pages, 0));
    // A checkpoint asks for both at once.
    room_on(&h, &none, pages, 2 * gib, RamUse::CheckpointStaging).unwrap();
    assert!(h.writes.borrow().is_empty(), "{:?}", h.writes.borrow());
    // Short of RAM, the pool goes first, and that is enough.
    let h = host(5 * gib);
    room_on(&h, &none, 0, 4 * gib, RamUse::Build).unwrap();
    assert_eq!((h.pool.get(), h.grown.get()), (0, 0));
    // But not the pages that the same admission is for: they would be grown again at once.
    let h = host(4 * gib);
    room_on(&h, &none, pages / 2, 2 * gib, RamUse::CheckpointStaging).unwrap();
    assert_eq!(*h.writes.borrow(), [pages / 2]);
    // What live instances were promised stays, however short.
    let h = host(5 * gib);
    let e = room_on(&h, &|| (pages, 0), 0, 4 * gib, RamUse::Build).unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::CapacityExhausted, "{e}");
    assert_eq!(h.pool.get(), pages);
    // Short even without the pool: refused.
    let e = room_on(&host(4 * gib), &none, 0, 4 * gib, RamUse::Build).unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::CapacityExhausted, "{e}");
    // A host that can't be read isn't short: the pool stays.
    let h = PoolHost { ram: None, ..host(0) };
    let e = room_on(&h, &none, 0, gib, RamUse::Build).unwrap_err();
    assert_eq!(e.code(), propel_proto::ErrorCode::Internal, "{e}");
    assert!(h.writes.borrow().is_empty());
}

#[test]
fn a_successor_of_another_snapshot_lacks_what_the_old_server_doesnt_leave() {
    let gib = |n: u64| n << 30;
    let of = |b, mib| whole(b, mib);
    let (small, big) = (MemoryBacking::File4k, MemoryBacking::Hugetlb2m);
    // On small pages: what the old one has taken and what it is still promised, both.
    let old = of(small, 2048);
    for used in [0, gib(1), gib(2)] {
        assert_eq!(old.lacks_for(used, &of(small, 2048), false), (0, 0));
        assert_eq!(old.lacks_for(used, &of(small, 1024), false), (0, 0));
        assert_eq!(old.lacks_for(used, &of(small, 3072), false), (0, gib(1)));
    }
    // What a server that answers never loaded isn't its to leave: it was given back to everybody.
    let answers = Reservation::Server {
        bytes: gib(2),
        loads: 0,
        fc_pid: None,
    };
    let left = 300 * MIB + answers.left(300 * MIB).1;
    let new = of(small, 2048);
    assert_eq!(
        answers.lacks_for(300 * MIB, &new, false),
        (0, new.need().1 - left)
    );
    // 2 MiB pages: those of the old one are the new one's.
    let old = of(big, 2048);
    assert_eq!(old.lacks_for(700, &of(big, 2048), false), (0, 0));
    assert_eq!(old.lacks_for(700, &of(big, 3072), false), (512, 0));
    // From one kind to the other: only what goes back to the kernel counts.
    assert_eq!(old.lacks_for(0, &of(small, 3072), true), (0, gib(1)));
    assert_eq!(old.lacks_for(0, &of(small, 3072), false), (0, gib(3)));
    assert_eq!(of(small, 2048).lacks_for(0, &of(big, 2048), false), (1024, 0));
}
