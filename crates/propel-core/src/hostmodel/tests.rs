use super::*;

const GIB: u64 = 1 << 30;

/// Seeds per chaos shard (64 in all): the run is split into tests so libtest runs it in
/// parallel; as one test it was most of `cargo test`'s wall time.
const SEEDS_PER_SHARD: u64 = 4;

/// The seeds and steps shard `shard` runs: `PROPEL_CHAOS_SEED` (one seed, in shard 0 alone) and
/// `PROPEL_CHAOS_STEPS`, else its 4 of seeds 0..64 × 200 steps.
fn plan(shard: u64) -> (Vec<u64>, usize) {
    let steps = std::env::var("PROPEL_CHAOS_STEPS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(200);
    let seeds = match std::env::var("PROPEL_CHAOS_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
    {
        Some(one) if shard == 0 => vec![one],
        Some(_) => vec![],
        None => (shard * SEEDS_PER_SHARD..(shard + 1) * SEEDS_PER_SHARD).collect(),
    };
    (seeds, steps)
}

/// Whether snapshot `id` has a usable hot tier.
fn hot(m: &Model, id: &str) -> bool {
    Model::hot_ready(&crate::snapshots::load(&m.store, id).unwrap())
}

/// A host for `seed`: mostly tight (a 6 or 8 GiB VM), sometimes roomy; any backing.
fn host_for(seed: u64) -> (Model, Rng) {
    let mut rng = Rng::new(seed);
    let ram = [6 * GIB, 6 * GIB, 8 * GIB, 16 * GIB][rng.below(4) as usize];
    let os = (300 + rng.below(600)) * MIB;
    let baseline = if rng.chance(25) { rng.below(64) } else { 0 };
    let backing = match rng.below(100) {
        0..50 => MemoryBacking::Hugetlb2m,
        50..75 => MemoryBacking::Uffd4k,
        _ => MemoryBacking::File4k,
    };
    let mem = if rng.chance(75) { 2 * GIB } else { GIB };
    let room = match rng.chance(60) {
        true => RoomPolicy::Expected,
        false => RoomPolicy::Full,
    };
    let holes = rng.below(mem * 2 / 3);
    // Half of those in 2 MiB pages have small ones to go to, some of them beside an administrator's pool.
    let falls_back = backing == MemoryBacking::Hugetlb2m && rng.chance(50);
    let baseline = match falls_back && rng.chance(40) {
        true => rng.below(ram / 2 / PAGE_BYTES),
        false => baseline,
    };
    let mut m = Model::new(ram, os, baseline, backing, mem).counting(room);
    if falls_back {
        m = m.falling_back();
    }
    m.host.holes.set(holes);
    (m, rng)
}

fn chaos_shard(shard: u64) {
    let (seeds, steps) = plan(shard);
    if seeds.is_empty() {
        return;
    }
    let (mut totals, mut ended) = ([0usize; 3], 0);
    for seed in seeds {
        let (mut m, mut rng) = host_for(seed);
        m.log.push(format!(
            "seed {seed}: {} MiB RAM, {} MiB OS, baseline {} pages, {:?}, {} MiB guests, room {}, {} MiB of holes",
            m.host.ram / MIB,
            m.host.os / MIB,
            m.host.baseline,
            (m.backing.mode, m.backing.fallback),
            m.mem / MIB,
            m.room,
            m.host.holes.get() / MIB
        ));
        m.check("start");
        for _ in 0..steps {
            match m.step(&mut rng) {
                Outcome::Done => totals[0] += 1,
                Outcome::Refused(_) => totals[1] += 1,
                Outcome::Skipped => totals[2] += 1,
            }
        }
        ended += m.ended;
        m.teardown();
    }
    // The default run did something: work was done and refused. A chosen seed or step count is
    // a debugging run, which may do neither.
    if std::env::var_os("PROPEL_CHAOS_SEED").is_none() && std::env::var_os("PROPEL_CHAOS_STEPS").is_none() {
        assert!(
            totals[0] > 0 && totals[1] > 0,
            "nothing done or nothing refused: {totals:?}"
        );
    }
    crate::logln!(
        "chaos shard {shard}: {} done, {} refused, {} skipped, {ended} servers ended by the kernel",
        totals[0],
        totals[1],
        totals[2]
    );
}

/// One test per name, numbered from `$n`: `chaos_keeps_every_capacity_invariant::s00` and on.
macro_rules! chaos_shards {
    ($n:expr;) => {};
    ($n:expr; $name:ident $($rest:ident)*) => {
        #[test]
        fn $name() {
            super::chaos_shard($n);
        }
        chaos_shards!($n + 1; $($rest)*);
    };
}

mod chaos_keeps_every_capacity_invariant {
    chaos_shards!(0; s00 s01 s02 s03 s04 s05 s06 s07 s08 s09 s10 s11 s12 s13 s14 s15);
}

/// A 6 GiB VM after three builds of a 2 GiB
/// server: the hot tiers of the older two are evicted as each build needs room, and one instance
/// still starts with its hugepages — Propel's own cache never refuses it.
#[test]
fn lone_instance_fits_6g_with_3_snapshots() {
    let mut m = Model::new(6 * GIB, 410 * MIB, 0, MemoryBacking::Hugetlb2m, 2 * GIB);
    assert!(m.host.available() >= 5600 * MIB);
    let ids: Vec<String> = (0..3).map(|_| m.build(true).unwrap()).collect();
    m.check("three builds");
    let hot: Vec<bool> = ids.iter().map(|id| hot(&m, id)).collect();
    assert_eq!(hot, [false, false, true], "the older hot tiers made room");
    m.spawn(&ids[2]).unwrap();
    m.check("the spawn");
    assert_eq!(m.instances(), 1);
    // A second one doesn't fit, and says what it and the first take, in MiB.
    let e = m.spawn(&ids[2]).unwrap_err();
    assert_eq!(e.code(), ErrorCode::CapacityExhausted);
    assert!(
        e.to_string().contains("memory (2048 MiB for this server + "),
        "{e}"
    );
    assert_eq!(m.instances(), 1);
    // An older snapshot re-warms from disk only by evicting the idle one — never the live one:
    // there's no room, so it is refused and the live tier stays.
    let e = m.spawn(&ids[0]).unwrap_err();
    assert_eq!(e.code(), ErrorCode::CapacityExhausted, "{e}");
    m.check("refused re-warm");
    m.teardown();
}

#[test]
fn the_simulated_kernel_grants_what_ram_and_fragmentation_allow() {
    let m = Model::new(4 * GIB, 0, 10, MemoryBacking::Hugetlb2m, GIB);
    let h = &m.host;
    assert_eq!(
        (h.pool(), h.free_pages(), h.available()),
        (10, 10, 4 * GIB - 20 * MIB)
    );
    h.frag.set(5);
    h.set_total(100).unwrap();
    assert_eq!(h.pool(), 15, "fragmentation caps a grow");
    h.frag.set(u64::MAX);
    h.set_total(10_000).unwrap();
    assert_eq!(h.pool(), 2048, "RAM caps it");
    assert_eq!(h.available(), 0);
    // A hot file holds pages; a shrink frees only free ones.
    std::fs::write(m.store.hugetlb_hot("x"), vec![0; 3 * 2 * MIB as usize]).unwrap();
    assert_eq!(h.hot_pages(), 3);
    h.set_total(0).unwrap();
    assert_eq!(h.pool(), 3);
    assert_eq!(
        (h.total().unwrap(), h.usable().unwrap(), h.mem_available()),
        (3, 0, Some(4 * GIB - 6 * MIB))
    );
    std::fs::write(m.store.shm_hot("y"), vec![0; MIB as usize]).unwrap();
    assert_eq!(h.tmpfs_hot_bytes(), MIB);
    assert!(!h.fixed());
}

#[test]
fn the_rng_is_seeded_and_spread() {
    let a: Vec<u64> = {
        let mut r = Rng::new(7);
        (0..4).map(|_| r.next_u64()).collect()
    };
    let b: Vec<u64> = {
        let mut r = Rng::new(7);
        (0..4).map(|_| r.next_u64()).collect()
    };
    assert_eq!(a, b);
    let mut r = Rng::new(1);
    let mut seen = [false; 10];
    for _ in 0..1000 {
        seen[r.below(10) as usize] = true;
    }
    assert!(seen.iter().all(|&s| s));
    assert!((0..1000).filter(|_| r.chance(30)).count().abs_diff(300) < 80);
}

#[test]
fn a_refused_build_or_hibernate_holds_nothing() {
    // 2 GiB of RAM: even with its memory staged on disk, a 2 GiB build needs its VM's and the
    // headroom. With 3 GiB that fits, where servers map the hot tier: the one the UFFD handler reads is
    // the copy in RAM itself.
    let refused = |m: &mut Model, need: &str| {
        let e = m.build(true).unwrap_err().to_string();
        assert!(
            e.starts_with("capacity exhausted: build RAM") && e.contains(need),
            "{e}"
        );
        m.check("refused build");
    };
    refused(
        &mut Model::new(2 * GIB, 0, 0, MemoryBacking::Hugetlb2m, 2 * GIB),
        "2576",
    );
    refused(
        &mut Model::new(3 * GIB, 0, 0, MemoryBacking::Uffd4k, 2 * GIB),
        "4624",
    );
    for backing in [MemoryBacking::Hugetlb2m, MemoryBacking::File4k] {
        let mut m = Model::new(3 * GIB, 0, 0, backing, 2 * GIB);
        m.build(true).unwrap();
        m.teardown();
    }
    let mut m = Model::new(16 * GIB, 0, 0, MemoryBacking::Uffd4k, 2 * GIB);
    let id = m.build(true).unwrap();
    m.spawn(&id).unwrap();
    m.hibernate(0).unwrap();
    assert_eq!(m.instances(), 0);
    m.check("hibernated");
    m.teardown();
}

/// After a reboot, `serve`'s pre-warm re-warms the newest disk-backed snapshot when its hot tier
/// and one instance fit; on a host where they don't, it does nothing (never evicts, never fails),
/// and a spawn still works as before.
#[test]
fn a_prewarm_after_a_reboot_takes_only_free_room() {
    let mut m = Model::new(16 * GIB, 410 * MIB, 0, MemoryBacking::Hugetlb2m, 2 * GIB);
    let old = m.build(true).unwrap();
    let new = m.build(true).unwrap();
    m.reboot();
    assert!(m.prewarm());
    m.check("pre-warmed");
    assert!(hot(&m, &new) && !hot(&m, &old), "the newest one is warmed");
    m.spawn(&new).unwrap();
    m.teardown();

    // 6 GiB, a live instance of one snapshot: the other's re-warm would need an eviction.
    let mut m = Model::new(6 * GIB, 410 * MIB, 0, MemoryBacking::Hugetlb2m, 2 * GIB);
    let a = m.build(true).unwrap();
    m.reboot();
    let b = m.build(true).unwrap();
    m.spawn(&b).unwrap();
    assert!(!m.prewarm(), "no room without evicting");
    assert!(hot(&m, &b) && !hot(&m, &a));
    m.check("no pre-warm");
    m.teardown();
}

/// Two spawns of two hot snapshots queued together on a 6 GiB VM with room for one instance:
/// the head is admitted at once, evicting the tier of the request queued behind it (which holds
/// nothing); the second waits, and is admitted, its tier re-warmed, once the first is killed.
#[test]
fn two_queued_spawns_never_wait_on_each_other() {
    for backing in [
        MemoryBacking::Hugetlb2m,
        MemoryBacking::Uffd4k,
        MemoryBacking::File4k,
    ] {
        let mut m = Model::new(6 * GIB, 410 * MIB, 0, backing, 2 * GIB);
        let a = m.build(true).unwrap();
        let b = m.build(true).unwrap();
        // The second build evicted the first's tier; both are cached again (as after two
        // earlier runs on a roomier moment), which fits beside no instance.
        assert!(!hot(&m, &a));
        m.admit_hot(&[], &m.hot_kind()).unwrap();
        m.rewarm(&mut crate::snapshots::load(&m.store, &a).unwrap(), m.hot_kind());
        m.check("both tiers hot");
        m.enqueue(&a).unwrap();
        m.enqueue(&b).unwrap();
        assert!(
            hot(&m, &a) && hot(&m, &b),
            "{backing:?}: both planned, both tiers hot"
        );
        assert_eq!(m.queued(), 2);
        m.admit_head().unwrap();
        m.check("the head admitted");
        assert_eq!((m.instances(), m.queued()), (1, 1));
        assert!(!hot(&m, &b), "{backing:?}: the queued request's tier made room");
        let e = m.admit_head().unwrap_err();
        assert_eq!(e.code(), ErrorCode::CapacityExhausted, "{e}");
        assert_eq!(m.queued(), 1, "the refused head stays the head");
        m.kill(0);
        m.admit_head().unwrap();
        m.check("the second admitted");
        assert!(
            hot(&m, &b) && m.queued() == 0,
            "{backing:?}: re-warmed once admitted"
        );
        m.teardown();
    }
}

/// Builds queue too (`wait_capacity_ms`), holding nothing: three of a 2 GiB server started
/// together on a 6 GiB VM each get their turns (bake VM, snapshot VM), the older hot tiers making
/// room; a build queued
/// behind a spawn of a cached snapshot is admitted after it, and once that instance is killed a
/// build blocked at the head goes on, evicting the queued spawn's idle tier if it must.
#[test]
fn queued_builds_take_their_turn_with_spawns() {
    for backing in [
        MemoryBacking::Hugetlb2m,
        MemoryBacking::Uffd4k,
        MemoryBacking::File4k,
    ] {
        let mut m = Model::new(6 * GIB, 410 * MIB, 0, backing, 2 * GIB);
        for _ in 0..3 {
            m.enqueue_build(true, true);
        }
        // Three bakes, then (each queued anew at the back) three snapshot VMs.
        for i in 0..6 {
            m.admit_head().unwrap();
            m.check(&format!("build admission {i}"));
        }
        assert_eq!((m.queued(), m.snapshots().len()), (0, 3), "{backing:?}");
        let newest = m.snapshots().into_iter().max_by_key(|s| s.created_at).unwrap().id;
        m.enqueue(&newest).unwrap();
        m.enqueue_build(true, false);
        m.enqueue(&newest).unwrap();
        m.admit_head().unwrap();
        assert_eq!((m.instances(), m.queued()), (1, 2));
        // Beside a live 2 GiB instance, a build's two VMs don't fit: it stays the head.
        let e = m.admit_head().unwrap_err();
        assert_eq!(e.code(), ErrorCode::CapacityExhausted, "{e}");
        assert!(
            e.to_string().starts_with("capacity exhausted: build RAM ("),
            "{e}"
        );
        assert_eq!(m.queued(), 2);
        m.kill(0);
        m.admit_head().unwrap();
        m.check("the queued build");
        assert_eq!((m.snapshots().len(), m.queued()), (4, 1), "{backing:?}");
        m.admit_head().unwrap();
        m.check("the spawn behind it");
        assert_eq!((m.instances(), m.queued()), (1, 0));
        m.teardown();
    }
}

/// The 6 GiB gate (`MemAvailable` 5734 MiB at rest): a 2 GiB server that has
/// faulted in 1 GiB is checkpointed with neither a second hot tier nor a RAM copy — the parent's
/// hot file becomes the new snapshot's and the dump is staged on disk — without growing the
/// pool; the instance carries on from it, and the parent is left to re-warm from its disk tier.
#[test]
fn a_2_gib_checkpoint_fits_a_6_gib_host() {
    use propel_proto::api::{CheckpointHot, DumpStaging};
    let mut m = Model::new(6 * GIB, 410 * MIB, 0, MemoryBacking::Hugetlb2m, 2 * GIB);
    assert_eq!(m.host.available(), 5734 * MIB);
    let parent = m.build(true).unwrap();
    m.spawn(&parent).unwrap();
    m.fault_holder(0, 512);
    m.check("a 2 GiB instance, 1 GiB faulted");
    let parent_file = m.store.hugetlb_hot(&parent);
    let grown = m.host.grown.get();
    let plan = m.checkpoint_racing(0, 0, Race::default()).unwrap();
    assert_eq!(
        (plan.hot, plan.staging),
        (CheckpointHot::Parent, DumpStaging::Disk),
        "neither a fresh hot tier nor a RAM copy fits beside the instance"
    );
    assert!(
        m.host.grown.get() <= grown,
        "the pool grew for a handed-over hot tier"
    );
    // One instance, of the new snapshot, mapping what was the parent's file.
    assert_eq!(m.instances(), 1);
    let child = m.holders[0].snapshot().unwrap().to_owned();
    assert_ne!(child, parent);
    assert_eq!(
        m.holders[0].maps.as_deref(),
        Some(m.store.hugetlb_hot(&child).as_path())
    );
    assert!(!parent_file.exists());
    let p = crate::snapshots::load(&m.store, &parent).unwrap();
    assert!(p.artifacts.mem.tiers.hot.is_none() && crate::snapshots::disk_ready(&p));
    assert!(hot(&m, &child));
    // Its fresh promise fits where the old one's was: faulting it all in is safe.
    m.fault_holder(0, 1024);
    m.check("the successor faulted everything");
    // With the disk full too, nothing fits; what was admitted on the way is let go.
    let before = m.state();
    m.host.disk_full.set(true);
    let e = m.checkpoint(0, 0).unwrap_err();
    m.host.disk_full.set(false);
    assert!(e.to_string().contains(crate::snapshots::hot::DUMP_SPACE), "{e}");
    assert_eq!(m.state(), before);
    assert!(hot(&m, &child));
    // A second checkpoint, of the successor, hands over again.
    let plan = m
        .checkpoint(0, 0)
        .map(|()| m.holders[0].snapshot().unwrap().to_owned());
    assert_ne!(plan.unwrap(), child);
    m.teardown();
}

/// The 6 GiB gate of a build: a 2 GiB one fits beside a 2 GiB hot tier that can't go (memory-only
/// here), its memory staged on disk; both are hot after it.
#[test]
fn a_2_gib_build_fits_beside_a_hot_tier_on_a_6_gib_mac() {
    let mut m = Model::new(6 * GIB, 410 * MIB, 0, MemoryBacking::Hugetlb2m, 2 * GIB);
    let kept = m.build(false).unwrap();
    // The disk full, it takes a second copy in RAM, which doesn't fit.
    m.host.disk_full.set(true);
    let e = m.build(true).unwrap_err().to_string();
    assert!(e.contains("4624"), "{e}");
    assert!(e.contains("nor can the memory be staged on disk"), "{e}");
    m.host.disk_full.set(false);
    let built = m.build(true).unwrap();
    m.check("the build beside it");
    assert!(hot(&m, &kept) && hot(&m, &built));
    m.teardown();
}

/// Two 1 GiB builds at once on a 6 GiB host, however tight what else is on it makes that, and
/// whatever the second's VM has taken as the first's hot tier is made: a build whose VM was
/// admitted gets its hot tier. (What a VM had taken once counted as still promised too, so
/// the first was refused and thrown away, its boot done.)
#[test]
fn a_build_is_not_refused_its_hot_tier_by_another_ones_vm() {
    let mut both = 0;
    for os in (300..1500).step_by(100) {
        for (early, faulted) in [(0, 0), (0, 240 * MIB), (300 * MIB, 700 * MIB), (GIB, GIB)] {
            let mut m = Model::new(6 * GIB, os * MIB, 0, MemoryBacking::Hugetlb2m, GIB);
            // A hot tier that can't go: memory-only here, its disk tier still being written there.
            m.build(false).unwrap();
            m.log.push(format!("{os} MiB OS"));
            both += u32::from(m.builds_at_once(true, early, faulted).unwrap());
            m.teardown();
        }
    }
    assert!(both > 0, "no second build was ever admitted");
}

/// A VM that is ending is counted twice, its RAM not back and its room promised whole: another
/// build's hot tier may be refused just then, so a finished build asks again for a moment even
/// when it may not wait ([`crate::daemon::gate`]).
#[test]
fn a_build_is_refused_its_hot_tier_at_most_while_another_ones_vm_ends() {
    let mut refused = 0;
    for os in (300..1500).step_by(100) {
        let mut m = Model::new(6 * GIB, os * MIB, 0, MemoryBacking::Hugetlb2m, GIB);
        m.build(false).unwrap();
        refused += u32::from(m.builds_ending_at_once(true).unwrap() == Some(true));
        m.teardown();
    }
    assert!(refused > 0, "never counted twice");
}

/// A hibernate needs no RAM of its own: what is staged on disk is only written out.
#[test]
fn a_hibernate_fits_wherever_its_instance_runs() {
    let mut m = Model::new(6 * GIB, 410 * MIB, 0, MemoryBacking::Uffd4k, 2 * GIB);
    let s = m.build(true).unwrap();
    m.spawn(&s).unwrap();
    m.fault_holder(0, 2 * GIB);
    let hog = m.host.available() - 300 * MIB;
    m.host.anon.set(m.host.anon.get() + hog);
    m.hibernate(0).unwrap();
    assert_eq!(m.instances(), 0);
    m.host.anon.set(m.host.anon.get() - hog);
    m.teardown();
}

/// Where there is room (1 GiB guests on the same host), the fast path stays: a fresh hot tier and the
/// copy in RAM, the parent's hot tier kept.
#[test]
fn a_1_gib_checkpoint_keeps_the_fast_path() {
    let mut m = Model::new(6 * GIB, 410 * MIB, 0, MemoryBacking::Hugetlb2m, GIB);
    let parent = m.build(true).unwrap();
    m.spawn(&parent).unwrap();
    m.fault_holder(0, 256);
    let plan = m.checkpoint_racing(0, 0, Race::default()).unwrap();
    assert!(plan.is_fast(), "{plan:?}");
    assert!(hot(&m, &parent));
    m.teardown();
}

/// An idle tier is only a cache: it goes before the parent's is handed over, and before a
/// checkpoint is refused.
#[test]
fn a_checkpoint_evicts_idle_tiers_before_it_takes_its_parents() {
    let mut m = Model::new(6 * GIB, 410 * MIB, 0, MemoryBacking::Hugetlb2m, GIB);
    let idle = m.build(true).unwrap();
    let parent = m.build(true).unwrap();
    m.spawn(&parent).unwrap();
    let hog = m.host.available() - 2300 * MIB;
    m.host.anon.set(m.host.anon.get() + hog);
    let plan = m.checkpoint_racing(0, 0, Race::default()).unwrap();
    assert!(!plan.takes_parent(), "{plan:?}");
    assert!(!hot(&m, &idle) && hot(&m, &parent));
    m.host.anon.set(m.host.anon.get() - hog);
    m.teardown();
}

/// A snapshot two live instances restore from is never handed over: the checkpoint of one of
/// them on the tight host is refused, naming why, and leaves everything as it was.
#[test]
fn a_shared_parent_is_never_handed_over() {
    let mut m = Model::new(16 * GIB, 410 * MIB, 0, MemoryBacking::Hugetlb2m, 2 * GIB);
    let parent = m.build(true).unwrap();
    m.spawn(&parent).unwrap();
    m.spawn(&parent).unwrap();
    // Everything else taken: RAM for neither a copy nor a second hot tier.
    let hog = m.host.available() - 2200 * MIB;
    m.host.anon.set(m.host.anon.get() + hog);
    let e = m.checkpoint(0, 0).unwrap_err();
    assert_eq!(e.code(), ErrorCode::CapacityExhausted);
    assert!(
        e.to_string()
            .contains("can't be handed over: in use by 1 other instance"),
        "{e}"
    );
    assert!(hot(&m, &parent));
    m.host.anon.set(m.host.anon.get() - hog);
    m.teardown();
}

/// Refused before the pause, a handed-over tier goes back to its parent; with the parent
/// re-warmed meanwhile by another restore, the checkpoint's copy is removed instead (the
/// instance's mapping keeps its pages until it ends).
#[test]
fn a_refused_checkpoint_gives_the_parents_tier_back() {
    let mut m = Model::new(6 * GIB, 410 * MIB, 0, MemoryBacking::Hugetlb2m, 2 * GIB);
    let parent = m.build(true).unwrap();
    m.spawn(&parent).unwrap();
    let refuse = Race {
        refuse: true,
        ..Race::default()
    };
    let plan = m.checkpoint_racing(0, 0, refuse).unwrap();
    assert!(plan.takes_parent(), "{plan:?}");
    let p = crate::snapshots::load(&m.store, &parent).unwrap();
    assert!(Model::hot_ready(&p), "the tier went back");
    assert_eq!(
        m.holders[0].maps.as_deref(),
        Some(m.store.hugetlb_hot(&parent).as_path())
    );
    assert_eq!(m.snapshots().len(), 1);
    // On a roomier host a restore of the parent re-warms it meanwhile; ours is removed.
    let mut m = Model::new(16 * GIB, 410 * MIB, 0, MemoryBacking::Hugetlb2m, 2 * GIB);
    let parent = m.build(true).unwrap();
    m.spawn(&parent).unwrap();
    let hog = m.host.available() - 1700 * MIB;
    m.host.anon.set(m.host.anon.get() + hog);
    let plan = m
        .checkpoint_racing(
            0,
            0,
            Race {
                frees: hog,
                spawn_parent: true,
                refuse: true,
                ..Race::default()
            },
        )
        .unwrap();
    assert!(plan.takes_parent(), "{plan:?}");
    assert_eq!(m.instances(), 2, "the parent was restored meanwhile");
    assert!(m.holders[0].maps.is_none() && m.holders[0].unlinked == 1024);
    m.check("both instances");
    m.teardown();
}

/// Servers of one 2 GiB snapshot on a host of 16 GiB, until one is refused.
fn full_house(backing: MemoryBacking, room: RoomPolicy) -> Model {
    let mut m = Model::new(16 * GIB, 410 * MIB, 0, backing, 2 * GIB).counting(room);
    m.host.holes.set(930 * MIB);
    let id = m.build(true).unwrap();
    while m.spawn(&id).is_ok() {
        m.check("a spawn");
    }
    m
}

impl Model {
    /// Every server takes `step` more, one after the other, for as long as it lives; `look` after each.
    fn all_take(&mut self, step: u64, look: &mut dyn FnMut(&Model)) {
        for id in self.ids() {
            if let Some(i) = self.ids().iter().position(|now| *now == id) {
                self.fault_holder(i, step);
                look(self);
            }
        }
    }

    fn ids(&self) -> Vec<String> {
        let of = |h: &Holder| h.instance.as_ref().map(|(id, _, _)| id.clone());
        self.holders.iter().filter_map(of).collect()
    }

    fn taken(&self) -> Vec<u64> {
        self.holders.iter().map(|h| h.consumed).collect()
    }
}

/// How many servers of 2 GiB fit, and that each of them can take what it was counted with.
#[test]
fn more_servers_fit_than_whole_ones_and_each_gets_its_room_to_grow() {
    for (backing, room, fit) in [
        (MemoryBacking::File4k, RoomPolicy::Full, 6),
        // With their first two, all holes of their hot file are promised.
        (MemoryBacking::File4k, RoomPolicy::Expected, 26),
        // Each loads 819 MiB as it starts.
        (MemoryBacking::Uffd4k, RoomPolicy::Expected, 10),
        // In 2 MiB pages they count whole either way.
        (MemoryBacking::Hugetlb2m, RoomPolicy::Full, 6),
        (MemoryBacking::Hugetlb2m, RoomPolicy::Expected, 6),
    ] {
        let mut m = full_house(backing, room);
        assert_eq!(m.instances(), fit, "{backing} {room}");
        let counted = m.reservation().need();
        let all = match room {
            RoomPolicy::Full => 2 * GIB,
            RoomPolicy::Expected => counted.0 * PAGE_BYTES + counted.1,
        };
        // Beside its own memory each uses what is empty in the hot file, and none where another one did.
        for i in 0..fit {
            m.fill_holes(i, room::to_grow(2 * GIB));
            m.check("a server fills holes");
        }
        for _ in 0..all / (32 * MIB) {
            m.all_take(32 * MIB, &mut |m| m.check("all grow"));
        }
        assert_eq!((m.instances(), m.ended), (fit, 0), "{backing} {room}");
        assert_eq!(m.beyond.get(), 0, "nobody took more than they were counted with");
        m.teardown();
    }
}

/// All servers grow at once, up to their limit. Counted whole, that is what they were promised. Counted as
/// expected, the machine runs out: the daemon has said so before the kernel ends one, starts nothing
/// more, and whoever is left has all of its memory in the end.
#[test]
fn when_all_servers_grow_to_their_limit_at_once_the_warning_comes_first() {
    let mut m = full_house(MemoryBacking::File4k, RoomPolicy::Full);
    while m.taken().iter().any(|&t| t < 2 * GIB) {
        m.all_take(16 * MIB, &mut |m| m.check("all grow"));
    }
    assert_eq!((m.instances(), m.ended), (6, 0));
    m.teardown();

    let mut m = full_house(MemoryBacking::File4k, RoomPolicy::Expected);
    let started = m.instances();
    let snapshot = m.snapshots()[0].id.clone();
    let mut watch = room::Watch::default();
    let mut told_at = None;
    while m.taken().iter().any(|&t| t < 2 * GIB) {
        m.all_take(16 * MIB, &mut |m| {
            m.check("all grow");
            if watch.look(m.host.available()) == Some(room::Turn::Short) {
                told_at = told_at.or(Some(m.ended));
            }
        });
        if m.host.available() < room::OVER_FROM {
            let e = m.spawn(&snapshot).unwrap_err();
            assert_eq!(e.code(), ErrorCode::CapacityExhausted, "{e}");
        }
    }
    assert_eq!(told_at, Some(0), "said before anyone was ended");
    assert_eq!(m.instances() + m.ended, started, "no one else is gone");
    // As many as there is memory for: nobody was ended for nothing.
    let whole = (m.host.ram - m.host.os - (2048 - 930) * MIB) / (2 * GIB);
    assert_eq!(m.instances() as u64, whole);
    m.teardown();
}

/// A reset on a machine that is out of memory: the server starts over, in less than it had.
#[test]
fn a_reset_is_never_refused_however_short_the_memory() {
    let mut m = full_house(MemoryBacking::File4k, RoomPolicy::Expected);
    let n = m.instances();
    // Each has taken all of its memory by the end of this at the latest.
    for i in (0..n).cycle().take(128 * n) {
        if m.host.available() > 100 * MIB {
            m.fault_holder(i, 16 * MIB);
        }
    }
    assert!(m.host.available() <= 100 * MIB, "{n} servers don't fill the host");
    let snapshot = m.snapshots()[0].id.clone();
    assert!(m.spawn(&snapshot).is_err());
    m.reset(0, Some(true)).unwrap();
    m.check("a reset");
    assert_eq!((m.instances(), m.ended), (n, 0));
    m.teardown();
}

/// A reset into another snapshot: with no more memory than the old server it is let in however short that is. What
/// more it needs has to be there before the old one ends.
#[test]
fn a_reset_into_another_snapshot_needs_room_for_what_it_has_more() {
    for backing in [MemoryBacking::File4k, MemoryBacking::Hugetlb2m] {
        let mut m = Model::new(16 * GIB, 410 * MIB, 0, backing, 2 * GIB);
        let (a, b) = (m.build(true).unwrap(), m.build(true).unwrap());
        m.spawn(&a).unwrap();
        let others = m.host.available() - m.live().1 - room::OVER_FROM;
        beside(&mut m, others);
        let its = |m: &Model| -> Vec<String> {
            let ids = m.holders.iter().filter_map(Holder::snapshot);
            ids.map(str::to_owned).collect()
        };
        let i = m.holders.iter().position(Holder::is_instance).unwrap();
        let e = m.reset_into(i, &b, 512 * MIB).unwrap_err();
        assert_eq!(e.code(), ErrorCode::CapacityExhausted, "{backing:?}: {e}");
        assert_eq!(its(&m), [a.as_str()], "{backing:?}: the old one goes on");
        m.check("a refused reset");
        m.reset_into(i, &b, 0).unwrap();
        assert_eq!(its(&m), [b.as_str()], "{backing:?}");
        m.check("a reset into another snapshot");
    }
}

/// What a server filled of its hot file stays filled when that server starts over, and nobody checks whether its
/// successor could fill as much again. It is counted like the old one, though: whoever is let in next has to fit
/// beside all that it may fill.
#[test]
fn a_reset_goes_on_with_what_the_server_was_counted_with_of_its_hot_file() {
    let mut m = Model::new(8 * GIB, 0, 0, MemoryBacking::File4k, 2 * GIB).counting(RoomPolicy::Expected);
    m.host.holes.set(1200 * MIB);
    let id = m.build(true).unwrap();
    m.spawn(&id).unwrap();
    let promised = m.live().1;
    assert_eq!(promised, 1024 * MIB, "to grow, and of the file");
    let others = m.host.available() - promised - room::OVER_FROM;
    beside(&mut m, others);
    m.fill_holes(0, 500 * MIB);
    m.check("a server fills its hot file");
    for _ in 0..3 {
        assert_eq!(m.live().1, promised);
        let i = m.holders.iter().position(Holder::is_instance).unwrap();
        m.reset(i, None).unwrap();
        m.check("a reset");
    }
    assert_eq!(m.live().1, promised);
}

/// The kernel ends a build's VM before a server, however big that is, then the biggest server; never one
/// in 2 MiB pages, whose end gives back nothing that is missing.
#[test]
fn a_build_goes_before_the_biggest_server() {
    let mut m =
        Model::new(16 * GIB, 410 * MIB, 0, MemoryBacking::File4k, 8 * GIB).counting(RoomPolicy::Expected);
    m.host.holes.set(7 * GIB);
    let id = m.build(true).unwrap();
    m.spawn(&id).unwrap();
    m.spawn(&id).unwrap();
    m.fault_holder(0, 100 * MIB);
    m.fault_holder(1, 8 * GIB);
    assert_eq!(m.victim(), Some(1));
    let vm = m.hold(Reservation::Ram {
        bytes: GIB,
        fc_pid: None,
    });
    m.vm_faults(vm, 300 * MIB);
    assert_eq!(m.victim(), Some(2), "the build");
    m.host.anon.set(m.host.anon.get() - 300 * MIB);
    m.end_hold(vm);
    m.holders[1].res = Reservation::Hugepages {
        pages: 4096,
        fc_pid: None,
    };
    assert_eq!(m.victim(), Some(0));
}

/// Free memory in small pieces, with the daemon's own admissions: what can't have 2 MiB pages is counted as what
/// it is on instead, and only as long as that is so. A host without the memory refuses it, as ever.
#[test]
fn servers_go_to_small_pages_only_while_the_pool_cant_grow() {
    use crate::backing::BackingDecision;
    use MemoryBacking::{Hugetlb2m, Uffd4k};
    let d = tempfile::tempdir().unwrap();
    let store = Store::new(&d.path().join("home"), &d.path().join("run"));
    let auto = BackingDecision {
        fallback: Some(Uffd4k),
        ..BackingDecision::only(Hugetlb2m, "")
    };
    let loads = Loads::Bytes(800 * MIB);
    let admit = |h: &Host| {
        auto.first_or(Hugetlb2m, &mut |on| {
            let res = room::of_server(RoomPolicy::Expected, on, 2048, loads);
            crate::instance::admit_on(h, &|| (0, 0), res, 0).map(|()| res)
        })
    };
    let hot = |h: &Host| {
        auto.first_or(Hugetlb2m, &mut |on| {
            crate::snapshots::hot::admit_hot(h, &|| (0, 0), &crate::backing::hot_kind(on), 2 * GIB)
        })
    };
    let host = |available| Host::new(&store, available + GIB, GIB, 0);

    let h = host(8 * GIB);
    h.frag.set(300);
    let got = admit(&h).unwrap();
    assert_eq!(got.on, Uffd4k);
    assert!(
        got.instead
            .unwrap()
            .starts_with("the host could make only 300 of ")
    );
    assert!(matches!(got.it, Reservation::Server { .. }), "{:?}", got.it);
    assert_eq!(hot(&h).unwrap().on, Uffd4k);
    assert_eq!((h.pool(), h.grown()), (0, 0), "nothing is left of the try");
    // The next one that finds the pieces is in 2 MiB pages again.
    h.frag.set(u64::MAX);
    assert_eq!(
        (admit(&h).unwrap().on, hot(&h).unwrap().on),
        (Hugetlb2m, Hugetlb2m)
    );

    // Room for what a server is expected to use, not for all of it: small pages are counted by the first.
    let h = host(2 * GIB);
    let e = admit(&h).unwrap_err();
    assert_eq!(e.code(), ErrorCode::CapacityExhausted);
    assert_eq!(
        crate::hugepool::in_pieces(&e),
        None,
        "short of memory, not in pieces: {e}"
    );
    let small = room::of_server(RoomPolicy::Expected, Uffd4k, 2048, loads);
    crate::instance::admit_on(&h, &|| (0, 0), small, 0).unwrap();
    assert!(hot(&host(GIB)).is_err());
}

/// Free memory in so many pieces of 2 MiB, and no more.
const PIECES: u64 = 300;

/// A 2 GiB server and its snapshot on a host of `ram`, `baseline` pages of it an administrator's pool, where what
/// can't have 2 MiB pages is in small ones. The pool can't grow (by more than [`PIECES`]) once the server is there, or
/// even `before_the_build`.
fn a_server_where_the_pool_cant_grow(ram: u64, baseline: u64, before_the_build: bool) -> Model {
    let mut m = Model::new(ram, 410 * MIB, baseline, MemoryBacking::Hugetlb2m, 2 * GIB)
        .counting(RoomPolicy::Expected)
        .falling_back();
    if before_the_build {
        m.host.frag.set(PIECES);
    }
    // Only in RAM: its hot tier can't be evicted for anybody.
    let id = m.build(false).unwrap();
    m.spawn(&id).unwrap();
    m.host.frag.set(PIECES);
    m.check("a server");
    m
}

/// The first start after a build in small pages, on a host without the memory to copy its hot tier once more: it
/// was refused for that, on every try, though a server fits beside the tier as it is.
#[test]
fn a_server_starts_beside_its_small_hot_tier_where_that_cant_be_copied() {
    let mut m = a_server_where_the_pool_cant_grow(8 * GIB, 0, true);
    m.host.frag.set(u64::MAX);
    m.kill(0);
    let id = m.snapshots()[0].id.clone();
    let other = m.commit_snapshot(true, HotKind::Tmpfs);
    assert!(m.host.available() < 4 * GIB);
    m.spawn(&id).unwrap();
    m.check("a spawn");
    assert_eq!(
        m.holders[0].on.reason.as_deref(),
        Some(crate::backing::ITS_SNAPSHOT)
    );
    assert!(hot(&m, &other), "nor does another one's go for that");
}

/// Two starts of a snapshot at once, whose hot tier isn't there: the second one waits until the first has made it, in
/// small pages, and was refused for the room to make it in 2 MiB pages, as it still took it for missing.
#[test]
fn the_second_of_two_starts_has_the_hot_tier_that_the_first_made() {
    for mib in [5000, 5750, 6500] {
        let mut m = Model::new(16 * GIB, 0, 0, MemoryBacking::Hugetlb2m, 2 * GIB)
            .counting(RoomPolicy::Expected)
            .falling_back();
        let id = m.commit_snapshot(true, HotKind::Tmpfs);
        crate::snapshots::evict_idle(&m.store, &id, "a test", &m.env()).unwrap();
        m.host.frag.set(PIECES);
        let others = m.host.available() - (mib << 20);
        beside(&mut m, others);
        let read = crate::snapshots::load(&m.store, &id).unwrap();
        assert_eq!(crate::snapshots::hot_there(&read), None);
        m.spawn(&id).unwrap();
        m.host.frag.set(u64::MAX);
        let on = m.plan_of(read).unwrap().unwrap();
        assert_eq!(
            on.reason.as_deref(),
            Some(crate::backing::ITS_SNAPSHOT),
            "{mib} MiB"
        );
    }
}

/// Something else that has `bytes` of the host's memory.
fn beside(m: &mut Model, bytes: u64) {
    let res = Reservation::Ram { bytes, fc_pid: None };
    let hold = m.hold(res);
    m.vm_faults(hold, bytes);
}

/// Its server is told to start over when the pool can grow again, on a host with room for what it had but not for
/// 2 GiB of 2 MiB pages: in those it was refused once the old one was gone.
#[test]
fn a_reset_of_a_server_on_small_pages_is_never_refused() {
    let mut m = a_server_where_the_pool_cant_grow(6 * GIB, 0, true);
    let was = m.holders[0].on.clone();
    assert_eq!(was.backing, MemoryBacking::Uffd4k);
    assert!(was.reason.is_some());
    assert!(m.fault_holder(0, 900 * MIB));
    beside(&mut m, 1800 * MIB);
    m.host.frag.set(u64::MAX);
    assert!(m.let_in("another", MemoryBacking::Hugetlb2m).is_err());
    for build in [None, Some(true)] {
        let i = m.holders.iter().position(Holder::is_instance).unwrap();
        m.reset(i, build).unwrap();
        m.check("a reset");
        let now = m.holders.iter().find(|h| h.is_instance()).unwrap();
        assert_eq!(now.on, was, "and it still says why");
    }
    assert_eq!(m.instances(), 1);
}

/// Its checkpoint's hot tier is in 2 MiB pages by then. The successor reads from it, on what its predecessor had.
#[test]
fn a_checkpoints_successor_stays_on_small_pages_if_the_server_was() {
    let mut m = a_server_where_the_pool_cant_grow(8 * GIB, 0, true);
    let was = m.holders[0].on.clone();
    assert!(m.fault_holder(0, 900 * MIB));
    beside(&mut m, 1700 * MIB);
    m.host.frag.set(u64::MAX);
    m.checkpoint(0, 0).unwrap();
    m.check("a checkpoint");
    let now = m.holders.iter().find(|h| h.is_instance()).unwrap();
    assert_eq!(now.on, was);
    let new = now.snapshot().unwrap().to_owned();
    let hot = crate::snapshots::load(&m.store, &new)
        .unwrap()
        .artifacts
        .mem
        .tiers
        .hot;
    assert_eq!(hot.unwrap().kind, HotKind::Hugetlbfs);
    assert!(m.let_in("another", MemoryBacking::Hugetlb2m).is_err());
}

/// The other way round: a server in 2 MiB pages, whose checkpoint's hot tier finds none. The successor maps small
/// pages, so its predecessor's have to be the kernel's again before it starts: they are its room.
#[test]
fn a_successor_on_small_pages_has_what_its_predecessor_had_of_the_pool() {
    let mut m = a_server_where_the_pool_cant_grow(8 * GIB, 0, false);
    assert_eq!(m.holders[0].on.backing, MemoryBacking::Hugetlb2m);
    beside(&mut m, 1000 * MIB);
    let left = m.on(MemoryBacking::Uffd4k).need().1;
    m.checkpoint(0, 0).unwrap();
    m.check("a checkpoint");
    let now = m.holders.iter().find(|h| h.is_instance()).unwrap();
    assert_eq!(now.on.backing, MemoryBacking::Uffd4k);
    assert_eq!(now.on.reason.as_deref(), Some(crate::backing::ITS_SNAPSHOT));
    assert_eq!(
        (m.host.free_pages(), m.host.hot_pages()),
        (0, 1024),
        "the parent's alone"
    );
    assert!(m.host.available() >= left && m.host.available() < left + 2 * GIB);
}

/// Another start waits for 2 MiB pages meanwhile, and is woken as the old VM is gone. It took those that one left, as
/// free ones, which nobody checks the memory for, and the successor was let in on the same memory.
#[test]
fn a_waiting_start_doesnt_get_the_pages_that_a_successor_on_small_ones_needs_as_ram() {
    let mut m = a_server_where_the_pool_cant_grow(8 * GIB, 0, false);
    beside(&mut m, 1000 * MIB);
    let race = Race {
        waits: true,
        ..Race::default()
    };
    m.checkpoint_racing(0, 0, race).unwrap();
    m.check("a checkpoint");
    let on: Vec<_> = m
        .holders
        .iter()
        .filter(|h| h.is_instance())
        .map(|h| h.on.backing)
        .collect();
    assert_eq!(on, [MemoryBacking::Uffd4k], "the successor alone");
}

/// An administrator's pages stay in the pool: such a successor needs room beside them. Without it the checkpoint
/// is refused with the server still there, not once that is gone.
#[test]
fn a_successor_on_small_pages_has_nothing_of_an_administrators_pool() {
    let mut m = a_server_where_the_pool_cant_grow(9 * GIB, 2048, false);
    let was = m.holders[0].on.clone();
    assert_eq!((was.backing, m.host.grown.get()), (MemoryBacking::Hugetlb2m, 0));
    let id = m.ids();
    let other = 1000 * MIB;
    beside(&mut m, other);
    let before = m.state();
    let e = m.checkpoint(0, 0).unwrap_err();
    m.check_refusal("a checkpoint", &e, &before);
    m.check("a refused checkpoint");
    assert_eq!((m.ids(), &m.holders[0].on), (id, &was));

    let hold = m.holders.iter().position(|h| h.hold.is_some()).unwrap();
    m.end(hold);
    m.host.anon.set(m.host.anon.get() - other);
    m.checkpoint(0, 0).unwrap();
    m.check("a checkpoint");
    let now = m.holders.iter().find(|h| h.is_instance()).unwrap();
    assert_eq!(now.on.backing, MemoryBacking::Uffd4k);
    assert_eq!((m.host.pool(), m.host.free_pages()), (2048, 1024));
}

/// Nor does it count on pages of Propel's own that are free in such a pool: the admission hands them back for what it
/// needs itself, and those that the old server leaves are the administrator's then.
#[test]
fn a_successor_doesnt_count_on_free_pages_beside_an_administrators() {
    for room in [RoomPolicy::Full, RoomPolicy::Expected] {
        let mut m = a_server_where_the_pool_cant_grow(20 * GIB, 2048, false).counting(room);
        let was = m.holders[0].on.clone();
        let snapshot = m.snapshots()[0].id.clone();
        m.host.frag.set(u64::MAX);
        m.spawn(&snapshot).unwrap();
        m.kill(1);
        m.host.frag.set(PIECES);
        let free = (m.host.grown.get(), m.host.free_pages());
        assert!(free.0 >= 1024 && free.1 >= 1024, "{free:?}");
        // Room for the hot tier, its copy and a fork once those are the kernel's again, but not for the successor.
        let other = m.host.available() - 2750 * MIB;
        beside(&mut m, other);
        let (ids, before) = (m.ids(), m.state());
        let e = m.checkpoint(0, 1).unwrap_err();
        m.check_refusal("a checkpoint", &e, &before);
        m.check("a refused checkpoint");
        assert_eq!((m.ids(), &m.holders[0].on), (ids, &was));

        // With that it is there, and so are both.
        let hold = m.holders.iter().position(|h| h.hold.is_some()).unwrap();
        m.end(hold);
        m.host.anon.set(m.host.anon.get() - other);
        m.checkpoint(0, 1).unwrap();
        m.check("a checkpoint");
        assert_eq!(m.instances(), 2);
        assert!(m.holders.iter().all(|h| h.on.backing == MemoryBacking::Uffd4k));
    }
}

/// Two servers in turn, each with its snapshot in small pages: whoever starts asks for 2 MiB pages first, and the
/// other one's hot tier, which makes none, stays for its next start.
#[test]
fn servers_in_turn_leave_each_others_small_hot_tiers_alone() {
    let mut m = a_server_where_the_pool_cant_grow(16 * GIB, 0, true);
    m.kill(0);
    let ids = [m.build(true).unwrap(), m.build(true).unwrap()];
    for id in ids.iter().cycle().take(6) {
        m.spawn(id).unwrap();
        m.check("a spawn");
        assert_eq!(m.holders[0].on.backing, MemoryBacking::Uffd4k);
        assert!(ids.iter().all(|id| hot(&m, id)));
        m.kill(0);
    }
    // With pages to be had it is copied to them, by itself.
    m.host.frag.set(u64::MAX);
    m.spawn(&ids[0]).unwrap();
    assert_eq!(m.holders[0].on.backing, MemoryBacking::Hugetlb2m);
    assert_eq!(m.holders[0].on.reason, None);
}
