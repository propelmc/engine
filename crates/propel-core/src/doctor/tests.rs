use super::*;
use crate::probe::tests::{arm, aws_intel, azure_amd, bare_metal};
use crate::probe::{HugepageTrial, KvmAccess, KvmFacts};

fn installed() -> AssetsStatus {
    AssetsStatus {
        state: AssetsState::Installed,
        provider: crate::assets::ProviderKind::LocalBuild,
        expected: Some(Digest::of(b"a")),
        installed: Some(Digest::of(b"a")),
        summary: "installed: Firecracker 1.18.0".into(),
        detail: Some("assets_hash sha256:…".into()),
    }
}

fn status_of(r: &DoctorReport, id: &str) -> Status {
    r.checks
        .iter()
        .find(|c| c.id == id)
        .unwrap_or_else(|| panic!("no {id} in {:?}", r.checks))
        .status
}

fn get<'a>(r: &'a DoctorReport, id: &str) -> &'a Check {
    r.checks.iter().find(|c| c.id == id).unwrap()
}

#[test]
fn azure_runner_as_root_is_ready_on_hugetlb() {
    let r = linux_report(&azure_amd(), installed());
    assert!(r.ok, "{:#?}", r.checks);
    assert!(r.failure().is_none());
    assert_eq!(r.schema, "propel.doctor/v1");
    assert_eq!(r.host.env, Some(EnvClass::HypervNested));
    assert_eq!(r.host.hyperv_remote_tlb_flush, Some(true));
    assert_eq!(
        r.memory_backing.as_ref().unwrap().mode,
        backing::MemoryBacking::Hugetlb2m
    );
    let ids: Vec<&str> = r.checks.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "kvm",
            "environment",
            "hyperv_tlb_flush",
            "hugepages",
            "userfaultfd",
            "thp",
            "kvm_msr_reports",
            "memory_backing",
            "assets"
        ]
    );
    let tlb = get(&r, "hyperv_tlb_flush");
    assert!(
        tlb.summary.contains("(file-4k) is refused here"),
        "{}",
        tlb.summary
    );
    assert_eq!(
        tlb.detail.as_deref(),
        Some(
            "CPUID 0x40000004 EAX=0x140c2c, bit 2 (remote TLB flush recommended) = 1; dmesg confirms \"Using hypercall for remote TLB flush\""
        )
    );
    assert_eq!(
        get(&r, "hugepages").summary,
        "2112 pages (4.1 GiB) free at peak; restored to 0"
    );
}

/// The servers of a snapshot share its memory there: a pool without a page is no problem, and nobody
/// has tried how far it grows.
#[test]
fn bare_metal_is_ready_without_huge_pages_in_the_pool() {
    let mut f = bare_metal();
    f.hugetlb.trial = None;
    let shares = |f| shares_snapshots(f, DaemonChoices::default());
    assert!(shares(&f) && !shares(&azure_amd()));
    let r = linux_report(&f, installed());
    assert!(r.ok, "{:#?}", r.checks);
    assert_eq!(
        r.memory_backing.as_ref().unwrap().mode,
        backing::MemoryBacking::File4k
    );
    let h = get(&r, "hugepages");
    assert_eq!(h.status, Status::Pass);
    assert!(h.summary.starts_with("not needed"), "{}", h.summary);
    let mut no_uffd = f.clone();
    no_uffd.uffd = UffdFacts::Unavailable { message: "no".into() };
    let r = linux_report(&no_uffd, installed());
    let u = get(&r, "userfaultfd");
    assert_eq!(u.status, Status::Warn);
    assert!(u.summary.contains("asleep") && r.ok, "{}", u.summary);
    // A pool that a trial left grown is still said.
    f.hugetlb.trial = Some(HugepageTrial {
        restored: false,
        ..azure_amd().hugetlb.trial.unwrap()
    });
    assert_eq!(
        status_of(&linux_report(&f, installed()), "hugepages"),
        Status::Fail
    );
}

/// A pool set aside is what the daemon's servers take, so what of it is there matters.
#[test]
fn a_daemon_with_a_static_pool_is_asked_about() {
    let f = bare_metal();
    let daemon = DaemonChoices {
        static_pool: true,
        maps_snapshots: false,
    };
    assert!(!shares_snapshots(&f, daemon));
    let r = linux_report_for(&f, installed(), auto_backend(&f), daemon);
    assert_eq!(
        r.memory_backing.as_ref().unwrap().mode,
        backing::MemoryBacking::Hugetlb2m
    );
    let h = get(&r, "hugepages");
    assert!(!h.summary.starts_with("not needed"), "{}", h.summary);
}

#[test]
fn how_servers_are_counted_and_how_much_is_left() {
    use crate::daemon::Backend;
    use propel_proto::api::{BackendId, Health, MemoryBacking, MemoryInfo, RoomPolicy};
    let health = |backend, mode, room, available_mib, short| {
        let mut h = crate::daemon::fake::FakeBackend::new().health();
        h.backend = backend;
        h.memory_backing.mode = mode;
        h.memory = Some(MemoryInfo {
            room,
            available_mib,
            promised_mib: 1024,
            short,
            uncounted: None,
        });
        h
    };
    let row = |h: &Health| room_check(h).unwrap();
    let fc = BackendId::Firecracker;
    let (small, big) = (MemoryBacking::File4k, MemoryBacking::Hugetlb2m);
    let (expected, full) = (RoomPolicy::Expected, RoomPolicy::Full);

    let c = row(&health(fc, small, expected, Some(9000), false));
    assert_eq!((c.id.as_str(), c.status), ("room", Status::Pass));
    assert!(
        c.summary
            .ends_with("a quarter of its memory (at least 256 MiB) to grow (--room expected)"),
        "{}",
        c.summary
    );
    let detail = c.detail.unwrap();
    assert!(
        detail.contains("9000 MiB available") && detail.contains("1024 MiB promised"),
        "{detail}"
    );
    // Each way of counting has its own words.
    let c = row(&health(fc, small, full, Some(9000), false));
    assert!(
        c.summary
            .ends_with("all of its memory free to start (--room full)"),
        "{}",
        c.summary
    );
    let c = row(&health(fc, big, expected, Some(9000), false));
    assert!(
        c.summary.contains("in 2 MiB pages; one that wakes"),
        "{}",
        c.summary
    );
    let c = row(&health(
        BackendId::Gvisor,
        MemoryBacking::Memfd,
        full,
        Some(9000),
        false,
    ));
    assert!(!c.summary.contains("--room"), "it has no choice: {}", c.summary);

    let c = row(&health(fc, small, expected, Some(200), true));
    assert_eq!(c.status, Status::Warn);
    assert_eq!(c.summary, "nearly out of memory: 200 MiB available");
    assert!(c.fix.unwrap().contains("stop a server"));
    // Where the kernel doesn't say which server it ended, and why.
    for (left, short) in [(9000, false), (200, true)] {
        let mut h = health(fc, small, expected, Some(left), short);
        h.memory.as_mut().unwrap().uncounted = Some("/a/cgroup has processes in it".into());
        let detail = row(&h).detail.unwrap();
        assert!(
            detail.contains("1024 MiB promised")
                && detail.contains("told as a crash")
                && detail
                    .contains("(/a/cgroup has processes in it). In a container without CAP_SYS_RESOURCE"),
            "{detail}"
        );
    }
    // A Mac refuses nothing, however servers are to be counted, and doesn't say how much there is; an older
    // daemon says nothing.
    let mut h = health(BackendId::Hvf, small, expected, None, false);
    for room in [expected, full] {
        h.memory.as_mut().unwrap().room = room;
        let c = row(&h);
        assert_eq!(c.summary, "on a Mac no server is refused for want of memory");
        assert!(c.detail.is_none());
    }
    h.memory = None;
    assert!(room_check(&h).is_none());
}

#[test]
fn snapshots_that_couldnt_be_copied_to_the_disk_are_a_warning() {
    use crate::daemon::Backend;
    let mut h = crate::daemon::fake::FakeBackend::new().health();
    for none in [None, Some(0)] {
        h.disk_tiers_failed = none;
        assert!(disk_tiers_check(&h).is_none());
    }
    h.disk_tiers_failed = Some(2);
    let c = disk_tiers_check(&h).unwrap();
    assert_eq!(c.status, Status::Warn);
    assert_eq!(c.summary, "2 snapshot(s) couldn't be copied from RAM to the disk");
    assert!(c.fix.unwrap().contains("snapshots prune"));
}

#[test]
fn a_pool_that_cant_grow_is_shown_as_long_as_it_cant() {
    use crate::daemon::Backend;
    let mut h = crate::daemon::fake::FakeBackend::new().health();
    assert!(pool_check(&h).is_none());
    h.memory_backing.instead = Some(propel_proto::api::MemoryBacking::Uffd4k);
    let c = pool_check(&h).unwrap();
    assert_eq!((c.id.as_str(), c.status), ("huge_page_pool", Status::Warn));
    assert!(
        c.summary.contains(
            "the last server or snapshot that needed more than there were is in 4 KiB pages (uffd-4k)"
        ),
        "{}",
        c.summary
    );
    assert!(c.summary.ends_with(backing::IN_SMALL_PAGES), "{}", c.summary);
    let fix = c.fix.unwrap();
    assert!(fix.contains("If it stays so for hours, reboot the host"), "{fix}");
    assert!(fix.contains("--hugepages static"), "{fix}");
}

#[test]
fn snapshots_in_ram_are_shown_with_the_pages_they_are_in() {
    use crate::snapshots::hot::Share;
    let row = |huge, blocks| hot_files_row(Ok(Share { huge, blocks }));
    assert!(row(0, 0).is_none(), "none there");
    let c = row(9, 10).unwrap();
    assert_eq!((c.id.as_str(), c.status), ("hot_files", Status::Pass));
    assert_eq!(c.summary, "18 of 20 MiB in 2 MiB pages");
    let c = row(8, 10).unwrap();
    assert_eq!(c.status, Status::Warn);
    assert!(c.detail.unwrap().contains("each time it loads one"));
    let c = hot_files_row(Err(std::io::ErrorKind::PermissionDenied.into())).unwrap();
    assert_eq!(c.status, Status::Skip);
    assert_eq!(c.fix.as_deref(), Some("sudo propel-engine doctor"));
    // No daemon's directory: nothing to say.
    let d = tempfile::tempdir().unwrap();
    let maps = DaemonChoices {
        maps_snapshots: true,
        ..Default::default()
    };
    assert!(hot_files_check(d.path(), maps).is_none());
    assert_eq!(
        std::fs::read_dir(d.path()).unwrap().count(),
        0,
        "and nothing made"
    );
}

#[test]
fn checkpoints_that_lost_their_memory_are_named_with_what_removes_them() {
    use propel_proto::api::{IneligibleKind, IneligibleReason};
    let snapshot = |id: &str, checkpoint: bool, kind| {
        let mut s = crate::daemon::fake::snapshot();
        s.manifest.insert("id".into(), id.into());
        s.manifest.insert("name".into(), format!("name-{id}").into());
        if checkpoint {
            let lineage = serde_json::json!({"kind": "checkpoint"});
            s.manifest.insert(crate::checkpoint::LINEAGE.into(), lineage);
        }
        s.eligible = false;
        s.ineligible_reasons = vec![IneligibleReason {
            field: "artifacts.mem.tiers".into(),
            kind,
            snapshot: None,
            host: None,
        }];
        s
    };
    let lost = IneligibleKind::MemoryLost;
    let others = [
        snapshot("built", false, lost),
        snapshot("stale", true, IneligibleKind::Mismatch),
    ];
    assert!(lost_checkpoints_check(&others).is_none());
    let [built, stale] = others;
    let c = lost_checkpoints_check(&[built, snapshot("a", true, lost), stale, snapshot("b", true, lost)])
        .unwrap();
    assert_eq!((c.id.as_str(), c.status), ("lost_checkpoints", Status::Warn));
    assert_eq!(c.summary, "name-a, name-b: only in RAM when the machine went off");
    assert_eq!(
        c.fix.as_deref(),
        Some("propel-engine snapshots rm a; propel-engine snapshots rm b")
    );
}

#[test]
fn unprivileged_runs_skip_what_needs_root_without_failing() {
    let mut f = aws_intel();
    f.is_root = false;
    f.kvm = KvmFacts {
        access: KvmAccess::PermissionDenied,
        api_version: None,
        missing_extensions: vec![],
    };
    f.hugetlb.trial = None;
    f.uffd = UffdFacts::Denied {
        message: "EPERM".into(),
    };
    let r = linux_report(&f, installed());
    assert!(r.ok, "{:#?}", r.checks);
    assert_eq!(status_of(&r, "kvm"), Status::Warn);
    assert_eq!(get(&r, "kvm").fix.as_deref(), Some("sudo propel-engine doctor"));
    assert_eq!(status_of(&r, "hugepages"), Status::Skip);
    assert_eq!(status_of(&r, "userfaultfd"), Status::Skip);
    assert!(
        !r.checks.iter().any(|c| c.id == "hyperv_tlb_flush"),
        "KVM host: no Hyper-V row"
    );
    assert!(
        get(&r, "memory_backing")
            .detail
            .as_deref()
            .unwrap()
            .contains("not measured")
    );
}

#[test]
fn missing_assets_fail_with_the_setup_fix() {
    let mut a = installed();
    a.state = AssetsState::Missing;
    let r = linux_report(&azure_amd(), a);
    assert!(!r.ok);
    let e = r.failure().unwrap();
    assert_eq!(e.exit_code(), 8);
    assert_eq!(
        e.to_string(),
        "environment unsupported: Runtime assets: not installed; sudo propel-engine setup"
    );
    let mut a = installed();
    a.state = AssetsState::Outdated;
    assert_eq!(
        get(&linux_report(&azure_amd(), a), "assets").fix.as_deref(),
        Some("sudo propel-engine setup")
    );
    let mut a = installed();
    a.state = AssetsState::DevBuild;
    a.detail = None;
    let r = linux_report(&azure_amd(), a);
    assert!(r.ok);
    assert_eq!(get(&r, "assets").fix.as_deref(), Some("cargo xtask dist"));
}

#[test]
fn kvm_failure_modes() {
    let cases: Vec<(KvmFacts, bool, Arch, &str)> = vec![
        (KvmFacts::missing(), true, Arch::Aarch64, "gVisor backend"),
        (KvmFacts::missing(), true, Arch::X86_64, "nested virtualization"),
        (
            KvmFacts {
                access: KvmAccess::PermissionDenied,
                api_version: None,
                missing_extensions: vec![],
            },
            true,
            Arch::X86_64,
            "SELinux",
        ),
    ];
    for (kvm, root, arch, fix) in cases {
        let f = HostFacts {
            kvm,
            is_root: root,
            ..if arch == Arch::X86_64 {
                azure_amd()
            } else {
                arm(Some("microsoft"), None, None)
            }
        };
        // Without KVM, gVisor is the backend: KVM's state is a warning with its fix.
        let r = linux_report(&f, installed());
        let c = get(&r, "kvm");
        assert_eq!(c.status, Status::Warn);
        assert!(c.fix.as_deref().unwrap().contains(fix), "{c:?}");
        assert!(c.summary.ends_with("Firecracker can't run here"), "{c:?}");
        assert_eq!(r.backend, Some(propel_proto::api::BackendId::Gvisor));
        assert_eq!(get(&r, "backend").summary, crate::gvisor::SUMMARY);
    }
    let bare = HostFacts {
        kvm: KvmFacts::missing(),
        ..bare_metal()
    };
    assert!(
        get(&linux_report(&bare, installed()), "kvm")
            .fix
            .as_deref()
            .unwrap()
            .contains("VT-x")
    );
    for (kvm, want) in [
        (
            KvmFacts {
                access: KvmAccess::Error {
                    message: "EIO".into(),
                },
                api_version: None,
                missing_extensions: vec![],
            },
            "opening /dev/kvm failed: EIO",
        ),
        (
            KvmFacts {
                access: KvmAccess::Ok,
                api_version: Some(11),
                missing_extensions: vec![],
            },
            "KVM API version Some(11), need 12",
        ),
        (
            KvmFacts {
                access: KvmAccess::Ok,
                api_version: Some(12),
                missing_extensions: vec!["KVM_CAP_IRQFD".into()],
            },
            "KVM lacks what Firecracker needs: KVM_CAP_IRQFD",
        ),
    ] {
        // gVisor runs instead: a warning, not a failure.
        let r = linux_report(&HostFacts { kvm, ..azure_amd() }, installed());
        let c = get(&r, "kvm");
        assert_eq!(c.summary, format!("{want}: Firecracker can't run here"));
        assert_eq!(c.status, Status::Warn);
        assert!(r.ok);
    }
}

#[test]
fn apple_vz_without_hugetlb_or_thp_fails_the_backing() {
    let mut f = arm(Some("apple"), Some("Apple Inc."), None);
    f.hugetlb.fs_listed = false;
    f.thp = Some("always [madvise] never".into());
    let r = linux_report(&f, installed());
    assert!(!r.ok);
    assert_eq!(status_of(&r, "hugepages"), Status::Fail);
    assert_eq!(status_of(&r, "thp"), Status::Fail);
    assert!(
        get(&r, "thp")
            .fix
            .as_deref()
            .unwrap()
            .contains("transparent_hugepage")
    );
    assert_eq!(status_of(&r, "memory_backing"), Status::Fail);
    assert!(r.memory_backing.is_none());
    assert!(get(&r, "memory_backing").fix.is_some());

    let mut ok = arm(Some("apple"), None, None);
    ok.thp = Some("[always] madvise never".into());
    let r = linux_report(&ok, installed());
    assert!(r.ok, "{:#?}", r.checks);
    assert_eq!(get(&r, "thp").summary, "always");
    let other_arm = arm(Some("microsoft"), None, None);
    let r = linux_report(&other_arm, installed());
    assert_eq!(status_of(&r, "thp"), Status::Warn);
    assert!(
        get(&r, "thp").summary.starts_with("madvise: "),
        "{}",
        get(&r, "thp").summary
    );
}

#[test]
fn thp_is_warned_on_every_nested_host_but_never_fails_one_apple_aside() {
    // Hyper-V, where small pages do well: nothing to warn about, on an old kernel neither.
    let mut azure = azure_amd();
    azure.thp = Some("always [madvise] never".into());
    (azure.thp_aligned, azure.thp_collapse) = (Some(false), Some(false));
    let r = linux_report(&azure, installed());
    assert_eq!(status_of(&r, "thp"), Status::Pass, "{:?}", get(&r, "thp"));
    // KVM in KVM with THP madvise: a warning with the fix, still ready.
    let mut f = aws_intel();
    f.thp = Some("always [madvise] never".into());
    let r = linux_report(&f, installed());
    assert!(r.ok && r.failure().is_none(), "{:#?}", r.checks);
    let t = get(&r, "thp");
    assert_eq!(t.status, Status::Warn);
    assert_eq!(
        t.summary,
        "madvise: nested guests boot and fault in memory slowly without `always`"
    );
    assert!(
        t.detail.as_deref().unwrap().starts_with("kvm-nested: "),
        "{:?}",
        t.detail
    );
    let fix = t.fix.as_deref().unwrap();
    assert!(
        fix.contains("echo always | sudo tee /sys/kernel/mm/transparent_hugepage/enabled"),
        "{fix}"
    );
    assert!(fix.contains("transparent_hugepage=always"), "{fix}");
    // `always`: a pass.
    f.thp = Some("[always] madvise never".into());
    assert_eq!(status_of(&linux_report(&f, installed()), "thp"), Status::Pass);
    // Its kernel has no use for that: a warning all the same, with what helps.
    f.thp_aligned = Some(false);
    let r = linux_report(&f, installed());
    let t = get(&r, "thp");
    assert!(r.ok && t.status == Status::Warn, "{t:?}");
    assert!(
        t.summary
            .starts_with("always: nested guests get only small pages")
    );
    assert!(t.fix.as_deref().unwrap().contains("Linux 6.7 or newer"));
    // Propel gets the pages itself: a pass, whatever the setting.
    f.thp = Some("always [madvise] never".into());
    (f.thp_aligned, f.thp_collapse) = (Some(true), Some(true));
    assert_eq!(
        get(&linux_report(&f, installed()), "thp").summary,
        "madvise; guests get theirs on request"
    );
    // Never `never` on bare metal: nothing to warn about there.
    let mut bare = azure_amd();
    bare.cpuid.as_mut().unwrap().hypervisor_bit = false;
    bare.detect_virt = Some("none".into());
    bare.thp = Some("always madvise [never]".into());
    let r = linux_report(&bare, installed());
    assert_eq!(r.host.env, Some(EnvClass::BareMetal));
    assert_eq!(status_of(&r, "thp"), Status::Pass);
    assert_eq!(get(&r, "thp").summary, "never");
    // No THP in the kernel on x86: no row.
    let mut none = azure_amd();
    none.thp = None;
    assert!(
        linux_report(&none, installed())
            .checks
            .iter()
            .all(|c| c.id != "thp")
    );
}

#[test]
fn hugepage_states() {
    let with = |trial: Option<HugepageTrial>, err: Option<&str>| {
        let mut f = azure_amd();
        f.hugetlb.trial = trial;
        f.hugetlb.trial_error = err.map(str::to_owned);
        get(&linux_report(&f, installed()), "hugepages").clone()
    };
    let short = with(
        Some(HugepageTrial {
            baseline: 0,
            surplus: 0,
            free_before: 0,
            requested: 2112,
            granted: 900,
            free_after: 900,
            restored: true,
            reclaimed: false,
        }),
        None,
    );
    assert_eq!(short.status, Status::Warn);
    assert!(short.summary.contains("only 900 of 2048"), "{}", short.summary);
    // Pages already reserved by something else don't count: only free pages serve a guest.
    let reserved = with(
        Some(HugepageTrial {
            baseline: 3000,
            surplus: 0,
            free_before: 100,
            requested: 5012,
            granted: 5012,
            free_after: 2112,
            restored: true,
            reclaimed: false,
        }),
        None,
    );
    assert_eq!(reserved.status, Status::Pass);
    assert_eq!(
        reserved.summary,
        "2112 pages (4.1 GiB) free at peak; restored to 3000"
    );
    let stuck = with(
        Some(HugepageTrial {
            baseline: 18,
            surplus: 2,
            free_before: 16,
            requested: 2128,
            granted: 2128,
            free_after: 2128,
            restored: false,
            reclaimed: false,
        }),
        None,
    );
    assert_eq!(stuck.status, Status::Fail);
    assert_eq!(
        stuck.fix.as_deref(),
        Some("echo 16 | sudo tee /sys/kernel/mm/hugepages/hugepages-2048kB/nr_hugepages")
    );
    let err = with(None, Some("write: EBUSY"));
    assert_eq!(err.status, Status::Warn);
    assert!(err.summary.contains("EBUSY"));
    // A failed trial is never taken as an unmeasured (assumed-sufficient) pool.
    let mut f = azure_amd();
    f.hugetlb.trial = None;
    f.hugetlb.trial_error = Some("write: EBUSY".into());
    assert_eq!(
        linux_report(&f, installed()).memory_backing.unwrap().mode,
        backing::MemoryBacking::Uffd4k
    );
    // No hugetlbfs on x86: a warning (UFFD covers it), and the backing falls back.
    let mut f = azure_amd();
    f.hugetlb.sysfs_2m = false;
    let r = linux_report(&f, installed());
    assert_eq!(status_of(&r, "hugepages"), Status::Warn);
    assert_eq!(r.memory_backing.unwrap().mode, backing::MemoryBacking::Uffd4k);
}

/// A restarted daemon's host with a hot snapshot in `/run/propel/hugetlbfs`: the doctor says
/// how many pages Propel holds itself and counts them, as the daemon does.
#[test]
fn hugepages_held_by_hot_snapshots_are_reported_and_counted() {
    let with = |free: u64, reclaimed| {
        let mut f = azure_amd();
        f.hugetlb.propel_hot_pages = Some(1024);
        f.hugetlb.trial = Some(HugepageTrial {
            baseline: 1024,
            surplus: 0,
            free_before: 0,
            requested: 1024 + 1088,
            granted: 1024 + free,
            free_after: free,
            restored: true,
            reclaimed,
        });
        get(&linux_report(&f, installed()), "hugepages").clone()
    };
    let ok = with(1111, true);
    assert_eq!(ok.status, Status::Pass);
    assert_eq!(
        ok.summary,
        "1111 pages (2.2 GiB) free at peak + 1024 held by Propel's hot snapshots; restored to 1024"
    );
    let detail = ok.detail.unwrap();
    assert!(
        detail.contains("Propel's hot snapshots hold 1024 pages (2.0 GiB) in its hugetlbfs"),
        "{detail}"
    );
    assert!(
        detail.contains("dropped the page cache and compacted memory"),
        "{detail}"
    );
    let short = with(900, false);
    assert_eq!(short.status, Status::Warn);
    assert_eq!(
        short.summary,
        "only 1924 of 2048 pages (3.8 GiB) could be freed, 1024 of them held by Propel's hot snapshots: memory is short or fragmented"
    );
    assert!(!short.detail.unwrap().contains("compacted"));
}

#[test]
fn hyperv_rows_and_uffd_rows() {
    let mut f = azure_amd();
    f.cpuid.as_mut().unwrap().hyperv_recommendations_eax = Some(0);
    f.dmesg_remote_tlb_flush = Some(false);
    let r = linux_report(&f, installed());
    assert_eq!(
        get(&r, "hyperv_tlb_flush").summary,
        "Hyper-V doesn't recommend remote TLB flush hypercalls"
    );
    assert!(
        get(&r, "hyperv_tlb_flush")
            .detail
            .as_deref()
            .unwrap()
            .ends_with("dmesg doesn't mention it")
    );
    f.cpuid.as_mut().unwrap().hyperv_recommendations_eax = None;
    f.dmesg_remote_tlb_flush = None;
    let r = linux_report(&f, installed());
    assert_eq!(
        get(&r, "hyperv_tlb_flush").summary,
        "Hyper-V recommendation leaf not readable"
    );

    let mut f = azure_amd();
    f.uffd = UffdFacts::Unavailable {
        message: "ENOSYS".into(),
    };
    let r = linux_report(&f, installed());
    assert_eq!(status_of(&r, "userfaultfd"), Status::Warn);
    assert_eq!(get(&r, "userfaultfd").detail.as_deref(), Some("ENOSYS"));
    assert!(
        get(&linux_report(&azure_amd(), installed()), "userfaultfd")
            .detail
            .as_deref()
            .unwrap()
            .contains("0x1ff")
    );

    // DMI contradicting CPUID is a warning on the environment row.
    let mut f = azure_amd();
    f.dmi.sys_vendor = Some("QEMU".into());
    let r = linux_report(&f, installed());
    assert_eq!(status_of(&r, "environment"), Status::Warn);
    assert!(get(&r, "environment").summary.contains("doesn't confirm"));
}

/// Warned on every nested class (the restore slowdown), noted on bare metal, skipped when the
/// parameter is unreadable, and absent on arm64 (an x86 KVM parameter).
#[test]
fn a_setting_that_the_daemon_changed_is_told_with_what_it_was() {
    let mut f = aws_intel();
    let r = linux_report(&f, installed());
    assert!(r.checks.iter().all(|c| c.id != "compaction"));
    f.compaction_paused_from = Some("20".into());
    let r = linux_report(&f, installed());
    let c = get(&r, "compaction");
    assert_eq!(c.status, Status::Pass);
    assert_eq!(
        c.summary,
        "vm.compaction_proactiveness is 0 while a server that booted on small pages runs, it was 20: set back once \
         the last such server is gone"
    );
}

#[test]
fn kvm_msr_report_rows() {
    let r = linux_report(&azure_amd(), installed());
    let c = get(&r, "kvm_msr_reports");
    assert_eq!(c.status, Status::Warn);
    assert_eq!(c.title, "KVM MSR reports");
    assert_eq!(
        c.summary,
        "on: nested KVM logs two per restore, and once they fill the console each one slows later restores"
    );
    assert_eq!(c.fix.as_deref(), Some("sudo propel-engine setup"));
    assert_eq!(
        c.detail.as_deref(),
        Some("/sys/module/kvm/parameters/report_ignored_msrs = Y")
    );
    assert!(r.ok, "a warning never fails the report");

    for (sig, env) in [
        (Some("Microsoft Hv"), EnvClass::HypervNested),
        (Some("KVMKVMKVM"), EnvClass::KvmNested),
        (Some("VMwareVMware"), EnvClass::OtherNested),
    ] {
        let mut f = aws_intel();
        f.cpuid.as_mut().unwrap().signature = sig.map(str::to_owned);
        let r = linux_report(&f, installed());
        assert_eq!(r.host.env, Some(env));
        assert_eq!(status_of(&r, "kvm_msr_reports"), Status::Warn, "{env}");
    }

    let mut f = aws_intel();
    f.cpuid.as_mut().unwrap().hypervisor_bit = false;
    f.detect_virt = Some("none".into());
    let r = linux_report(&f, installed());
    assert_eq!(r.host.env, Some(EnvClass::BareMetal));
    let c = get(&r, "kvm_msr_reports");
    assert_eq!(
        (c.status, c.summary.as_str(), c.fix.as_deref()),
        (
            Status::Pass,
            "on (only nested KVM was seen logging them on every restore)",
            None
        )
    );

    let mut f = azure_amd();
    f.kvm_report_ignored_msrs = Some(false);
    let c = get(&linux_report(&f, installed()), "kvm_msr_reports").clone();
    assert_eq!((c.status, c.summary.as_str(), c.fix), (Status::Pass, "off", None));
    assert!(c.detail.unwrap().ends_with(" = N"));

    f.kvm_report_ignored_msrs = None;
    let c = get(&linux_report(&f, installed()), "kvm_msr_reports").clone();
    assert_eq!(
        (c.status, c.summary.as_str()),
        (Status::Skip, "unknown: the kvm module parameter isn't readable")
    );
    assert!(c.detail.unwrap().ends_with(" = unreadable"));

    let r = linux_report(&arm(Some("microsoft"), None, None), installed());
    assert!(
        r.checks.iter().all(|c| c.id != "kvm_msr_reports"),
        "{:?}",
        r.checks
    );
}

#[test]
fn report_json_shape() {
    let v = serde_json::to_value(linux_report(&azure_amd(), installed())).unwrap();
    let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "assets",
            "backend",
            "checks",
            "facts",
            "host",
            "macos",
            "memory_backing",
            "ok",
            "schema",
            "version"
        ]
    );
    assert_eq!(v["host"]["env"], "hyperv-nested");
    assert_eq!(v["backend"], "firecracker");
    assert_eq!(v["memory_backing"]["mode"], "hugetlb-2m");
    assert_eq!(
        v["checks"][0],
        serde_json::json!({"id": "kvm", "title": "KVM", "status": "pass", "summary": "/dev/kvm is usable (API 12)"})
    );
    assert_eq!(v["facts"]["cpuid"]["signature"], "Microsoft Hv");
    let back: DoctorReport = serde_json::from_value(v).unwrap();
    assert!(back.ok);
}

#[test]
fn what_propel_needs_of_a_mac() {
    let facts = |chip: &str, os: &str| MacFacts {
        chip: Some(chip.into()),
        macos_version: Some(os.into()),
    };
    let assets = |state| AssetsStatus {
        state,
        provider: crate::assets::ProviderKind::LocalBuild,
        expected: None,
        installed: None,
        summary: "the assets".into(),
        detail: None,
    };
    let own = crate::tool::Source::Own {
        version: "1.2-3".into(),
        dir: "/h/runtime/e2fsprogs/1.2-3".into(),
    };
    let disk = |free: u64, total: u64| {
        Some(crate::snapshots::hot::FsSpace {
            free: free << 30,
            total: total << 30,
        })
    };
    let good = macos_report(
        &facts("Apple M1", "15.0"),
        true,
        Some(&own),
        None,
        disk(100, 1000),
        assets(AssetsState::Installed),
    );
    assert_eq!(good.backend, Some(propel_proto::api::BackendId::Hvf));
    assert!(good.failure().is_none() && good.macos.is_some());
    assert!(good.checks.iter().all(|c| c.status == Status::Pass), "{good:?}");
    assert_eq!(serde_json::to_value(&good.host).unwrap()["os"], "macos");
    // The CLI's own rows count like these.
    let mut more = good.clone();
    more.extend(vec![Check::new("x", "X", Status::Warn, "x").fix("y")]);
    assert!(more.ok);
    more.extend(vec![
        Check::new("daemon", "Daemon", Status::Fail, "y").detail("z"),
    ]);
    assert!(!more.ok);
    assert_eq!(get(&more, "daemon").detail.as_deref(), Some("z"));
    // It says whose e2fsprogs those are, and where.
    let homebrew = crate::tool::Source::Installed("/opt/e2/sbin".into());
    let had = crate::assets::installed::InstalledE2fsprogs {
        version: "1.2-3".into(),
        sha256: crate::digest::Sha256Hex([1; 32]),
        programs: Vec::new(),
        missing: None,
    };
    let unhad = crate::assets::installed::InstalledE2fsprogs {
        missing: Some("download of https://x failed: HTTP 404".into()),
        ..had.clone()
    };
    for (s, summary, dir) in [
        (&own, "Propel's own (1.2-3)", "/h/runtime/e2fsprogs/1.2-3"),
        (&homebrew, "the installed ones (/opt/e2/sbin)", "/opt/e2/sbin"),
    ] {
        let r = macos_report(
            &facts("Apple M1", "15.0"),
            true,
            Some(s),
            Some(&had),
            None,
            assets(AssetsState::Installed),
        );
        let row = r.checks.iter().find(|c| c.id == "e2fsprogs").unwrap();
        assert_eq!(
            (row.status, row.summary.as_str(), row.detail.as_deref()),
            (Status::Pass, summary, Some(dir))
        );
    }
    // Others in their place, because those couldn't be had: that `setup` tries again.
    let r = macos_report(
        &facts("Apple M1", "15.0"),
        true,
        Some(&homebrew),
        Some(&unhad),
        None,
        assets(AssetsState::Installed),
    );
    let row = r.checks.iter().find(|c| c.id == "e2fsprogs").unwrap();
    assert_eq!((row.status, row.fix.as_deref()), (Status::Warn, Some(MAC_SETUP)));
    assert_eq!(
        row.summary,
        "the installed ones (/opt/e2/sbin), not Propel's own 1.2-3: download of https://x failed: HTTP 404"
    );
    assert!(r.failure().is_none());
    // Everything that can be missing, each with its remedy.
    let bad = macos_report(
        &facts("Intel(R) Core(TM) i9", "14.7"),
        false,
        None,
        Some(&unhad),
        disk(13, 1000),
        assets(AssetsState::Missing),
    );
    for (id, status, says, fix) in [
        ("apple_silicon", Status::Fail, "needs Apple silicon", "Linux host"),
        (
            "macos",
            Status::Fail,
            "14.7: Propel needs macOS 15",
            "update macOS",
        ),
        ("hypervisor", Status::Fail, "runs no virtual machines", "hosts it"),
        ("e2fsprogs", Status::Fail, "none", MAC_SETUP),
        ("assets", Status::Fail, "not installed", MAC_SETUP),
    ] {
        let c = bad.checks.iter().find(|c| c.id == id).unwrap();
        assert_eq!(c.status, status, "{id}");
        assert!(c.summary.contains(says), "{id}: {}", c.summary);
        assert!(c.fix.as_deref().unwrap().contains(fix), "{id}: {:?}", c.fix);
    }
    let disk = bad.checks.iter().find(|c| c.id == "disk").unwrap();
    assert_eq!(disk.status, Status::Warn);
    assert!(disk.summary.starts_with("13 GiB free"), "{}", disk.summary);
    assert!(bad.failure().is_some());
    let unknown = macos_report(
        &MacFacts::default(),
        true,
        None,
        None,
        None,
        assets(AssetsState::Missing),
    );
    assert!(unknown.checks.iter().all(|c| c.id != "disk"));
    assert!(unknown.checks[1].summary.contains("unknown version"));
    // What fails there is what `serve` refuses, in the same words.
    require_mac(&facts("Apple M1", "15.0"), true).unwrap();
    for (m, vms, id) in [
        (facts("Intel(R) Core(TM) i9", "15.0"), true, "apple_silicon"),
        (facts("Apple M1", "14.7"), true, "macos"),
        (facts("Apple M1", "15.0"), false, "hypervisor"),
    ] {
        let e = require_mac(&m, vms).unwrap_err();
        let row = macos_report(&m, vms, Some(&own), None, None, assets(AssetsState::Installed));
        let row = row.checks.iter().find(|c| c.id == id).unwrap();
        let crate::PropelError::EnvUnsupported { message, remedy } = e else {
            panic!("{e}");
        };
        assert_eq!((message, remedy), (row.summary.clone(), row.fix.clone()));
    }
}

#[test]
fn assets_status_evaluation() {
    let d = tempfile::tempdir().unwrap();
    let store = AssetStore::new(d.path());
    let lock = AssetLock::embedded();
    let payload = || Ok(crate::assets::tests::payload());
    let s = AssetsStatus::evaluate(&store, &lock, Arch::X86_64, payload());
    assert_eq!((s.state, s.installed), (AssetsState::Missing, None));
    let dev = AssetsStatus::evaluate(
        &store,
        &lock,
        Arch::X86_64,
        Err(PropelError::Internal("stub".into())),
    );
    assert_eq!((dev.state, dev.expected), (AssetsState::DevBuild, None));

    crate::assets::tests::installed(&store).write(&store).unwrap();
    let s = AssetsStatus::evaluate(&store, &lock, Arch::X86_64, payload());
    assert_eq!(s.state, AssetsState::Installed);
    assert_eq!(s.expected, s.installed);
    assert!(s.summary.starts_with("installed: Firecracker 1.18.0"));
    let s = AssetsStatus::evaluate(&store, &lock, Arch::Aarch64, payload());
    assert_eq!(s.state, AssetsState::Outdated);
    assert!(s.detail.unwrap().contains("differ"));
}

fn win(version: Option<&str>, arch: &str, wsl_exe: bool, wsl: Option<&str>) -> DoctorReport {
    windows_report(&crate::windows::WinFacts {
        windows_version: version.map(str::to_owned),
        arch: arch.into(),
        native_arch: None,
        wsl_exe,
        wsl: wsl.map(str::to_owned),
    })
}

#[test]
fn windows_requirements() {
    let r = win(
        Some("10.0.26100.2605"),
        "x86_64",
        true,
        Some("WSL version: 2.3.26.0"),
    );
    assert_eq!(
        r.checks
            .iter()
            .map(|c| (c.id.as_str(), c.status))
            .collect::<Vec<_>>(),
        [
            ("windows", Status::Pass),
            ("x86_64", Status::Pass),
            ("wsl", Status::Pass)
        ]
    );
    assert!(r.failure().is_none());
    let host = serde_json::to_value(&r.host).unwrap();
    assert_eq!(
        (host["os"].as_str(), host["kernel"].as_str()),
        (Some("windows"), Some("10.0.26100.2605"))
    );
    assert_eq!(Os::Windows.as_str(), "windows");
    // Windows 10 with WSL2: gVisor only, a warning.
    let r = win(
        Some("10.0.19045.5247"),
        "x86_64",
        true,
        Some("WSL version: 2.3.26.0"),
    );
    assert_eq!(status_of(&r, "windows"), Status::Warn);
    assert!(r.failure().is_none());
    // Windows on Arm: an x86_64 propel-engine.exe runs emulated, but WSL2 there is arm64.
    let f = crate::windows::WinFacts {
        windows_version: Some("10.0.26100.2605".into()),
        arch: "x86_64".into(),
        native_arch: Some("aarch64".into()),
        wsl_exe: true,
        wsl: Some("WSL version: 2.3.26.0".into()),
    };
    let r = windows_report(&f);
    assert_eq!(status_of(&r, "x86_64"), Status::Fail);
    assert!(
        r.checks.iter().any(|c| c.summary.contains("Windows on aarch64")),
        "{:?}",
        r.checks
    );
    let r = windows_report(&crate::windows::WinFacts {
        native_arch: Some("x86_64".into()),
        ..f
    });
    assert_eq!(status_of(&r, "x86_64"), Status::Pass);
    // Too old, unknown, ARM, an old or unreadable WSL, none at all.
    for (v, arch, exe, wsl, id, fix) in [
        (
            Some("10.0.17763.1"),
            "x86_64",
            true,
            Some("WSL version: 2.3.26.0"),
            "windows",
            "Windows Update",
        ),
        (
            None,
            "x86_64",
            true,
            Some("WSL version: 2.3.26.0"),
            "windows",
            "Windows Update",
        ),
        (
            Some("10.0.26100.1"),
            "aarch64",
            true,
            Some("WSL version: 2.3.26.0"),
            "x86_64",
            "x86_64 Windows PC",
        ),
        (
            Some("10.0.26100.1"),
            "x86_64",
            true,
            Some("WSL version: 1.2.5.0"),
            "wsl",
            "wsl --update",
        ),
        (
            Some("10.0.26100.1"),
            "x86_64",
            true,
            Some("garbled"),
            "wsl",
            "wsl --update",
        ),
        (
            Some("10.0.26100.1"),
            "x86_64",
            true,
            None,
            "wsl",
            "wsl --install --no-distribution",
        ),
        (
            Some("10.0.26100.1"),
            "x86_64",
            false,
            None,
            "wsl",
            "wsl --install --no-distribution",
        ),
    ] {
        let r = win(v, arch, exe, wsl);
        assert_eq!(status_of(&r, id), Status::Fail, "{id}: {:?}", r.checks);
        let c = r.checks.iter().find(|c| c.id == id).unwrap();
        assert!(c.fix.as_deref().unwrap_or_default().contains(fix), "{c:?}");
        assert!(r.failure().is_some());
    }
}
