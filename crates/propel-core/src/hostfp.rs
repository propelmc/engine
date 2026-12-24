//! The current host's side of a snapshot fingerprint (spec §2.2–§2.3): the VMM binary, the host
//! kernel, the CPU fingerprint, the arch and the installed runtime assets.
//!
//! `cpu_fingerprint` = sha256 of the JCS of a [`CpuIdentity`]. It is strict on purpose:
//! Firecracker doesn't restore across CPU vendors, and Intel→Intel already fails across Azure
//! hosts, so a snapshot is only eligible on the CPU it was taken on.
//!
//! - **x86_64:** the CPUID vendor string, `/proc/cpuinfo` family/model/stepping/microcode, and
//!   the raw EAX..EDX of leaves `0x1`, `0x7.0`, `0x7.1`, `0xD.1`, `0x80000001`, `0x80000008`, with
//!   the per-CPU bits of leaf 1 EBX (initial APIC id, CLFLUSH/count fields) masked.
//! - **aarch64:** `MIDR_EL1`/`REVIDR_EL1` from sysfs where present, plus `/proc/cpuinfo`'s
//!   `Features` and `CPU implementer/part/variant/revision`.
//! - **macOS:** `sysctl`'s CPU model, family and optional features.

use crate::digest::Digest;
use crate::eligibility::HostFacts;
use crate::manifest::{Arch, HostKernel, Vmm};
use crate::{PropelError, Result};
use propel_proto::api::BackendId;
use serde::Serialize;
use std::collections::BTreeMap;

/// What the CPU fingerprint hashes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "arch", rename_all = "snake_case")]
pub enum CpuIdentity {
    X86_64 {
        vendor: String,
        family: Option<String>,
        model: Option<String>,
        stepping: Option<String>,
        microcode: Option<String>,
        /// `"<leaf>.<subleaf>"` → `[eax, ebx, ecx, edx]` as hex strings.
        leaves: BTreeMap<String, [String; 4]>,
    },
    Aarch64 {
        midr_el1: Option<String>,
        revidr_el1: Option<String>,
        implementer: Option<String>,
        part: Option<String>,
        variant: Option<String>,
        revision: Option<String>,
        features: Vec<String>,
    },
}

impl CpuIdentity {
    pub fn fingerprint(&self) -> Digest {
        crate::jcs::digest(self).expect("CPU identities hold only strings")
    }
}

/// The CPUID leaves the fingerprint covers, as `(leaf, subleaf)`.
pub const X86_LEAVES: [(u32, u32); 6] = [
    (0x1, 0),
    (0x7, 0),
    (0x7, 1),
    (0xD, 1),
    (0x8000_0001, 0),
    (0x8000_0008, 0),
];

/// Leaf 1 EBX: brand index stays; CLFLUSH size, max logical ids and the initial APIC id (bits
/// 8–31) differ per CPU or per VM shape, not per model.
const LEAF1_EBX_KEEP: u32 = 0x0000_00ff;

/// Raw leaf values, with the per-CPU bits masked.
pub fn x86_leaves(raw: &[((u32, u32), [u32; 4])]) -> BTreeMap<String, [String; 4]> {
    raw.iter()
        .map(|&((leaf, sub), mut r)| {
            if leaf == 1 {
                r[1] &= LEAF1_EBX_KEEP;
            }
            (format!("{leaf:#x}.{sub}"), r.map(|v| format!("{v:08x}")))
        })
        .collect()
}

/// `key : value` fields of the first processor block of `/proc/cpuinfo`.
pub fn cpuinfo_fields(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            if !out.is_empty() {
                break;
            }
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            out.entry(k.trim().to_owned())
                .or_insert_with(|| v.trim().to_owned());
        }
    }
    out
}

/// The x86 identity from the vendor string, `/proc/cpuinfo` and the raw leaves.
pub fn x86_identity(vendor: &str, cpuinfo: &str, raw: &[((u32, u32), [u32; 4])]) -> CpuIdentity {
    let f = cpuinfo_fields(cpuinfo);
    let get = |k: &str| f.get(k).cloned();
    CpuIdentity::X86_64 {
        vendor: vendor.to_owned(),
        family: get("cpu family"),
        model: get("model"),
        stepping: get("stepping"),
        microcode: get("microcode"),
        leaves: x86_leaves(raw),
    }
}

/// The arm64 identity from sysfs registers (when readable) and `/proc/cpuinfo`.
pub fn arm_identity(midr: Option<&str>, revidr: Option<&str>, cpuinfo: &str) -> CpuIdentity {
    let f = cpuinfo_fields(cpuinfo);
    let get = |k: &str| f.get(k).cloned();
    let mut features: Vec<String> = f
        .get("Features")
        .map(|s| s.split_whitespace().map(str::to_owned).collect())
        .unwrap_or_default();
    features.sort();
    CpuIdentity::Aarch64 {
        midr_el1: midr.map(|s| s.trim().to_owned()),
        revidr_el1: revidr.map(|s| s.trim().to_owned()),
        implementer: get("CPU implementer"),
        part: get("CPU part"),
        variant: get("CPU variant"),
        revision: get("CPU revision"),
        features,
    }
}

/// The identity of a Mac's CPU: its model, family and features, of `sysctl`'s `name: value` lines.
pub fn mac_identity(sysctl: &str) -> CpuIdentity {
    let f = cpuinfo_fields(sysctl);
    let features = f
        .iter()
        .filter(|(k, v)| k.starts_with("hw.optional.") && *v != "0")
        .map(|(k, v)| format!("{}={v}", k.trim_start_matches("hw.optional.")))
        .collect();
    CpuIdentity::Aarch64 {
        midr_el1: None,
        revidr_el1: None,
        implementer: Some("Apple".into()),
        part: f.get("machdep.cpu.brand_string").cloned(),
        variant: f.get("hw.cpufamily").cloned(),
        revision: f.get("hw.cpusubfamily").cloned(),
        features,
    }
}

/// `firecracker --version` → `1.18.0` (from `Firecracker v1.18.0`).
pub fn parse_fc_version(out: &str) -> Option<String> {
    out.lines().find_map(|l| {
        let v = l.trim().strip_prefix("Firecracker v")?;
        let v = v.split_whitespace().next()?;
        (!v.is_empty() && v.chars().all(|c| c.is_ascii_digit() || c == '.')).then(|| v.to_owned())
    })
}

/// The release in `runsc --version`'s `runsc version release-20261207.3` line.
pub fn parse_runsc_version(out: &str) -> Option<String> {
    out.lines().find_map(|l| {
        let v = l
            .trim()
            .strip_prefix("runsc version ")?
            .split_whitespace()
            .next()?;
        (!v.is_empty() && v.chars().all(|c| c.is_ascii_alphanumeric() || ".-_".contains(c)))
            .then(|| v.to_owned())
    })
}

/// The kernel's `uname` release and version (empty when `uname` fails). The probe and the
/// fingerprint both read it here.
#[cfg(not(unix))]
pub fn uname() -> HostKernel {
    HostKernel {
        release: String::new(),
        version: String::new(),
        extra: Default::default(),
    }
}

/// The kernel's `uname` release and version (empty when `uname` fails). The probe and the
/// fingerprint both read it here.
#[cfg(unix)]
pub fn uname() -> HostKernel {
    // SAFETY: uname fills a zeroed struct we own.
    let mut u: libc::utsname = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    if unsafe { libc::uname(&raw mut u) } != 0 {
        return HostKernel {
            release: String::new(),
            version: String::new(),
            extra: Default::default(),
        };
    }
    let s = |f: &[libc::c_char]| {
        // SAFETY: uname NUL-terminates every field.
        unsafe { std::ffi::CStr::from_ptr(f.as_ptr()) }
            .to_string_lossy()
            .into_owned()
    };
    HostKernel {
        release: s(&u.release),
        version: s(&u.version),
        extra: Default::default(),
    }
}

/// This CPU's identity.
#[cfg(target_arch = "x86_64")]
pub fn cpu_identity() -> Result<CpuIdentity> {
    use std::arch::x86_64::__cpuid_count;
    // CPUID exists on every x86_64 CPU (the intrinsic is safe).
    let v = __cpuid_count(0, 0);
    let vendor: Vec<u8> = [v.ebx, v.edx, v.ecx]
        .iter()
        .flat_map(|r| r.to_le_bytes())
        .collect();
    let max_ext = __cpuid_count(0x8000_0000, 0).eax;
    let raw: Vec<((u32, u32), [u32; 4])> = X86_LEAVES
        .iter()
        .map(|&(leaf, sub)| {
            let max = if leaf >= 0x8000_0000 { max_ext } else { v.eax };
            if leaf > max {
                return ((leaf, sub), [0; 4]);
            }
            let r = __cpuid_count(leaf, sub);
            ((leaf, sub), [r.eax, r.ebx, r.ecx, r.edx])
        })
        .collect();
    let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    Ok(x86_identity(&String::from_utf8_lossy(&vendor), &cpuinfo, &raw))
}

/// This CPU's identity. An error, rather than one that holds nothing: a snapshot would be bound to that.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
pub fn cpu_identity() -> Result<CpuIdentity> {
    const SYSCTL: &str = "/usr/sbin/sysctl";
    let names = [
        "machdep.cpu.brand_string",
        "hw.cpufamily",
        "hw.cpusubfamily",
        "hw.optional",
    ];
    let out = std::process::Command::new(SYSCTL)
        .args(names)
        .output()
        .map_err(|e| PropelError::io("run", std::path::Path::new(SYSCTL), e))?;
    let id = mac_identity(&String::from_utf8_lossy(&out.stdout));
    match &id {
        CpuIdentity::Aarch64 {
            part: Some(_),
            features,
            ..
        } if out.status.success() && !features.is_empty() => Ok(id),
        _ => Err(PropelError::Internal(format!(
            "{SYSCTL} {} doesn't say which CPU this is ({}): {}",
            names.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ))),
    }
}

/// This CPU's identity.
#[cfg(all(target_arch = "aarch64", not(target_os = "macos")))]
pub fn cpu_identity() -> Result<CpuIdentity> {
    let reg = |r: &str| {
        std::fs::read_to_string(format!("/sys/devices/system/cpu/cpu0/regs/identification/{r}")).ok()
    };
    let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    Ok(arm_identity(
        reg("midr_el1").as_deref(),
        reg("revidr_el1").as_deref(),
        &cpuinfo,
    ))
}

/// The current host's [`HostFacts`] for the installed runtime assets.
pub fn current(assets: &crate::assets::installed::InstalledAssets) -> Result<HostFacts> {
    let arch = Arch::host().ok_or_else(|| PropelError::EnvUnsupported {
        message: format!("unsupported architecture {}", std::env::consts::ARCH),
        remedy: None,
    })?;
    let vmm = match assets.backend {
        BackendId::Firecracker => installed(
            "firecracker",
            assets.firecracker.as_ref(),
            parse_fc_version,
            "Firecracker v<version>",
        )?,
        BackendId::Gvisor => installed(
            "gvisor",
            assets.runsc.as_ref(),
            parse_runsc_version,
            "runsc version <release>",
        )?,
        BackendId::Hvf => vm_host()?,
    };
    Ok(HostFacts {
        vmm,
        host_kernel: uname(),
        cpu_fingerprint: cpu_identity()?.fingerprint(),
        arch,
        assets_hash: assets.assets_hash,
    })
}

/// The installed program `bin`, which says its version (`parse`d from what it prints; `want` is
/// that line).
fn installed(
    name: &str,
    bin: Option<&crate::assets::installed::InstalledFile>,
    parse: fn(&str) -> Option<String>,
    want: &str,
) -> Result<Vmm> {
    let bin = bin.ok_or_else(|| PropelError::Internal(format!("the {name} install records no binary")))?;
    let out = std::process::Command::new(&bin.path)
        .arg("--version")
        .output()
        .map_err(|e| PropelError::io("run", &bin.path, e))?;
    let version = parse(&String::from_utf8_lossy(&out.stdout)).ok_or_else(|| {
        PropelError::Internal(format!(
            "{} --version printed no `{want}` line",
            bin.path.display()
        ))
    })?;
    Ok(Vmm {
        name: name.into(),
        version,
        sha256: bin.sha256,
        extra: Default::default(),
    })
}

/// The macOS VM host is part of Propel itself. What a snapshot needs of it is that it reads the
/// snapshot's format ([`propel_vmhost::SNAPSHOT_FORMAT`], which changes with anything a guest could
/// notice), so that stands for the program: snapshots outlive an upgrade that keeps it.
#[cfg(target_os = "macos")]
fn vm_host() -> Result<Vmm> {
    let name = "propel-vm-host";
    let version = propel_vmhost::SNAPSHOT_FORMAT.to_string();
    Ok(Vmm {
        name: name.into(),
        sha256: crate::digest::Sha256Hex::of(format!("{name} {version}").as_bytes()),
        version,
        extra: Default::default(),
    })
}

#[cfg(not(target_os = "macos"))]
fn vm_host() -> Result<Vmm> {
    Err(PropelError::EnvUnsupported {
        message: "Propel's own VM host runs on macOS only".into(),
        remedy: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first processor block of an x86 `/proc/cpuinfo`, in the kernel's format (field names
    /// and alignment as printed by arch/x86/kernel/cpu/proc.c); shaped like the Gate C/CF runner families.
    fn x86_cpuinfo(vendor: &str, family: u32, model: u32, stepping: u32, microcode: &str) -> String {
        format!(
            "processor\t: 0\nvendor_id\t: {vendor}\ncpu family\t: {family}\nmodel\t\t: {model}\n\
             model name\t: Some CPU\nstepping\t: {stepping}\nmicrocode\t: {microcode}\n\
             flags\t\t: fpu vme de pse\n\nprocessor\t: 1\nvendor_id\t: {vendor}\ncpu family\t: 99\n"
        )
    }

    fn leaves(seed: u32) -> Vec<((u32, u32), [u32; 4])> {
        X86_LEAVES
            .iter()
            .enumerate()
            .map(|(i, &l)| (l, [seed + i as u32, 0x0102_0800 | seed, 0xfeed, 0xbeef]))
            .collect()
    }

    #[test]
    fn x86_skus_fingerprint_distinctly_and_stably() {
        // EPYC 7763 / 9V45 / 9V74, Xeon 6973P-C / 6975P-C / 8573C (Gate C/CF runner families).
        let skus = [
            ("AuthenticAMD", 25, 1, 1, "0xffffffff", 1),
            ("AuthenticAMD", 26, 2, 1, "0xffffffff", 2),
            ("AuthenticAMD", 25, 17, 1, "0xffffffff", 3),
            ("GenuineIntel", 6, 173, 1, "0xffffffff", 4),
            ("GenuineIntel", 6, 173, 1, "0x10003a2", 5),
            ("GenuineIntel", 6, 207, 2, "0xffffffff", 6),
        ];
        let prints: Vec<Digest> = skus
            .iter()
            .map(|&(v, f, m, s, mc, seed)| {
                x86_identity(v, &x86_cpuinfo(v, f, m, s, mc), &leaves(seed)).fingerprint()
            })
            .collect();
        let unique: std::collections::BTreeSet<_> = prints.iter().collect();
        assert_eq!(unique.len(), skus.len(), "every family hashes distinctly");
        let (v, f, m, s, mc, seed) = skus[0];
        assert_eq!(
            x86_identity(v, &x86_cpuinfo(v, f, m, s, mc), &leaves(seed)).fingerprint(),
            prints[0],
            "stable"
        );
        // Only the first processor block counts.
        let CpuIdentity::X86_64 {
            family, microcode, ..
        } = x86_identity(v, &x86_cpuinfo(v, f, m, s, mc), &[])
        else {
            panic!()
        };
        assert_eq!(
            (family.as_deref(), microcode.as_deref()),
            (Some("25"), Some("0xffffffff"))
        );
    }

    #[test]
    fn per_cpu_apic_bits_are_masked() {
        let mut a = leaves(1);
        let mut b = leaves(1);
        a[0].1[1] = 0x0002_0800 | 0x07; // APIC id 0
        b[0].1[1] = 0x0702_0800 | 0x07; // APIC id 7, same brand index
        assert_eq!(x86_leaves(&a), x86_leaves(&b));
        b[0].1[1] = 0x0702_0800 | 0x08;
        assert_ne!(x86_leaves(&a), x86_leaves(&b), "the brand index is kept");
        assert_eq!(x86_leaves(&a)["0x1.0"][1], "00000007");
        assert!(x86_leaves(&a).contains_key("0x80000008.0"));
    }

    #[test]
    fn arm_identities_use_sysfs_registers_and_cpuinfo() {
        // Neoverse-N1-shaped and Apple-M3-under-VZ-shaped `/proc/cpuinfo` blocks.
        let neoverse = "processor\t: 0\nBogoMIPS\t: 50.00\nFeatures\t: fp asimd evtstrm aes pmull sha1 sha2 crc32 atomics\n\
                        CPU implementer\t: 0x41\nCPU architecture: 8\nCPU variant\t: 0x3\nCPU part\t: 0xd0c\nCPU revision\t: 1\n";
        let m3 = "processor\t: 0\nBogoMIPS\t: 48.00\nFeatures\t: fp asimd evtstrm aes pmull sha1 sha2 crc32 atomics fphp asimdhp\n\
                  CPU implementer\t: 0x61\nCPU architecture: 8\nCPU variant\t: 0x0\nCPU part\t: 0x000\nCPU revision\t: 0\n";
        let a = arm_identity(Some("0x00000000413fd0c1\n"), Some("0x0\n"), neoverse);
        let b = arm_identity(None, None, m3);
        assert_ne!(a.fingerprint(), b.fingerprint());
        let CpuIdentity::Aarch64 {
            midr_el1,
            part,
            features,
            ..
        } = &a
        else {
            panic!()
        };
        assert_eq!(midr_el1.as_deref(), Some("0x00000000413fd0c1"));
        assert_eq!(part.as_deref(), Some("0xd0c"));
        assert!(features.windows(2).all(|w| w[0] <= w[1]), "sorted");
        // Feature order in cpuinfo doesn't matter.
        let shuffled = neoverse.replace("fp asimd evtstrm", "evtstrm fp asimd");
        assert_eq!(
            arm_identity(Some("0x00000000413fd0c1"), Some("0x0"), &shuffled).fingerprint(),
            a.fingerprint()
        );
    }

    #[test]
    fn firecracker_versions_parse() {
        assert_eq!(
            parse_fc_version("Firecracker v1.18.0\n\n").as_deref(),
            Some("1.18.0")
        );
        assert_eq!(
            parse_fc_version("noise\nFirecracker v1.18.0 (abc)\n").as_deref(),
            Some("1.18.0")
        );
        assert_eq!(parse_fc_version("Firecracker vX"), None);
        assert_eq!(parse_fc_version(""), None);
    }

    // Firecracker and uname are the Linux daemon's.
    #[cfg(unix)]
    #[test]
    fn this_host_has_an_identity_and_a_kernel() {
        let k = uname();
        assert!(!k.release.is_empty() && !k.version.is_empty());
        assert_eq!(
            cpu_identity().unwrap().fingerprint(),
            cpu_identity().unwrap().fingerprint()
        );
    }

    // Firecracker and uname are the Linux daemon's.
    #[cfg(unix)]
    #[test]
    fn current_reads_the_installed_firecracker() {
        use crate::assets::installed::{InstalledAssets, InstalledFile};
        let d = tempfile::tempdir().unwrap();
        let fc = d.path().join("firecracker");
        crate::testkit::write_exe(&fc, "#!/bin/sh\necho 'Firecracker v1.18.0'\n");
        let file = |p: &std::path::Path| InstalledFile {
            path: p.to_path_buf(),
            sha256: crate::digest::Sha256Hex([1; 32]),
            bytes: 1,
        };
        let mut a = InstalledAssets {
            schema: crate::assets::installed::INSTALLED_SCHEMA.into(),
            provider: crate::assets::ProviderKind::LocalBuild,
            arch: Arch::host().unwrap(),
            assets_hash: Digest([2; 32]),
            propel_version: "0".into(),
            inputs: serde_json::json!({}),
            backend: BackendId::Firecracker,
            firecracker: Some(file(&fc)),
            kernel: Some(file(&fc)),
            runsc: None,
            e2fsprogs: None,
            rootfs: file(&fc),
        };
        let h = current(&a).unwrap();
        assert_eq!(h.vmm.name, "firecracker");
        assert_eq!(h.vmm.version, "1.18.0");
        assert_eq!(h.vmm.sha256, crate::digest::Sha256Hex([1; 32]));
        assert_eq!(h.assets_hash, Digest([2; 32]));
        assert_eq!(h.arch, Arch::host().unwrap());
        crate::testkit::write_exe(&fc, "#!/bin/sh\necho nope\n");
        assert!(current(&a).unwrap_err().to_string().contains("printed no"));
        a.firecracker.as_mut().unwrap().path = d.path().join("missing");
        assert!(current(&a).is_err());
        a.firecracker = None;
        assert!(current(&a).unwrap_err().to_string().contains("records no binary"));

        // gVisor: `runsc --version`, named `gvisor` in the fingerprint.
        let runsc = d.path().join("runsc");
        crate::testkit::write_exe(
            &runsc,
            "#!/bin/sh\necho 'runsc version release-20261207.3'\necho 'spec: 1.2.1'\n",
        );
        a.backend = BackendId::Gvisor;
        a.runsc = Some(file(&runsc));
        let h = current(&a).unwrap();
        assert_eq!(
            (h.vmm.name.as_str(), h.vmm.version.as_str()),
            ("gvisor", "release-20261207.3")
        );
        crate::testkit::write_exe(&runsc, "#!/bin/sh\necho nope\n");
        assert!(
            current(&a)
                .unwrap_err()
                .to_string()
                .contains("runsc version <release>")
        );
    }

    #[test]
    fn a_macs_cpu_is_its_model_family_and_features() {
        let m3 = "machdep.cpu.brand_string: Apple M3 Pro\nhw.cpufamily: 1598941843\n\
                  hw.cpusubfamily: 5\nhw.optional.arm.FEAT_SME: 0\nhw.optional.arm.FEAT_AES: 1\n\
                  hw.optional.arm.SP_LS64: 0\nhw.optional.floatingpoint: 1\n";
        let id = mac_identity(m3);
        let CpuIdentity::Aarch64 { part, features, .. } = &id else {
            panic!("{id:?}")
        };
        assert_eq!(part.as_deref(), Some("Apple M3 Pro"));
        assert_eq!(features, &["arm.FEAT_AES=1", "floatingpoint=1"]);
        for (from, to) in [
            ("M3", "M4"),
            ("SME: 0", "SME: 1"),
            ("subfamily: 5", "subfamily: 2"),
        ] {
            assert_ne!(
                mac_identity(&m3.replace(from, to)).fingerprint(),
                id.fingerprint()
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_vm_host_is_known_by_its_format_not_its_binary() {
        let h = vm_host().unwrap();
        assert_eq!(h.name, "propel-vm-host");
        assert_eq!(h.version, propel_vmhost::SNAPSHOT_FORMAT.to_string());
        let CpuIdentity::Aarch64 { part, features, .. } = cpu_identity().unwrap() else {
            return;
        };
        assert!(part.is_some_and(|p| p.starts_with("Apple ")));
        assert!(!features.is_empty());
    }

    #[test]
    fn runsc_versions_parse_from_the_version_line() {
        assert_eq!(
            parse_runsc_version("runsc version release-20261207.3\nspec: 1.2.1\n").as_deref(),
            Some("release-20261207.3")
        );
        assert_eq!(parse_runsc_version("runsc version \n"), None);
        assert_eq!(parse_runsc_version("runsc version a/b"), None);
        assert_eq!(parse_runsc_version("gvisor"), None);
    }
}
