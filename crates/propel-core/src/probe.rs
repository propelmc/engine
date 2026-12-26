//! Host probe and environment classification (spec §6.1).
//!
//! [`HostFacts`] is everything `propel-engine doctor` and the daemon learn about the host: raw
//! values only, gathered by [`collect`] (Linux) with no lasting side effects. Everything derived
//! from them — the environment class, whether KVM is usable, whether hugetlbfs can hold the default
//! working set — is a pure function of the facts, so it is tested from tables of captured runner
//! values instead of from whatever host the tests run on.

use crate::manifest::Arch;
use serde::{Deserialize, Serialize};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{CollectOptions, collect, env};

pub use propel_proto::api::EnvClass;

/// Opening `/dev/kvm` read-write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum KvmAccess {
    Ok,
    Missing,
    PermissionDenied,
    Error { message: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KvmFacts {
    pub access: KvmAccess,
    /// `KVM_GET_API_VERSION`; KVM has answered 12 since Linux 2.6.22.
    pub api_version: Option<i32>,
    /// Extensions Firecracker requires that `KVM_CHECK_EXTENSION` reported absent.
    pub missing_extensions: Vec<String>,
}

impl KvmFacts {
    pub fn missing() -> Self {
        KvmFacts {
            access: KvmAccess::Missing,
            api_version: None,
            missing_extensions: vec![],
        }
    }
}

/// The KVM API version every Linux since 2.6.22 reports.
pub const KVM_API_VERSION: i32 = 12;

/// x86 CPUID values that classify the hypervisor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuidFacts {
    /// CPUID.1:ECX[31].
    pub hypervisor_bit: bool,
    /// CPUID 0x40000000 EBX‖ECX‖EDX, trailing NULs trimmed (`"Microsoft Hv"`, `"KVMKVMKVM"`).
    pub signature: Option<String>,
    /// CPUID 0x40000000 EAX: the highest hypervisor leaf.
    pub max_leaf: Option<u32>,
    /// Hyper-V CPUID 0x40000004 EAX (implementation recommendations), when the signature is Hyper-V.
    pub hyperv_recommendations_eax: Option<u32>,
}

/// Hyper-V `HV_X64_REMOTE_TLB_FLUSH_RECOMMENDED`: CPUID 0x40000004 EAX bit 2. When set, a guest
/// hypervisor's remote TLB flushes become hypercalls, the trigger of the [CF] 10–44 s stall on 4 KiB
/// CoW memory.
pub const HYPERV_REMOTE_TLB_FLUSH_BIT: u32 = 1 << 2;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DmiFacts {
    pub sys_vendor: Option<String>,
    pub product_name: Option<String>,
}

/// The 2 MiB pool's sysfs directory.
pub const HUGEPAGES_2M_SYSFS: &str = "/sys/kernel/mm/hugepages/hugepages-2048kB";

/// The kernel's setting for tmpfs files in 2 MiB pages. What a tmpfs is mounted with decides, unless
/// this says `deny` (none at all) or `force`.
pub const THP_SHMEM_SYSFS: &str = "/sys/kernel/mm/transparent_hugepage/shmem_enabled";

/// One trial grow of the 2 MiB pool, restored afterwards. Pages someone else already holds
/// (`baseline − free_before`) stay theirs: the pool is grown to `in use + need`, and what counts
/// is how many pages are free at the peak.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HugepageTrial {
    pub baseline: u64,
    /// Pages of `baseline` that were surplus, in use since the pool shrank below them: the
    /// kernel's to free, so not restored ([`HugepageTrial::restores_to`]).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub surplus: u64,
    pub free_before: u64,
    /// The `nr_hugepages` written; `baseline` when enough pages were already free (no write).
    pub requested: u64,
    /// `nr_hugepages` read back after the write: the kernel grants what it can find.
    pub granted: u64,
    /// Free, unreserved pages at the peak: what Propel could use.
    pub free_after: u64,
    /// The pool was written back to [`HugepageTrial::restores_to`] (and read back equal).
    pub restored: bool,
    /// The grow fell short even after compacting memory (`/proc/sys/vm/compact_memory`), so the
    /// trial dropped the page cache too (`drop_caches`) and grew again: a host whose free memory
    /// is only fragmented (a rootfs just rebuilt) still counts what it can really give.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reclaimed: bool,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl HugepageTrial {
    /// The `nr_hugepages` to write to undo the trial.
    pub fn restores_to(&self) -> u64 {
        self.baseline.saturating_sub(self.surplus)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HugetlbFacts {
    /// `hugetlbfs` appears in `/proc/filesystems`.
    pub fs_listed: bool,
    /// `/sys/kernel/mm/hugepages/hugepages-2048kB/` exists.
    pub sysfs_2m: bool,
    pub nr_hugepages: Option<u64>,
    /// `free_hugepages − resv_hugepages`: pages a new mapping can take.
    pub free_hugepages: Option<u64>,
    /// `None` when not attempted (not root, or no 2 MiB pool).
    pub trial: Option<HugepageTrial>,
    /// The trial was attempted and failed: the pool's capacity is unknown.
    pub trial_error: Option<String>,
    /// Pages Propel's own hot snapshots hold in its hugetlbfs mount (`/run/propel/hugetlbfs`):
    /// allocated or reserved, so never in `free_hugepages`, yet Propel's to use (a restart with
    /// a hot snapshot in place must not count them against the host). `None`: not mounted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub propel_hot_pages: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum UffdFacts {
    /// `UFFDIO_API` succeeded; `features` is what the kernel read back.
    Ok {
        features: u64,
    },
    /// The syscall exists but this user may not use it (`unprivileged_userfaultfd=0`).
    Denied {
        message: String,
    },
    Unavailable {
        message: String,
    },
}

/// `UFFD_FEATURE_MISSING_HUGETLBFS`.
pub const UFFD_FEATURE_MISSING_HUGETLBFS: u64 = 1 << 4;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostFacts {
    pub arch: Arch,
    pub kernel_release: String,
    pub kernel_version: String,
    pub cpu_model: Option<String>,
    pub is_root: bool,
    pub kvm: KvmFacts,
    /// x86_64 only.
    pub cpuid: Option<CpuidFacts>,
    pub dmi: DmiFacts,
    /// `systemd-detect-virt --vm` (`none`, `microsoft`, `kvm`, `amazon`, `apple`, …).
    pub detect_virt: Option<String>,
    pub hugetlb: HugetlbFacts,
    pub uffd: UffdFacts,
    /// `/sys/kernel/mm/transparent_hugepage/enabled`, raw (`always [madvise] never`).
    pub thp: Option<String>,
    /// What a huge page is here, in bytes: 2 MiB, unless the kernel's pages aren't 4 KiB (aarch64);
    /// `None`: it has none, or this isn't known (an older probe's facts, too).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thp_size: Option<u64>,
    /// The kernel puts memory as large as a guest's on a 2 MiB boundary (Linux 6.7), without which KVM
    /// maps no huge page of it; `None`: not known (an older probe's facts, too).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thp_aligned: Option<bool>,
    /// It makes 2 MiB pages when asked to, whatever its setting (`MADV_COLLAPSE`, Linux 6.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thp_collapse: Option<bool>,
    /// [`THP_SHMEM_SYSFS`], raw (`always within_size advise [never] deny force`): whether files on a
    /// tmpfs can be in 2 MiB pages. `None`: the kernel has none for them (or an older probe's facts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thp_shmem: Option<String>,
    /// `dmesg` has "Using hypercall for remote TLB flush"; `None` when dmesg isn't readable.
    pub dmesg_remote_tlb_flush: Option<bool>,
    /// `kvm.report_ignored_msrs` (x86 KVM logs every ignored guest MSR access at KERN_ERR);
    /// `None` when the parameter is unreadable: the kvm module isn't loaded, or KVM isn't x86.
    #[serde(default)]
    pub kvm_report_ignored_msrs: Option<bool>,
    /// What `vm.compaction_proactiveness` was before the daemon set it to 0 for a guest that booted on small pages
    /// (`thp::tidying`); `None`: it hasn't.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_paused_from: Option<String>,
}

/// The classification and the evidence for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Classification {
    pub env: EnvClass,
    /// Plain-English evidence, e.g. `CPUID hypervisor "Microsoft Hv", DMI "Microsoft Corporation"`.
    pub evidence: String,
    /// The vendor names a hypervisor that DMI agrees with (`Microsoft` / `Amazon` / …), or DMI
    /// says nothing either way.
    pub corroborated: bool,
    /// The Hyper-V remote-TLB-flush recommendation bit; `None` when not under Hyper-V.
    pub hyperv_remote_tlb_flush: Option<bool>,
}

fn dmi_vendor_is(dmi: &DmiFacts, needles: &[&str]) -> Option<bool> {
    let v = dmi.sys_vendor.as_deref()?.to_ascii_lowercase();
    if v.is_empty() {
        return None;
    }
    Some(needles.iter().any(|n| v.contains(n)))
}

/// Whether a kernel release is WSL's (`5.15.167.4-microsoft-standard-WSL2`), as systemd tells it.
pub fn is_wsl(kernel_release: &str) -> bool {
    ["Microsoft", "microsoft", "WSL"]
        .iter()
        .any(|s| kernel_release.contains(s))
}

/// Classifies the host from its facts. Pure.
pub fn classify(f: &HostFacts) -> Classification {
    match f.arch {
        Arch::X86_64 => classify_x86(f.cpuid.as_ref(), f.detect_virt.as_deref(), &f.dmi),
        Arch::Aarch64 => classify_arm(f.detect_virt.as_deref(), &f.dmi),
    }
}

/// Whether the machine is one that EC2 rents out without a hypervisor (`c5.metal`, `m8g.metal-24xl`).
fn ec2_metal(dmi: &DmiFacts) -> bool {
    dmi.product_name.as_deref().is_some_and(|p| p.contains(".metal"))
}

/// The VM that `systemd-detect-virt` sees where the CPU says nothing of a hypervisor: some hide it.
fn hidden_vm<'a>(detect_virt: Option<&'a str>, dmi: &DmiFacts) -> Option<&'a str> {
    detect_virt
        .map(str::trim)
        .filter(|v| !v.is_empty() && *v != "none")
        // By the vendor alone, before systemd 252.
        .filter(|v| !(*v == "amazon" && ec2_metal(dmi)))
}

fn classify_x86(cpuid: Option<&CpuidFacts>, detect_virt: Option<&str>, dmi: &DmiFacts) -> Classification {
    let vendor = dmi.sys_vendor.as_deref().unwrap_or("unknown");
    let Some(c) = cpuid.filter(|c| c.hypervisor_bit) else {
        let vm = hidden_vm(detect_virt, dmi);
        let says = vm.map_or_else(String::new, |v| format!(", but systemd-detect-virt says {v:?}"));
        return Classification {
            env: match vm {
                None => EnvClass::BareMetal,
                Some("microsoft") => EnvClass::HypervNested,
                Some("kvm" | "qemu" | "amazon" | "google") => EnvClass::KvmNested,
                Some(_) => EnvClass::OtherNested,
            },
            evidence: format!("CPUID hypervisor bit clear, DMI {vendor:?}{says}"),
            corroborated: true,
            hyperv_remote_tlb_flush: None,
        };
    };
    let sig = c.signature.as_deref().unwrap_or("");
    let (env, dmi_says) = if sig == "Microsoft Hv" {
        (EnvClass::HypervNested, dmi_vendor_is(dmi, &["microsoft"]))
    } else if sig == "KVMKVMKVM" {
        (
            EnvClass::KvmNested,
            dmi_vendor_is(
                dmi,
                &[
                    "amazon",
                    "google",
                    "qemu",
                    "red hat",
                    "openstack",
                    "digitalocean",
                    "hetzner",
                ],
            ),
        )
    } else {
        (EnvClass::OtherNested, None)
    };
    let hyperv_remote_tlb_flush = (env == EnvClass::HypervNested)
        .then(|| {
            c.hyperv_recommendations_eax
                .map(|eax| eax & HYPERV_REMOTE_TLB_FLUSH_BIT != 0)
        })
        .flatten();
    Classification {
        env,
        evidence: format!("CPUID hypervisor {sig:?}, DMI {vendor:?}"),
        corroborated: dmi_says.unwrap_or(true),
        hyperv_remote_tlb_flush,
    }
}

fn classify_arm(detect_virt: Option<&str>, dmi: &DmiFacts) -> Classification {
    let vendor = dmi.sys_vendor.as_deref().unwrap_or("unknown");
    let virt = detect_virt.map(str::trim);
    // Apple Virtualization.framework guests: DMI `Apple Inc.` / `Apple Virtualization Generic
    // Platform`; systemd ≥ 251 reports `apple`.
    let apple_dmi = dmi_vendor_is(dmi, &["apple"]) == Some(true)
        || dmi
            .product_name
            .as_deref()
            .is_some_and(|p| p.starts_with("Apple Virtualization"));
    let env = match virt {
        Some("apple") => EnvClass::AppleVzNested,
        Some(_) if apple_dmi => EnvClass::AppleVzNested,
        Some("none") => EnvClass::BareMetal,
        Some(_) => EnvClass::ArmNested,
        None if apple_dmi => EnvClass::AppleVzNested,
        // No systemd-detect-virt: anything but EC2's bare metal is assumed nested, the conservative
        // answer for every backing rule.
        None if ec2_metal(dmi) => EnvClass::BareMetal,
        None => EnvClass::ArmNested,
    };
    Classification {
        env,
        evidence: format!(
            "systemd-detect-virt {:?}, DMI {vendor:?}",
            virt.unwrap_or("unavailable")
        ),
        corroborated: true,
        hyperv_remote_tlb_flush: None,
    }
}

/// The selected value of a sysfs choice file (`always [madvise] never` → `madvise`).
pub fn sysfs_choice(raw: &str) -> Option<&str> {
    let start = raw.find('[')? + 1;
    let end = start + raw[start..].find(']')?;
    Some(&raw[start..end])
}

/// A kernel boolean parameter as sysfs shows it (`Y` / `N`; `1` / `0` as written).
pub fn kernel_bool(raw: &str) -> Option<bool> {
    match raw.trim() {
        "Y" | "y" | "1" => Some(true),
        "N" | "n" | "0" => Some(false),
        _ => None,
    }
}

/// Whether KVM can run Firecracker here: opened read-write, API 12, nothing it needs missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KvmVerdict {
    Usable,
    /// `/dev/kvm` is root-only and this user isn't root: fine for the daemon, which runs as root.
    RootOnly,
    Unusable {
        summary: String,
        fix: Option<String>,
    },
}

/// The one KVM rule: `doctor` renders it, `setup` and the daemon refuse on [`KvmVerdict::Unusable`].
pub fn kvm_verdict(f: &HostFacts, env: Option<EnvClass>) -> KvmVerdict {
    let unusable = |summary: String, fix: Option<&str>| KvmVerdict::Unusable {
        summary,
        fix: fix.map(str::to_owned),
    };
    let k = &f.kvm;
    match &k.access {
        KvmAccess::Missing => {
            let fix = match (f.arch, env) {
                (Arch::Aarch64, _) => {
                    "this host has no KVM; Propel runs its gVisor backend here instead (`sudo propel-engine setup` installs it)"
                }
                (_, Some(EnvClass::BareMetal)) => {
                    "enable virtualization (Intel VT-x / AMD-V) in the firmware"
                }
                _ => "enable nested virtualization for this VM, or use a host with /dev/kvm",
            };
            unusable("no /dev/kvm on this host".into(), Some(fix))
        }
        KvmAccess::PermissionDenied if !f.is_root => KvmVerdict::RootOnly,
        KvmAccess::PermissionDenied => unusable(
            "/dev/kvm can't be opened even as root".into(),
            Some("check /dev/kvm permissions and SELinux/AppArmor policy"),
        ),
        KvmAccess::Error { message } => unusable(format!("opening /dev/kvm failed: {message}"), None),
        KvmAccess::Ok if k.api_version != Some(KVM_API_VERSION) => unusable(
            format!("KVM API version {:?}, need {KVM_API_VERSION}", k.api_version),
            None,
        ),
        KvmAccess::Ok if !k.missing_extensions.is_empty() => unusable(
            format!(
                "KVM lacks what Firecracker needs: {}",
                k.missing_extensions.join(", ")
            ),
            Some("use a newer host kernel"),
        ),
        KvmAccess::Ok => KvmVerdict::Usable,
    }
}

/// Splits a 12-byte CPUID vendor signature into text (trailing NULs trimmed).
pub fn cpuid_signature(ebx: u32, ecx: u32, edx: u32) -> String {
    let mut b = Vec::with_capacity(12);
    for r in [ebx, ecx, edx] {
        b.extend_from_slice(&r.to_le_bytes());
    }
    while b.last() == Some(&0) {
        b.pop();
    }
    String::from_utf8_lossy(&b).into_owned()
}

/// `HugePages_Total`-style `key: value` lookup in `/proc/meminfo`-shaped text.
pub fn meminfo_value(meminfo: &str, key: &str) -> Option<u64> {
    meminfo.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        (k.trim() == key).then(|| v.split_whitespace().next()?.parse().ok())?
    })
}

/// The `model name` (x86) or a `CPU implementer/part` summary (arm64) from `/proc/cpuinfo`.
pub fn cpu_model(cpuinfo: &str) -> Option<String> {
    let fields = crate::hostfp::cpuinfo_fields(cpuinfo);
    let field = |name: &str| fields.get(name).cloned();
    if let Some(m) = field("model name").filter(|m| !m.is_empty()) {
        return Some(m);
    }
    match (field("CPU implementer"), field("CPU part")) {
        (Some(i), Some(p)) => Some(format!("arm64 implementer {i} part {p}")),
        _ => None,
    }
}

#[cfg(test)]
pub(crate) mod tests;
