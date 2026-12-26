use super::*;
use crate::probe::tests::{arm, aws_intel, azure_amd, bare_metal};
use crate::probe::{EnvClass, classify};
use EnvClass::*;

const ENVS: [EnvClass; 6] = [
    BareMetal,
    HypervNested,
    KvmNested,
    OtherNested,
    AppleVzNested,
    ArmNested,
];

/// The hugetlb states a host can be in.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Pool {
    Unavailable,
    Unmeasured,
    TrialFailed,
    Short,
    Enough,
}

const POOLS: [Pool; 5] = [
    Pool::Unavailable,
    Pool::Unmeasured,
    Pool::TrialFailed,
    Pool::Short,
    Pool::Enough,
];

fn input(env: EnvClass, tlb: bool, pool: Pool, uffd: bool) -> BackingInput {
    input_with(
        env,
        tlb,
        pool,
        if uffd {
            UffdUse::Usable
        } else {
            UffdUse::Unavailable
        },
    )
}

fn input_with(env: EnvClass, tlb: bool, pool: Pool, uffd: UffdUse) -> BackingInput {
    BackingInput {
        env,
        hyperv_remote_tlb_flush: tlb,
        tmpfs_huge: false,
        collapses: true,
        static_pool: false,
        hugetlb_available: pool != Pool::Unavailable,
        pool: match pool {
            Pool::Short => PoolMeasure::Free(100),
            Pool::Enough => PoolMeasure::Free(5248),
            Pool::TrialFailed => PoolMeasure::Failed("EINVAL".into()),
            _ => PoolMeasure::Unmeasured,
        },
        need_pages: min_pool_pages(),
        hot_pages: 0,
        uffd,
        guest_pages: GuestPages::Any,
    }
}

#[test]
fn pool_arithmetic() {
    assert_eq!(pages_for(2048), 1024);
    assert_eq!(pages_for(2049), 1025);
    assert_eq!(pages_for(1), 1);
    assert_eq!(min_pool_pages(), 2 * 1024);
    assert_eq!(trial_pool_pages(), 2 * 1024 + 64);
    assert_eq!(instance_pool_pages(), 1024);
    // Hot pages count towards the need, but the trial always looks for one instance's room.
    assert_eq!(trial_pages(2112, 0, 1088), 2112);
    assert_eq!(trial_pages(2112, 1024, 1088), 1088);
    assert_eq!(trial_pages(2112, 4096, 1088), 1088);
    assert_eq!(trial_pages(2112, 100, 1088), 2012);
    assert_eq!(trial_pages(100, 0, 1088), 100, "the floor never exceeds the need");
}

/// An upgrade in a 6 GiB Linux VM on an Apple M3: a 2 GiB hot snapshot (1024 pages) sat in
/// `/run/propel/hugetlbfs` and the trial could free only 1111 more. Before, the daemon refused
/// to start (exit 8, five times, then `start-limit-hit`); the hot pages are Propel's own.
#[test]
fn a_restart_with_a_hot_snapshot_counts_its_pages() {
    let f = |free, hot| {
        let mut f = crate::probe::tests::arm(Some("apple"), None, None);
        f.hugetlb.trial = Some(crate::probe::HugepageTrial {
            baseline: 1024,
            surplus: 0,
            free_before: 0,
            requested: 1024 + 1088,
            granted: 1024 + free,
            free_after: free,
            restored: true,
            reclaimed: false,
        });
        f.hugetlb.propel_hot_pages = hot;
        f
    };
    let m3 = f(1111, Some(1024));
    let i = BackingInput::from_facts(&m3, &classify(&m3));
    assert_eq!((i.env, i.hot_pages), (AppleVzNested, 1024));
    let d = decide(BackingRequest::Auto, &i).unwrap();
    assert_eq!(d.mode, MemoryBacking::Hugetlb2m);
    assert_eq!(
        d.reason,
        "hugetlbfs available; 1111 2 MiB pages free after growing the pool (plus 1024 held by Propel's hot snapshots)"
    );
    // The same host without the credit: the bug.
    let before = f(1111, None);
    let e = decide(
        BackingRequest::Auto,
        &BackingInput::from_facts(&before, &classify(&before)),
    )
    .unwrap_err();
    assert_eq!(e.exit_code(), 8);
    assert!(
        e.to_string()
            .contains("only 1111 2 MiB pages could be freed of the 2048 one snapshot + one instance need"),
        "{e}"
    );
    // A host truly short even with its hot snapshot still refuses cleanly, naming both counts.
    let short = f(900, Some(1024));
    let i = BackingInput::from_facts(&short, &classify(&short));
    assert_eq!(
        hugetlb_verdict(&i),
        HugetlbVerdict::Short {
            free: 1924,
            reason: "only 900 2 MiB pages could be freed (plus 1024 held by Propel's hot snapshots) of the 2048 one snapshot + one instance need".into()
        }
    );
    let e = decide(BackingRequest::Auto, &i).unwrap_err();
    assert_eq!(e.exit_code(), 8);
    assert!(
        e.to_string().contains("plus 1024 held by Propel's hot snapshots"),
        "{e}"
    );
    match decide(BackingRequest::Hugetlb, &i).unwrap_err() {
        PropelError::CapacityExhausted { need, available, .. } => assert_eq!((need, available), (2048, 1924)),
        other => panic!("{other:?}"),
    }
}

/// Every combination of env × TLB-flush bit × tmpfs in 2 MiB pages × static pool × pool × uffd ×
/// request, against the rules of spec §6.2 stated independently of `decide`'s control flow.
#[test]
fn exhaustive_decision_table() {
    let reqs = [
        BackingRequest::Auto,
        BackingRequest::Hugetlb,
        BackingRequest::Uffd,
        BackingRequest::File4k,
    ];
    let mut rows = 0;
    // The four yes-or-no facts of a host, as bits.
    let hosts = ENVS
        .iter()
        .flat_map(|env| (0..16u8).map(move |bits| (*env, bits)));
    for (env, bits) in hosts {
        let [tlb, tmpfs_huge, static_pool, collapses] = [1, 2, 4, 8].map(|b| bits & b != 0);
        for pool in POOLS {
            for uffd in [false, true] {
                for req in reqs {
                    rows += 1;
                    let i = BackingInput {
                        tmpfs_huge,
                        collapses,
                        static_pool,
                        ..input(env, tlb, pool, uffd)
                    };
                    let got = decide(req, &i);
                    // Another backing is there to fall back to, and the pool can grow in the first place.
                    if let Ok(d) = &got {
                        let has_another = d.mode == MemoryBacking::Hugetlb2m
                            && uffd
                            && !static_pool
                            && env != AppleVzNested;
                        let auto = req == BackingRequest::Auto;
                        assert_eq!(
                            (d.fallback, d.way_out.is_some()),
                            (
                                (has_another && auto).then_some(MemoryBacking::Uffd4k),
                                has_another && !auto
                            ),
                            "{env} static={static_pool} uffd={uffd} {req:?}"
                        );
                    }
                    let hugetlb_ok = matches!(pool, Pool::Unmeasured | Pool::Enough);
                    let ctx = format!(
                        "{env} tlb={tlb} huge={tmpfs_huge},{collapses} static={static_pool} {pool:?} uffd={uffd} {req:?}: {got:?}"
                    );
                    match req {
                        BackingRequest::Auto => {
                            let well = tmpfs_huge && collapses;
                            if env == BareMetal && !tlb && well && !static_pool {
                                let d = got.unwrap();
                                assert_eq!(d.mode, MemoryBacking::File4k, "{ctx}");
                                assert!(d.warnings.is_empty(), "{ctx}");
                            } else if hugetlb_ok {
                                assert_eq!(got.unwrap().mode, MemoryBacking::Hugetlb2m, "{ctx}");
                            } else if env == AppleVzNested || !uffd {
                                assert_eq!(got.unwrap_err().exit_code(), 8, "{ctx}");
                            } else {
                                assert_eq!(got.unwrap().mode, MemoryBacking::Uffd4k, "{ctx}");
                            }
                        }
                        BackingRequest::Hugetlb => match pool {
                            Pool::Unavailable | Pool::TrialFailed => {
                                assert_eq!(got.unwrap_err().exit_code(), 8, "{ctx}")
                            }
                            Pool::Short => assert_eq!(got.unwrap_err().exit_code(), 7, "{ctx}"),
                            _ => assert_eq!(got.unwrap().mode, MemoryBacking::Hugetlb2m, "{ctx}"),
                        },
                        BackingRequest::Uffd => {
                            if env == AppleVzNested || !uffd {
                                assert_eq!(got.unwrap_err().exit_code(), 8, "{ctx}");
                            } else {
                                assert_eq!(got.unwrap().mode, MemoryBacking::Uffd4k, "{ctx}");
                            }
                        }
                        BackingRequest::File4k => {
                            if !matches!(env, BareMetal | KvmNested) || tlb {
                                let e = got.unwrap_err();
                                assert_eq!(e.exit_code(), 8, "{ctx}");
                                assert!(e.to_string().contains("file-4k is refused"), "{ctx}");
                            } else {
                                let d = got.unwrap();
                                assert_eq!(d.mode, MemoryBacking::File4k, "{ctx}");
                                // Only where it does well is there nothing to say.
                                let well = env == BareMetal && tmpfs_huge && collapses;
                                assert_eq!(d.warnings.is_empty(), well, "{ctx}");
                            }
                        }
                    }
                }
            }
        }
    }
    assert_eq!(rows, 6 * 16 * 5 * 2 * 4);
}

/// A machine of its own takes file-4k, whatever its 2 MiB pool would hold: the pool isn't even tried.
#[test]
fn auto_takes_file_4k_on_bare_metal() {
    let f = bare_metal();
    let i = BackingInput::from_facts(&f, &classify(&f));
    assert!(i.tmpfs_huge && i.auto_takes_file_4k());
    let d = decide(BackingRequest::Auto, &i).unwrap();
    assert_eq!((d.mode, d.warnings.len()), (MemoryBacking::File4k, 0));
    assert_eq!(
        d.reason,
        "bare metal, and tmpfs files can be in 2 MiB pages: servers share the snapshot's file and copy 4 KiB at \
         a time"
    );
    for pool in POOLS {
        let i = BackingInput {
            tmpfs_huge: true,
            ..input(BareMetal, false, pool, false)
        };
        assert_eq!(
            decide(BackingRequest::Auto, &i).unwrap().mode,
            MemoryBacking::File4k,
            "{pool:?}"
        );
    }
}

/// Bare metal that keeps big copies says why.
#[test]
fn bare_metal_without_file_4k_says_why() {
    let decided = |shmem: Option<&str>, size, static_pool| {
        let mut f = bare_metal();
        (f.thp_shmem, f.thp_size) = (shmem.map(str::to_owned), size);
        let i = BackingInput::from_facts(&f, &classify(&f)).set_aside(static_pool);
        decide(BackingRequest::Auto, &i).unwrap()
    };
    const ON: &str = "always within_size advise [never] deny force";
    const M2: Option<u64> = Some(2 << 20);
    for (shmem, size, static_pool, why) in [
        (
            Some("always within_size advise never [deny] force"),
            M2,
            false,
            "puts no tmpfs file into",
        ),
        (None, M2, false, "puts no tmpfs file into"),
        // A huge page of 512 MiB (a kernel with 64 KiB pages) is no use.
        (Some(ON), Some(512 << 20), false, "puts no tmpfs file into"),
        (Some(ON), M2, true, "--hugepages static"),
    ] {
        let d = decided(shmem, size, static_pool);
        assert_eq!(
            d.mode,
            MemoryBacking::Hugetlb2m,
            "{shmem:?} {size:?} {static_pool}"
        );
        assert!(d.reason.contains(why), "{}", d.reason);
    }
    // Every other choice of the setting will do: the mount decides. So will a probe that doesn't know the size.
    for choice in ["always", "within_size", "advise", "never", "force"] {
        let d = decided(Some(&format!("[{choice}] deny")), None, false);
        assert_eq!(d.mode, MemoryBacking::File4k, "{choice}");
    }
}

/// A kernel that makes no 2 MiB pages when asked, or that nobody could ask, keeps big copies.
#[test]
fn bare_metal_that_makes_no_huge_pages_keeps_big_copies() {
    for collapse in [Some(false), None] {
        let mut f = bare_metal();
        f.thp_collapse = collapse;
        let i = BackingInput::from_facts(&f, &classify(&f));
        let d = decide(BackingRequest::Auto, &i).unwrap();
        assert_eq!(d.mode, MemoryBacking::Hugetlb2m);
        assert!(
            d.reason.contains("; not file-4k: this kernel makes no"),
            "{}",
            d.reason
        );
        let d = decide(BackingRequest::File4k, &i).unwrap();
        assert_eq!(d.mode, MemoryBacking::File4k, "asked for, it is taken");
        assert!(
            d.warnings[0].contains("since 6.1): servers map"),
            "{:?}",
            d.warnings
        );
    }
}

/// A VM whose CPU says nothing of its hypervisor is a VM all the same.
#[test]
fn a_vm_that_hides_its_hypervisor_keeps_big_copies() {
    for (virt, asked) in [
        ("qemu", Ok("prefer --memory-backing auto on kvm-nested")),
        ("microsoft", Err("refused on hyperv-nested")),
        ("vmware", Err("refused on other-nested")),
    ] {
        let mut f = bare_metal();
        f.detect_virt = Some(virt.into());
        let i = BackingInput::from_facts(&f, &classify(&f));
        assert_eq!(
            decide(BackingRequest::Auto, &i).unwrap().mode,
            MemoryBacking::Hugetlb2m,
            "{virt}"
        );
        match (decide(BackingRequest::File4k, &i), asked) {
            (Ok(d), Ok(why)) => assert!(d.warnings[0].contains(why), "{:?}", d.warnings),
            (Err(e), Err(why)) => assert!(e.to_string().contains(why), "{e}"),
            (got, _) => panic!("{virt}: {got:?}"),
        }
    }
}

/// In a VM `auto` stays with what it took before, whatever the kernel can do.
#[test]
fn auto_never_picks_file_4k_in_a_vm() {
    for env in ENVS.into_iter().filter(|e| *e != BareMetal) {
        for pool in POOLS {
            let i = BackingInput {
                tmpfs_huge: true,
                ..input(env, false, pool, true)
            };
            if let Ok(d) = decide(BackingRequest::Auto, &i) {
                assert_ne!(d.mode, MemoryBacking::File4k);
                assert!(!d.reason.contains("file-4k"), "{}", d.reason);
            }
        }
    }
}

#[test]
fn spec_rows_with_their_messages() {
    // apple-vz + no hugetlb → error (spec §7.1).
    let e = decide(
        BackingRequest::Auto,
        &input(AppleVzNested, false, Pool::Unavailable, true),
    )
    .unwrap_err();
    assert!(
        e.to_string()
            .contains("2 MiB hugepages are required on Apple nested KVM"),
        "{e}"
    );
    assert!(
        e.details().unwrap()["remedy"]
            .as_str()
            .unwrap()
            .contains("give this VM 6 GiB of memory or more")
    );

    // hyperv + file-4k explicit → refused (spec §7.1, IT-12).
    let e = decide(
        BackingRequest::File4k,
        &input(HypervNested, true, Pool::Enough, true),
    )
    .unwrap_err();
    assert_eq!(
        e.to_string(),
        "environment unsupported: --memory-backing file-4k is refused on hyperv-nested: 4 KiB \
         copy-on-write memory turns into remote TLB flushes there (10–44 s stalls); use \
         --memory-backing auto"
    );
    // The enlightenment bit alone refuses it, whatever the env says.
    let e = decide(
        BackingRequest::File4k,
        &input(KvmNested, true, Pool::Enough, true),
    )
    .unwrap_err();
    assert!(
        e.to_string()
            .contains("a host advertising Hyper-V remote TLB flush"),
        "{e}"
    );
    let e = decide(
        BackingRequest::File4k,
        &input(AppleVzNested, false, Pool::Enough, true),
    )
    .unwrap_err();
    assert!(e.to_string().contains("apple-vz-nested"), "{e}");

    let d = decide(
        BackingRequest::Auto,
        &input(HypervNested, true, Pool::Enough, true),
    )
    .unwrap();
    assert_eq!(
        d.reason,
        "hugetlbfs available; 5248 2 MiB pages free after growing the pool"
    );
    let d = decide(
        BackingRequest::Auto,
        &input(HypervNested, true, Pool::Unmeasured, false),
    )
    .unwrap();
    assert!(d.reason.contains("not measured"), "{}", d.reason);
    let d = decide(BackingRequest::Auto, &input(KvmNested, false, Pool::Short, true)).unwrap();
    assert_eq!(d.mode, MemoryBacking::Uffd4k);
    assert!(
        d.reason
            .contains("only 100 2 MiB pages could be freed of the 2048"),
        "{}",
        d.reason
    );
    let e = decide(
        BackingRequest::Auto,
        &input(BareMetal, false, Pool::Unavailable, false),
    )
    .unwrap_err();
    assert!(e.to_string().contains("no usable memory backing"), "{e}");

    let e = decide(
        BackingRequest::Hugetlb,
        &input(BareMetal, false, Pool::Short, true),
    )
    .unwrap_err();
    assert_eq!(
        e.details().unwrap(),
        serde_json::json!({"resource": "hugepages", "unit": "pages", "need": 2048, "available": 100, "retry_after_s": 1})
    );
    let e = decide(
        BackingRequest::Hugetlb,
        &input(BareMetal, false, Pool::Unavailable, true),
    )
    .unwrap_err();
    assert!(e.to_string().contains("--memory-backing hugetlb"), "{e}");
    let e = decide(
        BackingRequest::Uffd,
        &input(BareMetal, false, Pool::Enough, false),
    )
    .unwrap_err();
    assert!(e.to_string().contains("userfaultfd is unavailable"), "{e}");
    let e = decide(
        BackingRequest::Uffd,
        &input(AppleVzNested, false, Pool::Enough, true),
    )
    .unwrap_err();
    assert!(e.to_string().contains("refused on apple-vz-nested"), "{e}");
    let d = decide(BackingRequest::Uffd, &input(KvmNested, false, Pool::Enough, true)).unwrap();
    assert_eq!(d.reason, "userfaultfd with 4 KiB pages (requested)");
    let d = decide(
        BackingRequest::File4k,
        &input(KvmNested, false, Pool::Enough, true),
    )
    .unwrap();
    assert!(d.warnings[0].contains("prefer --memory-backing auto on kvm-nested"));
    let d = decide(
        BackingRequest::File4k,
        &input(BareMetal, false, Pool::Enough, true),
    )
    .unwrap();
    assert!(d.warnings[0].contains("shmem_enabled is missing or says deny"));
    let d = decide(
        BackingRequest::Hugetlb,
        &input(KvmNested, false, Pool::Enough, true),
    )
    .unwrap();
    assert_eq!(d.mode, MemoryBacking::Hugetlb2m);
}

#[test]
fn inputs_come_from_the_probe() {
    let f = azure_amd();
    let i = BackingInput::from_facts(&f, &classify(&f));
    assert_eq!(
        i,
        BackingInput {
            env: HypervNested,
            hyperv_remote_tlb_flush: true,
            tmpfs_huge: false,
            collapses: i.collapses,
            static_pool: false,
            hugetlb_available: true,
            pool: PoolMeasure::Free(2112),
            need_pages: 2048,
            hot_pages: 0,
            uffd: UffdUse::Usable,
            guest_pages: GuestPages::Any,
        }
    );
    let mut f = aws_intel();
    f.hugetlb.trial = None;
    f.hugetlb.sysfs_2m = false;
    f.uffd = crate::probe::UffdFacts::Denied {
        message: "EPERM".into(),
    };
    let i = BackingInput::from_facts(&f, &classify(&f));
    assert!(!i.hyperv_remote_tlb_flush && !i.hugetlb_available);
    assert_eq!(i.uffd, UffdUse::Unavailable, "denied to root: nobody can use it");
    assert_eq!(i.pool, PoolMeasure::Unmeasured);
    assert_eq!(i.env, KvmNested);
    f.is_root = false;
    let i = BackingInput::from_facts(&f, &classify(&f));
    assert_eq!(
        i.uffd,
        UffdUse::RootOnly,
        "denied to a user: the root daemon may still use it"
    );
    f.hugetlb.trial_error = Some("EINVAL".into());
    let i = BackingInput::from_facts(&f, &classify(&f));
    assert_eq!(i.pool, PoolMeasure::Failed("EINVAL".into()));
    let vz = arm(Some("apple"), None, None);
    assert_eq!(BackingInput::from_facts(&vz, &classify(&vz)).env, AppleVzNested);
}

/// A failed trial never passes for an unmeasured pool, and a root-only userfaultfd still serves.
#[test]
fn failed_trials_and_root_only_uffd() {
    let i = input_with(KvmNested, false, Pool::TrialFailed, UffdUse::RootOnly);
    let d = decide(BackingRequest::Auto, &i).unwrap();
    assert_eq!(d.mode, MemoryBacking::Uffd4k);
    assert_eq!(
        d.reason,
        "the 2 MiB pool couldn't be trial-grown (EINVAL); falling back to userfaultfd with 4 KiB \
         pages (root-only here; the daemon runs as root)"
    );
    let d = decide(BackingRequest::Uffd, &i).unwrap();
    assert!(
        d.reason.ends_with("(root-only here; the daemon runs as root)"),
        "{}",
        d.reason
    );
    let e = decide(BackingRequest::Hugetlb, &i).unwrap_err();
    assert!(e.to_string().contains("couldn't be trial-grown"), "{e}");
    assert!(hugetlb_required(AppleVzNested));
    assert!(ENVS.iter().filter(|e| hugetlb_required(**e)).count() == 1);
}

/// file-4k is allowed only where it was measured safe; other nesting is refused with its own reason.
#[test]
fn file_4k_outside_the_measured_hosts_is_refused() {
    for env in [OtherNested, ArmNested] {
        let e = decide(BackingRequest::File4k, &input(env, false, Pool::Enough, true)).unwrap_err();
        assert_eq!(
            e.to_string(),
            format!(
                "environment unsupported: --memory-backing file-4k is refused on {env}: 4 KiB \
                 copy-on-write memory is measured safe only on bare-metal and kvm-nested hosts; \
                 use --memory-backing auto"
            )
        );
    }
}

#[test]
fn names_and_thp() {
    for (m, s) in [
        (MemoryBacking::Hugetlb2m, "hugetlb-2m"),
        (MemoryBacking::Uffd4k, "uffd-4k"),
        (MemoryBacking::File4k, "file-4k"),
    ] {
        assert_eq!(m.as_str(), s);
        assert_eq!(serde_json::to_value(m).unwrap(), serde_json::json!(s));
    }
    assert_eq!(
        serde_json::to_value(BackingRequest::File4k).unwrap(),
        serde_json::json!("file-4k")
    );
    assert_eq!(
        serde_json::to_value(BackingRequest::Auto).unwrap(),
        serde_json::json!("auto")
    );
    assert!(thp_always(Some("[always] madvise never")));
    assert!(!thp_always(Some("always [madvise] never")));
    assert!(!thp_always(None));
}

#[test]
fn each_backing_names_the_hot_tier_it_needs() {
    use crate::manifest::HotKind;
    assert_eq!(hot_need(MemoryBacking::Hugetlb2m), Some(HotKind::Hugetlbfs));
    assert_eq!(hot_need(MemoryBacking::File4k), Some(HotKind::file()));
    assert_eq!(hot_need(MemoryBacking::Uffd4k), None, "the handler reads either");
    let d = |mode| BackingDecision::only(mode, "");
    assert_eq!(d(MemoryBacking::Hugetlb2m).hot_kind(), HotKind::Hugetlbfs);
    assert_eq!(d(MemoryBacking::Uffd4k).hot_kind(), HotKind::file());
    assert_eq!(d(MemoryBacking::File4k).hot_kind(), HotKind::file());
}

/// The slack is for the pool to grow with: a host that has all pages but some of it can still hold one
/// snapshot and one instance.
#[test]
fn a_pool_short_of_its_slack_alone_still_serves() {
    let mut i = input(KvmNested, false, Pool::Enough, true);
    for (free, mode) in [
        (2049, MemoryBacking::Hugetlb2m),
        (2048, MemoryBacking::Hugetlb2m),
        (2047, MemoryBacking::Uffd4k),
    ] {
        i.pool = PoolMeasure::Free(free);
        assert_eq!(decide(BackingRequest::Auto, &i).unwrap().mode, mode, "{free}");
    }
}

#[test]
fn a_nested_guests_own_pages_depend_on_the_kernel() {
    let of = |aligned, collapse, thp: &str, env| {
        let mut f = aws_intel();
        (f.thp_aligned, f.thp_collapse, f.thp) = (aligned, collapse, Some(thp.into()));
        GuestPages::of(&f, env)
    };
    const MADVISE: &str = "always [madvise] never";
    const ALWAYS: &str = "[always] madvise never";
    let small = |p| matches!(p, GuestPages::Small { .. });
    // Linux 6.7 and newer, whatever the setting.
    assert_eq!(of(Some(true), Some(true), MADVISE, KvmNested), GuestPages::Huge);
    // Before that no page of it is a huge one for KVM.
    assert!(small(of(Some(false), Some(true), ALWAYS, KvmNested)));
    assert!(small(of(Some(false), Some(false), ALWAYS, ArmNested)));
    // Aligned by a patched kernel that can't collapse: the setting decides.
    assert_eq!(of(Some(true), Some(false), ALWAYS, KvmNested), GuestPages::Any);
    assert!(small(of(Some(true), Some(false), MADVISE, KvmNested)));
    // A probe that couldn't tell, and hosts where small pages do well.
    assert_eq!(of(None, None, MADVISE, KvmNested), GuestPages::Any);
    for env in [BareMetal, HypervNested] {
        assert_eq!(of(Some(false), Some(false), MADVISE, env), GuestPages::Any);
        assert_eq!(of(Some(true), Some(true), MADVISE, env), GuestPages::Any);
    }
}

/// The advice names what is missing: no newer Linux, nor a setting, helps these two.
#[test]
fn a_kernel_without_2_mib_pages_is_told_so() {
    let why = |f: &HostFacts| match GuestPages::of(f, ArmNested) {
        GuestPages::Small { why, fix } => (why, fix),
        other => panic!("{other:?}"),
    };
    let mut f = arm(Some("kvm"), None, None);
    (f.thp_size, f.thp_collapse) = (Some(512 << 20), Some(false));
    let (said, fix) = why(&f);
    assert!(
        said.contains("isn't 2 MiB") && fix.contains("pages of 4 KiB"),
        "{said}: {fix}"
    );
    (f.thp_size, f.thp) = (None, None);
    let (said, fix) = why(&f);
    assert!(
        said.contains("no transparent huge pages") && fix.contains("CONFIG_"),
        "{said}: {fix}"
    );
}

#[test]
fn the_decision_says_what_pages_nested_guests_get() {
    let mut i = input(KvmNested, false, Pool::Short, true);
    i.guest_pages = GuestPages::Huge;
    let d = decide(BackingRequest::Auto, &i).unwrap();
    assert!(
        d.reason
            .ends_with("falling back to userfaultfd with 2 MiB pages as far as the host has them"),
        "{}",
        d.reason
    );
    assert!(d.warnings.is_empty() && i.huge_blocks());
    // Small ones do well enough under Hyper-V, and start faster.
    i.guest_pages = GuestPages::Any;
    assert!(!i.huge_blocks());
    let d = decide(BackingRequest::Auto, &i).unwrap();
    assert!(d.reason.ends_with("with 4 KiB pages"), "{}", d.reason);
    // Whatever restores run on, boots and wakes don't get better pages.
    i.pool = PoolMeasure::Free(5248);
    i.guest_pages = GuestPages::Small {
        why: "of the kernel",
        fix: "get another",
    };
    let d = decide(BackingRequest::Auto, &i).unwrap();
    assert_eq!(d.mode, MemoryBacking::Hugetlb2m);
    assert!(
        d.reason.contains("boots and wakes get only small pages"),
        "{}",
        d.reason
    );
    assert_eq!(
        d.warnings,
        ["starts can take minutes: KVM is nested and of the kernel; get another"]
    );
}

#[test]
fn a_start_says_that_it_is_slower_only_if_somebody_would_notice() {
    let cost = |held, missing| Shortage {
        held: Duration::from_millis(held),
        missing: Duration::from_millis(missing),
    };
    assert_eq!(Shortage::default().line(), None);
    assert_eq!(cost(900, 1050).line(), None);
    let line = cost(1100, 8400).line().unwrap();
    assert!(line.contains("longer than usual"), "{line}");
}

#[test]
fn a_start_gets_twice_the_time_that_the_host_costs_it() {
    let (allowed, s) = (Duration::from_secs(300), Duration::from_secs);
    assert_eq!(Shortage::default().allow(allowed), allowed);
    let cost = Shortage {
        held: s(3),
        missing: s(8),
    };
    assert_eq!(cost.allow(allowed), s(322));
    // All of 8 GiB in small pieces.
    let worst = Shortage::worst(8 << 30);
    assert_eq!(worst.longer(), 4096 * Duration::from_millis(21));
    assert_eq!(worst.allow(allowed).as_secs(), 300 + 172);
}

fn refused(resource: &str) -> PropelError {
    PropelError::CapacityExhausted {
        unit: "pages".into(),
        resource: resource.into(),
        need: 1024,
        available: 100,
        retry_after_s: 5,
    }
}

#[test]
fn only_a_pool_that_cant_grow_though_the_memory_is_there_is_done_without() {
    use MemoryBacking::{Hugetlb2m, Uffd4k};
    let of = |fallback, way_out: Option<&str>| BackingDecision {
        fallback,
        way_out: way_out.map(str::to_owned),
        ..BackingDecision::only(Hugetlb2m, "")
    };
    let in_pieces = || refused("memory (the host could make only 100 of 1088 2 MiB pages; 2048 MiB for it)");
    let take = |d: &BackingDecision, first, e: &dyn Fn(MemoryBacking) -> Option<PropelError>| {
        let mut asked = Vec::new();
        let got = d.first_or(first, &mut |on| {
            asked.push(on);
            e(on).map_or(Ok(on), Err)
        });
        (got, asked)
    };
    let got = |on, instead: Option<&str>| {
        Ok(Got {
            it: on,
            on,
            instead: instead.map(str::to_owned),
        })
    };
    let auto = of(Some(Uffd4k), None);
    assert_eq!(
        take(&auto, Hugetlb2m, &|_| None),
        (got(Hugetlb2m, None), vec![Hugetlb2m])
    );
    let pool = |on| (on == Hugetlb2m).then(in_pieces);
    assert_eq!(
        take(&auto, Hugetlb2m, &pool),
        (
            got(Uffd4k, Some("the host could make only 100 of 1088 2 MiB pages")),
            vec![Hugetlb2m, Uffd4k]
        )
    );
    // A host without the memory: that is waited out, or told, and nothing else is tried.
    let short = |_| Some(refused("memory (2 MiB pages; 1024 MiB available)"));
    let (r, asked) = take(&auto, Hugetlb2m, &short);
    assert_eq!(
        (r.unwrap_err(), asked),
        (short(Hugetlb2m).unwrap(), vec![Hugetlb2m])
    );
    // Nor has it that for small pages: then this is what is told.
    let (r, _) = take(&auto, Hugetlb2m, &|on| {
        Some(match on {
            Hugetlb2m => in_pieces(),
            _ => refused("RAM for a server"),
        })
    });
    assert_eq!(r.unwrap_err(), refused("RAM for a server"));
    // What is in small pages already has nothing to fall back to.
    assert_eq!(take(&auto, Uffd4k, &|_| Some(in_pieces())).1, [Uffd4k]);

    // Whoever asked for 2 MiB pages gets them or a refusal, which says what to do.
    let asked_for = of(None, Some("another way"));
    let (r, asked) = take(&asked_for, Hugetlb2m, &pool);
    let e = r.unwrap_err();
    assert_eq!(
        (e.code().as_str(), asked),
        ("capacity_exhausted", vec![Hugetlb2m])
    );
    assert!(
        e.to_string()
            .contains("2 MiB pages; 2048 MiB for it; another way"),
        "{e}"
    );
    let (r, _) = take(&asked_for, Hugetlb2m, &short);
    assert_eq!(r.unwrap_err(), short(Hugetlb2m).unwrap());
    // Where there is no other way either, it is the refusal as it was.
    assert_eq!(
        take(&of(None, None), Hugetlb2m, &pool).0.unwrap_err(),
        in_pieces()
    );
}

fn falling_back() -> BackingDecision {
    BackingDecision {
        fallback: Some(MemoryBacking::Uffd4k),
        ..BackingDecision::only(MemoryBacking::Hugetlb2m, "")
    }
}

fn on(backing: MemoryBacking, reason: Option<&str>) -> On {
    On {
        backing,
        reason: reason.map(str::to_owned),
    }
}

#[test]
fn a_snapshot_stays_in_small_pages_only_while_it_is_used() {
    use crate::manifest::HotKind;
    use MemoryBacking::{Hugetlb2m, Uffd4k};
    let auto = falling_back();
    let (small, big) = (HotKind::file(), HotKind::Hugetlbfs);
    let its = on(Uffd4k, Some(ITS_SNAPSHOT));
    let huge = on(Hugetlb2m, None);
    for (hot, in_use, want) in [
        (Some(&small), true, &its),
        (Some(&small), false, &huge),
        (Some(&big), true, &huge),
        // Evicted: it is made anew, on whatever there is.
        (None, true, &huge),
    ] {
        assert_eq!(auto.first(hot, For::New { in_use }), *want, "{hot:?} {in_use}");
    }
    // Left by another daemon, where servers have to be in 2 MiB pages.
    let only = BackingDecision::only(Hugetlb2m, "");
    assert_eq!(only.first(Some(&small), For::New { in_use: true }), huge);
}

/// What its room is held on is all that is sure to be there for it.
#[test]
fn a_server_that_follows_one_on_small_pages_is_on_them_too() {
    use crate::manifest::HotKind;
    use MemoryBacking::{Hugetlb2m, Uffd4k};
    let auto = falling_back();
    let (small, big) = (HotKind::file(), HotKind::Hugetlbfs);
    let was = on(Uffd4k, Some("the host could make only 3 of 1088 2 MiB pages"));
    for hot in [Some(&small), Some(&big), None] {
        assert_eq!(auto.first(hot, For::Held(&was)), was, "{hot:?}");
    }
    // One paged from an object store was, by itself. It isn't silent about it either.
    let first = auto.first(Some(&big), For::Held(&on(Uffd4k, None)));
    assert_eq!(first, on(Uffd4k, Some(AS_BEFORE)));
    // One in 2 MiB pages leaves them to its successor, unless the snapshot has none: a checkpoint's.
    let was = on(Hugetlb2m, None);
    assert_eq!(auto.first(Some(&big), For::Held(&was)), was);
    assert_eq!(auto.first(None, For::Held(&was)), was);
    let its = on(Uffd4k, Some(ITS_SNAPSHOT));
    assert_eq!(auto.first(Some(&small), For::Held(&was)), its);
    // Without a fallback every server is on the daemon's.
    let only = BackingDecision::only(Hugetlb2m, "");
    assert_eq!(only.first(Some(&small), For::Held(&on(Uffd4k, None))), was);
}

/// `spawn --replace`: the old server ends before the new one starts.
#[test]
fn a_server_in_the_place_of_one_on_small_pages_gets_2_mib_ones_if_they_are_there_beside_it() {
    use MemoryBacking::{Hugetlb2m, Uffd4k};
    let auto = falling_back();
    let (huge, was) = (on(Hugetlb2m, None), on(Uffd4k, Some("in pieces")));
    let of = |was: &On, first: &On, beside: Result<(), PropelError>| {
        let mut asked = Vec::new();
        let got = auto.in_place_of(was, first.clone(), &mut |b| {
            asked.push(b);
            beside.clone()
        });
        (got, asked)
    };
    assert_eq!(of(&was, &huge, Ok(())), (Ok(huge.clone()), vec![Hugetlb2m]));
    // Not even for a real lack of memory: what the old one leaves is as much as one like it needs.
    let short = refused("memory");
    assert_eq!(of(&was, &huge, Err(short)), (Ok(was.clone()), vec![Hugetlb2m]));
    let gone = PropelError::internal("gone");
    assert_eq!(of(&was, &huge, Err(gone.clone())).0, Err(gone));
    // It is on small pages anyway, or the old one was not for want of others.
    let its = on(Uffd4k, Some(ITS_SNAPSHOT));
    assert_eq!(of(&was, &its, Ok(())), (Ok(its.clone()), vec![]));
    assert_eq!(of(&on(Uffd4k, None), &huge, Ok(())), (Ok(huge.clone()), vec![]));
    assert_eq!(of(&huge, &huge, Ok(())), (Ok(huge.clone()), vec![]));
}

/// 2 MiB pages for a snapshot and three servers of it aren't there, but for as many as `there` says.
#[test]
fn several_servers_at_once_do_not_all_go_to_small_pages_for_the_last_ones_sake() {
    use MemoryBacking::{Hugetlb2m, Uffd4k};
    let pieces = || refused("memory (the host could make only 100 of 1088 2 MiB pages)");
    let of = |d: &BackingDecision, count, there: u32, e: &dyn Fn() -> PropelError| {
        let mut asked = Vec::new();
        let got = d.first_or_for(Hugetlb2m, &|| None, count, &mut |on, n| {
            asked.push((on, n));
            if on == Uffd4k || n <= there {
                Ok(())
            } else {
                Err(e())
            }
        });
        (got.map(|g| g.on), asked)
    };
    let auto = falling_back();
    let (huge, small) = (Hugetlb2m, Uffd4k);
    assert_eq!(of(&auto, 3, 3, &pieces), (Ok(huge), vec![(huge, 3)]));
    assert_eq!(of(&auto, 3, 1, &pieces), (Ok(huge), vec![(huge, 3), (huge, 1)]));
    let all = vec![(huge, 3), (huge, 1), (small, 3)];
    assert_eq!(of(&auto, 3, 0, &pieces), (Ok(small), all));
    assert_eq!(of(&auto, 1, 0, &pieces), (Ok(small), vec![(huge, 1), (small, 1)]));
    // Not for a real lack of memory, nor where all of them have to be in 2 MiB pages.
    let short = || refused("memory");
    assert_eq!(of(&auto, 3, 1, &short), (Err(short()), vec![(huge, 3)]));
    let only = BackingDecision::only(Hugetlb2m, "");
    assert_eq!(of(&only, 3, 1, &pieces), (Err(pieces()), vec![(huge, 3)]));
}

/// Beside a hot tier in small pages there may be room for a server, and none for the tier once more.
#[test]
fn a_hot_tier_in_small_pages_is_only_moved_where_there_is_room_for_that() {
    use crate::manifest::HotKind;
    use MemoryBacking::{Hugetlb2m, Uffd4k};
    let (small, big) = (HotKind::file(), HotKind::Hugetlbfs);
    let auto = falling_back();
    let of = |d: &BackingDecision, hot: Option<&HotKind>, e: PropelError| {
        // As it is once the 2 MiB pages were refused: another start may make it meanwhile.
        let refused = std::cell::Cell::new(false);
        let hot = || hot.filter(|_| refused.get()).cloned();
        d.first_or_for(Hugetlb2m, &hot, 2, &mut |on, _| match on {
            Hugetlb2m => {
                refused.set(true);
                Err(e.clone())
            }
            _ => Ok(()),
        })
    };
    let short = || refused("memory");
    let got = of(&auto, Some(&small), short()).unwrap();
    assert_eq!((got.on, got.instead.as_deref()), (Uffd4k, Some(ITS_SNAPSHOT)));
    // One that has its pages, or has to be made: that is a lack of memory, as ever.
    assert_eq!(of(&auto, Some(&big), short()), Err(short()));
    assert_eq!(of(&auto, None, short()), Err(short()));
    let gone = || PropelError::internal("gone");
    assert_eq!(of(&auto, Some(&small), gone()), Err(gone()));
    let only = BackingDecision::only(Hugetlb2m, "");
    assert_eq!(of(&only, Some(&small), short()), Err(short()));
    for (d, hot, on, moves) in [
        (&auto, Some(&small), Hugetlb2m, true),
        (&auto, Some(&small), Uffd4k, false),
        (&auto, Some(&big), Hugetlb2m, false),
        (&auto, Some(&big), Uffd4k, false),
        (&auto, None, Hugetlb2m, false),
        (&only, Some(&small), Hugetlb2m, false),
    ] {
        assert_eq!(d.moves(hot, on), moves, "{hot:?} {on:?}");
    }
}

/// The end of a message, which `doctor --json` doesn't repeat.
#[test]
fn a_decision_tells_what_it_falls_back_to_and_keeps_its_messages_to_itself() {
    let d = BackingDecision {
        way_out: Some("another way".into()),
        ..falling_back()
    };
    let v = serde_json::to_value(&d).unwrap();
    assert_eq!(
        v,
        serde_json::json!({"mode": "hugetlb-2m", "reason": "", "warnings": [], "fallback": "uffd-4k"})
    );
}
