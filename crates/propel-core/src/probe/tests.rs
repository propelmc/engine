use super::*;

/// CPUID 0x40000004 EAX values read on real private-repo `ubuntu-latest` runners (runner-probe
/// T1 run, `docs/m0-notes.md`): AMD EPYC 7763/9V74 and Intel Xeon 8370C on Azure.
const AZURE_AMD_EAX: u32 = 0x0014_0c2c;
const AZURE_INTEL_EAX: u32 = 0x001e_4e24;
/// `ubuntu-latest` on AMD EPYC 9V45, read by `m1-verify.yml` (2026-12-09); dmesg agreed.
const AZURE_EPYC_9V45_EAX: u32 = 0x009c_0e24;

pub(crate) fn facts(arch: Arch) -> HostFacts {
    HostFacts {
        arch,
        kernel_release: "7.0.0-1020-azure".into(),
        kernel_version: "#20-Ubuntu SMP".into(),
        cpu_model: Some("AMD EPYC 7763 64-Core Processor".into()),
        is_root: true,
        kvm: KvmFacts {
            access: KvmAccess::Ok,
            api_version: Some(12),
            missing_extensions: vec![],
        },
        cpuid: None,
        dmi: DmiFacts::default(),
        detect_virt: None,
        hugetlb: HugetlbFacts {
            fs_listed: true,
            sysfs_2m: true,
            nr_hugepages: Some(0),
            free_hugepages: Some(0),
            trial: Some(HugepageTrial {
                baseline: 0,
                surplus: 0,
                free_before: 0,
                requested: 2112,
                granted: 2112,
                free_after: 2112,
                restored: true,
                reclaimed: false,
            }),
            trial_error: None,
            propel_hot_pages: None,
        },
        uffd: UffdFacts::Ok { features: 0x1ff },
        thp: Some("always [madvise] never".into()),
        thp_size: None,
        thp_aligned: None,
        thp_collapse: None,
        thp_shmem: None,
        dmesg_remote_tlb_flush: None,
        kvm_report_ignored_msrs: None,
        compaction_paused_from: None,
    }
}

pub(crate) fn azure_amd() -> HostFacts {
    HostFacts {
        cpuid: Some(CpuidFacts {
            hypervisor_bit: true,
            signature: Some("Microsoft Hv".into()),
            max_leaf: Some(0x4000_000c),
            hyperv_recommendations_eax: Some(AZURE_AMD_EAX),
        }),
        dmi: DmiFacts {
            sys_vendor: Some("Microsoft Corporation".into()),
            product_name: Some("Virtual Machine".into()),
        },
        detect_virt: Some("microsoft".into()),
        dmesg_remote_tlb_flush: Some(true),
        // The kernel's default, which a fresh runner has before `propel-engine setup`.
        kvm_report_ignored_msrs: Some(true),
        ..facts(Arch::X86_64)
    }
}

pub(crate) fn aws_intel() -> HostFacts {
    HostFacts {
        kernel_release: "7.0.0-1018-aws".into(),
        cpu_model: Some("Intel(R) Xeon(R) 6975P-C".into()),
        cpuid: Some(CpuidFacts {
            hypervisor_bit: true,
            signature: Some("KVMKVMKVM".into()),
            max_leaf: Some(0x4000_0001),
            hyperv_recommendations_eax: None,
        }),
        dmi: DmiFacts {
            sys_vendor: Some("Amazon EC2".into()),
            product_name: Some("m8i.xlarge".into()),
        },
        detect_virt: Some("amazon".into()),
        kvm_report_ignored_msrs: Some(true),
        ..facts(Arch::X86_64)
    }
}

fn x86(sig: Option<&str>, hv_bit: bool, vendor: Option<&str>, eax: Option<u32>) -> HostFacts {
    HostFacts {
        cpuid: Some(CpuidFacts {
            hypervisor_bit: hv_bit,
            signature: sig.map(str::to_owned),
            max_leaf: Some(0x4000_000c),
            hyperv_recommendations_eax: eax,
        }),
        dmi: DmiFacts {
            sys_vendor: vendor.map(str::to_owned),
            product_name: None,
        },
        ..facts(Arch::X86_64)
    }
}

pub(crate) fn arm(virt: Option<&str>, vendor: Option<&str>, product: Option<&str>) -> HostFacts {
    HostFacts {
        detect_virt: virt.map(str::to_owned),
        dmi: DmiFacts {
            sys_vendor: vendor.map(str::to_owned),
            product_name: product.map(str::to_owned),
        },
        ..facts(Arch::Aarch64)
    }
}

/// A machine of its own that can put tmpfs files into 2 MiB pages, as kernels are by default.
pub(crate) fn bare_metal() -> HostFacts {
    HostFacts {
        kernel_release: "7.0.0-14-generic".into(),
        cpuid: Some(CpuidFacts {
            hypervisor_bit: false,
            signature: None,
            max_leaf: None,
            hyperv_recommendations_eax: None,
        }),
        dmi: DmiFacts {
            sys_vendor: Some("Supermicro".into()),
            product_name: Some("Super Server".into()),
        },
        detect_virt: Some("none".into()),
        thp_size: Some(2 << 20),
        thp_aligned: Some(true),
        thp_collapse: Some(true),
        thp_shmem: Some("always within_size advise [never] deny force".into()),
        ..facts(Arch::X86_64)
    }
}

#[test]
fn classifies_the_real_runner_shapes() {
    let c = classify(&azure_amd());
    assert_eq!(c.env, EnvClass::HypervNested);
    assert!(c.corroborated);
    assert_eq!(c.hyperv_remote_tlb_flush, Some(true));
    assert_eq!(
        c.evidence,
        "CPUID hypervisor \"Microsoft Hv\", DMI \"Microsoft Corporation\""
    );

    let intel = x86(
        Some("Microsoft Hv"),
        true,
        Some("Microsoft Corporation"),
        Some(AZURE_INTEL_EAX),
    );
    assert_eq!(classify(&intel).hyperv_remote_tlb_flush, Some(true));
    let epyc = x86(
        Some("Microsoft Hv"),
        true,
        Some("Microsoft Corporation"),
        Some(AZURE_EPYC_9V45_EAX),
    );
    assert_eq!(classify(&epyc).hyperv_remote_tlb_flush, Some(true));

    let c = classify(&aws_intel());
    assert_eq!(c.env, EnvClass::KvmNested);
    assert!(c.corroborated);
    assert_eq!(c.hyperv_remote_tlb_flush, None);
}

type X86Case = (
    Option<&'static str>,
    bool,
    Option<&'static str>,
    Option<u32>,
    EnvClass,
    bool,
    Option<bool>,
);

#[test]
fn x86_classification_table() {
    use EnvClass::*;
    let cases: &[X86Case] = &[
        // sig, hypervisor bit, DMI vendor, hv eax → env, corroborated, remote tlb flush
        (None, false, Some("Dell Inc."), None, BareMetal, true, None),
        (Some("Microsoft Hv"), false, None, None, BareMetal, true, None),
        (
            Some("Microsoft Hv"),
            true,
            Some("Microsoft Corporation"),
            Some(0),
            HypervNested,
            true,
            Some(false),
        ),
        (
            Some("Microsoft Hv"),
            true,
            Some("Microsoft Corporation"),
            None,
            HypervNested,
            true,
            None,
        ),
        // KVM exposing Hyper-V enlightenments (QEMU hv_* flags): Hyper-V-shaped, flagged.
        (
            Some("Microsoft Hv"),
            true,
            Some("QEMU"),
            Some(AZURE_AMD_EAX),
            HypervNested,
            false,
            Some(true),
        ),
        (
            Some("Microsoft Hv"),
            true,
            None,
            Some(AZURE_AMD_EAX),
            HypervNested,
            true,
            Some(true),
        ),
        (
            Some("KVMKVMKVM"),
            true,
            Some("Google"),
            None,
            KvmNested,
            true,
            None,
        ),
        (Some("KVMKVMKVM"), true, Some("QEMU"), None, KvmNested, true, None),
        (
            Some("KVMKVMKVM"),
            true,
            Some("Microsoft Corporation"),
            None,
            KvmNested,
            false,
            None,
        ),
        (Some("KVMKVMKVM"), true, Some(""), None, KvmNested, true, None),
        (
            Some("VMwareVMware"),
            true,
            Some("VMware, Inc."),
            None,
            OtherNested,
            true,
            None,
        ),
        (Some("XenVMMXenVMM"), true, None, None, OtherNested, true, None),
        (None, true, None, None, OtherNested, true, None),
    ];
    for (sig, bit, vendor, eax, env, corroborated, tlb) in cases {
        let c = classify(&x86(*sig, *bit, *vendor, *eax));
        assert_eq!(
            (c.env, c.corroborated, c.hyperv_remote_tlb_flush),
            (*env, *corroborated, *tlb),
            "{sig:?} bit={bit} {vendor:?} {eax:?}"
        );
    }
    // No CPUID facts at all reads as bare metal.
    let none = HostFacts {
        cpuid: None,
        ..facts(Arch::X86_64)
    };
    assert_eq!(classify(&none).env, BareMetal);
}

/// A CPU that says nothing of a hypervisor is bare metal, unless systemd finds a VM.
#[test]
fn a_hidden_hypervisor_is_found() {
    use EnvClass::*;
    let at = |virt: Option<&str>, product: &str| {
        let mut f = bare_metal();
        f.detect_virt = virt.map(str::to_owned);
        f.dmi.product_name = Some(product.into());
        classify(&f)
    };
    for (virt, product, env) in [
        // Without systemd nobody says so either way.
        (None, "Super Server", BareMetal),
        (Some(""), "Super Server", BareMetal),
        (Some("none\n"), "Super Server", BareMetal),
        (Some("qemu\n"), "Standard PC", KvmNested),
        (Some("kvm"), "Standard PC", KvmNested),
        (Some("microsoft"), "Virtual Machine", HypervNested),
        (Some("vmware"), "VMware7,1", OtherNested),
        (Some("amazon"), "m7i.large", KvmNested),
        // EC2's own bare metal, which systemd before 252 takes for a VM.
        (Some("amazon"), "c5.metal", BareMetal),
        (Some("amazon"), "m7i.metal-24xl", BareMetal),
    ] {
        assert_eq!(at(virt, product).env, env, "{virt:?} {product}");
    }
    assert_eq!(
        at(Some("qemu"), "Standard PC").evidence,
        "CPUID hypervisor bit clear, DMI \"Supermicro\", but systemd-detect-virt says \"qemu\""
    );
}

#[test]
fn arm_classification_table() {
    use EnvClass::*;
    type ArmCase = (
        Option<&'static str>,
        Option<&'static str>,
        Option<&'static str>,
        EnvClass,
    );
    let cases: &[ArmCase] = &[
        (Some("apple"), None, None, AppleVzNested),
        (Some("vm-other"), Some("Apple Inc."), None, AppleVzNested),
        (Some("none"), Some("Ampere"), None, BareMetal),
        (Some("none\n"), None, None, BareMetal),
        // GHA ubuntu-24.04-arm: Azure Neoverse-N2, no /dev/kvm.
        (Some("microsoft"), Some("Microsoft Corporation"), None, ArmNested),
        (Some("kvm"), Some("Amazon EC2"), Some("c7g.large"), ArmNested),
        (None, Some("Apple Inc."), None, AppleVzNested),
        // Apple vz: the DMI product alone is enough, even if systemd says something else.
        (
            Some("vm-other"),
            None,
            Some("Apple Virtualization Generic Platform"),
            AppleVzNested,
        ),
        (
            None,
            Some(""),
            Some("Apple Virtualization Generic Platform"),
            AppleVzNested,
        ),
        (None, Some("Amazon EC2"), Some("c7g.metal"), BareMetal),
        (None, Some("Amazon EC2"), Some("m8g.metal-24xl"), BareMetal),
        (None, None, None, ArmNested),
    ];
    for (virt, vendor, product, env) in cases {
        let c = classify(&arm(*virt, *vendor, *product));
        assert_eq!(c.env, *env, "{virt:?} {vendor:?} {product:?}");
        assert_eq!(c.hyperv_remote_tlb_flush, None);
    }
    assert_eq!(
        classify(&arm(None, None, None)).evidence,
        "systemd-detect-virt \"unavailable\", DMI \"unknown\""
    );
}

#[test]
fn env_class_names_are_the_wire_strings() {
    use EnvClass::*;
    for (e, s) in [
        (BareMetal, "bare-metal"),
        (HypervNested, "hyperv-nested"),
        (KvmNested, "kvm-nested"),
        (OtherNested, "other-nested"),
        (AppleVzNested, "apple-vz-nested"),
        (ArmNested, "arm-nested"),
    ] {
        assert_eq!(e.as_str(), s);
        assert_eq!(e.to_string(), s);
        assert_eq!(serde_json::to_value(e).unwrap(), serde_json::json!(s));
        assert_eq!(
            serde_json::from_value::<EnvClass>(serde_json::json!(s)).unwrap(),
            e
        );
    }
}

#[test]
fn cpuid_signatures_decode_from_registers() {
    // EBX, ECX, EDX of leaf 0x40000000 as the hardware returns them.
    assert_eq!(
        cpuid_signature(0x7263_694d, 0x666f_736f, 0x7648_2074),
        "Microsoft Hv"
    );
    assert_eq!(
        cpuid_signature(0x4b4d_564b, 0x564b_4d56, 0x0000_004d),
        "KVMKVMKVM"
    );
    assert_eq!(cpuid_signature(0, 0, 0), "");
}

#[test]
fn sysfs_and_procfs_parsers() {
    assert_eq!(sysfs_choice("always [madvise] never"), Some("madvise"));
    assert_eq!(sysfs_choice("[always] madvise never\n"), Some("always"));
    assert_eq!(sysfs_choice("always madvise never"), None);
    assert_eq!(sysfs_choice("[unterminated"), None);

    let meminfo = "MemTotal:        8122092 kB\nHugePages_Total:    3496\nHugePages_Free:     3496\nHugepagesize:       2048 kB\n";
    assert_eq!(meminfo_value(meminfo, "HugePages_Total"), Some(3496));
    assert_eq!(meminfo_value(meminfo, "MemTotal"), Some(8_122_092));
    assert_eq!(meminfo_value(meminfo, "Nope"), None);
    assert_eq!(meminfo_value("Broken: x\n", "Broken"), None);

    let x86 = "processor\t: 0\nvendor_id\t: AuthenticAMD\nmodel name\t: AMD EPYC 7763 64-Core Processor\n";
    assert_eq!(cpu_model(x86).as_deref(), Some("AMD EPYC 7763 64-Core Processor"));
    let arm = "processor\t: 0\nBogoMIPS\t: 2000.00\nCPU implementer\t: 0x41\nCPU part\t: 0xd49\n";
    assert_eq!(
        cpu_model(arm).as_deref(),
        Some("arm64 implementer 0x41 part 0xd49")
    );
    assert_eq!(cpu_model("model name\t: \n"), None);
    assert_eq!(cpu_model(""), None);
}

#[test]
fn kvm_verdicts() {
    let usable = facts(Arch::X86_64);
    assert_eq!(kvm_verdict(&usable, None), KvmVerdict::Usable);
    let with = |kvm: KvmFacts, is_root: bool| HostFacts {
        kvm,
        is_root,
        ..facts(Arch::X86_64)
    };
    let denied = KvmFacts {
        access: KvmAccess::PermissionDenied,
        ..usable.kvm.clone()
    };
    assert_eq!(
        kvm_verdict(&with(denied.clone(), false), None),
        KvmVerdict::RootOnly
    );
    let unusable = |f: &HostFacts, env| match kvm_verdict(f, env) {
        KvmVerdict::Unusable { summary, fix } => (summary, fix),
        v => panic!("{v:?}"),
    };
    assert_eq!(
        unusable(&with(denied, true), None).0,
        "/dev/kvm can't be opened even as root"
    );
    let (summary, fix) = unusable(&with(KvmFacts::missing(), true), Some(EnvClass::BareMetal));
    assert_eq!(summary, "no /dev/kvm on this host");
    assert!(fix.unwrap().contains("VT-x"));
    let fix = unusable(&with(KvmFacts::missing(), true), Some(EnvClass::KvmNested)).1;
    assert!(fix.unwrap().contains("nested virtualization"));
    let arm64 = HostFacts {
        kvm: KvmFacts::missing(),
        ..facts(Arch::Aarch64)
    };
    assert!(unusable(&arm64, None).1.unwrap().contains("gVisor"));
    let old_api = KvmFacts {
        api_version: Some(11),
        ..usable.kvm.clone()
    };
    assert_eq!(
        unusable(&with(old_api, true), None),
        ("KVM API version Some(11), need 12".into(), None)
    );
    let missing_cap = KvmFacts {
        missing_extensions: vec!["KVM_CAP_IRQFD".into()],
        ..usable.kvm.clone()
    };
    assert_eq!(
        unusable(&with(missing_cap, true), None).0,
        "KVM lacks what Firecracker needs: KVM_CAP_IRQFD"
    );
}

#[test]
fn facts_round_trip_through_json() {
    // The fake-probe hook (`PROPEL_FAKE_PROBE`) feeds HostFacts back in as JSON.
    for f in [
        azure_amd(),
        aws_intel(),
        arm(Some("apple"), None, None),
        bare_metal(),
    ] {
        let v = serde_json::to_value(&f).unwrap();
        assert_eq!(serde_json::from_value::<HostFacts>(v).unwrap(), f);
    }
    let k = serde_json::to_value(KvmAccess::Error {
        message: "EIO".into(),
    })
    .unwrap();
    assert_eq!(k, serde_json::json!({"status": "error", "message": "EIO"}));
    let u = serde_json::to_value(UffdFacts::Denied {
        message: "EPERM".into(),
    })
    .unwrap();
    assert_eq!(u, serde_json::json!({"status": "denied", "message": "EPERM"}));
}

/// Facts serialised before `kvm_report_ignored_msrs` existed (older `PROPEL_FAKE_PROBE` files)
/// still parse, as "unknown".
#[test]
fn facts_without_the_msr_report_parameter_parse_as_unknown() {
    let f = azure_amd();
    let mut v = serde_json::to_value(&f).unwrap();
    assert_eq!(v["kvm_report_ignored_msrs"], true);
    v.as_object_mut().unwrap().remove("kvm_report_ignored_msrs");
    let back: HostFacts = serde_json::from_value(v).unwrap();
    assert_eq!(back.kvm_report_ignored_msrs, None);
    assert_eq!(
        back,
        HostFacts {
            kvm_report_ignored_msrs: None,
            ..f
        }
    );
}

/// So do those from before `thp_shmem`: a kernel nobody asked puts no tmpfs file into 2 MiB pages.
#[test]
fn facts_without_the_tmpfs_setting_parse_as_unknown() {
    let f = bare_metal();
    let mut v = serde_json::to_value(&f).unwrap();
    assert_eq!(v["thp_shmem"], "always within_size advise [never] deny force");
    v.as_object_mut().unwrap().remove("thp_shmem");
    let back: HostFacts = serde_json::from_value(v).unwrap();
    assert_eq!(back, HostFacts { thp_shmem: None, ..f });
    assert!(!crate::backing::tmpfs_huge(&back));
}

#[test]
fn kernel_bool_reads_sysfs_booleans() {
    for (raw, want) in [
        ("Y\n", Some(true)),
        ("y", Some(true)),
        ("1\n", Some(true)),
        ("N\n", Some(false)),
        ("n", Some(false)),
        ("0", Some(false)),
        ("", None),
        ("yes", None),
    ] {
        assert_eq!(kernel_bool(raw), want, "{raw:?}");
    }
}

/// The `PROPEL_FAKE_PROBE` files (spec §7.2 IT-12) the CLI tests and the M1 workflow feed to
/// `propel`: these fixtures, serialised. `PROPEL_UPDATE_GOLDEN=1` rewrites them.
#[test]
fn fake_probe_files_match_the_fixtures() {
    let dir = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden/fake-probe"));
    let mut vz = arm(Some("apple"), Some("Apple Inc."), None);
    vz.kernel_release = "6.8.0-60-generic".into();
    vz.cpu_model = None;
    vz.thp = Some("[always] madvise never".into());
    let cases = [
        ("azure-hyperv-nested.json", azure_amd()),
        ("aws-kvm-nested.json", aws_intel()),
        ("apple-vz-nested.json", vz),
        ("bare-metal.json", bare_metal()),
    ];
    for (name, f) in cases {
        let want = format!(
            "{}\n",
            serde_json::to_string_pretty(&serde_json::json!({ "linux": f })).unwrap()
        );
        let path = dir.join(name);
        if std::env::var_os("PROPEL_UPDATE_GOLDEN").is_some() {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(&path, &want).unwrap();
        }
        let got = std::fs::read_to_string(&path).unwrap_or_default();
        assert_eq!(got, want, "{name} is stale: rerun with PROPEL_UPDATE_GOLDEN=1");
    }
}

#[test]
fn wsl_is_told_by_its_kernel() {
    assert!(is_wsl("5.15.167.4-microsoft-standard-WSL2"));
    assert!(is_wsl("4.4.0-19041-Microsoft"));
    assert!(!is_wsl("7.0.0-1020-azure"));
}
