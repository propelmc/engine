//! Gathering [`HostFacts`] on Linux. Thin syscall/sysfs wrappers: the interpretation lives in the
//! pure functions of the parent module, and these run for real on the KVM runners of
//! `m1-verify.yml` (unit tests can't open `/dev/kvm` or grow the hugepage pool).

use super::*;
use crate::hugepool::Defragment;
use crate::uffd::{UFFD_API, UFFDIO_API};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

#[derive(Debug, Clone, Default)]
pub struct CollectOptions {
    /// Trial-grow the 2 MiB pool until this many pages are free, then restore it. Needs root;
    /// `0` skips the trial. Pages Propel's hot snapshots hold in `run_dir/hugetlbfs` count
    /// towards it ([`crate::backing::trial_pages`]).
    pub hugepage_trial_pages: u64,
    /// The free pages the trial tries for however many hot snapshots hold (one instance's room).
    pub hugepage_floor_pages: u64,
    /// The run dir whose `hot.lock` the trial holds: without it, a spawn's admission could grow
    /// the pool between the trial's read and its restore, and the restore would take those
    /// pages back from under the admitted instance.
    pub run_dir: Option<PathBuf>,
    /// Scan the kernel log for the Hyper-V remote TLB flush line (root only).
    pub dmesg: bool,
}

const HUGEPAGES_2M: &str = HUGEPAGES_2M_SYSFS;

fn read_trim(p: impl AsRef<Path>) -> Option<String> {
    std::fs::read_to_string(p).ok().map(|s| s.trim().to_owned())
}

fn read_u64(p: impl AsRef<Path>) -> Option<u64> {
    read_trim(p)?.parse().ok()
}

/// This host's class, as [`classify`] finds it. Worked out once.
pub fn env() -> EnvClass {
    static KNOWN: OnceLock<EnvClass> = OnceLock::new();
    *KNOWN.get_or_init(|| {
        let class = match Arch::host() {
            Some(Arch::Aarch64) => classify_arm(detect_virt().as_deref(), &dmi()),
            _ => classify_x86(cpuid().as_ref(), detect_virt().as_deref(), &dmi()),
        };
        class.env
    })
}

fn dmi() -> DmiFacts {
    DmiFacts {
        sys_vendor: read_trim("/sys/class/dmi/id/sys_vendor").filter(|s| !s.is_empty()),
        product_name: read_trim("/sys/class/dmi/id/product_name").filter(|s| !s.is_empty()),
    }
}

pub fn collect(opts: CollectOptions) -> HostFacts {
    let crate::manifest::HostKernel {
        release: kernel_release,
        version: kernel_version,
        ..
    } = crate::hostfp::uname();
    let arch = Arch::host().unwrap_or(Arch::X86_64);
    let is_root = crate::is_root();
    let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let dmesg_remote_tlb_flush = (is_root && opts.dmesg).then(dmesg_remote_tlb_flush).flatten();
    HostFacts {
        arch,
        kernel_release,
        kernel_version,
        cpu_model: cpu_model(&cpuinfo),
        is_root,
        kvm: kvm(arch),
        cpuid: cpuid(),
        dmi: dmi(),
        detect_virt: detect_virt(),
        hugetlb: hugetlb(
            is_root,
            (opts.hugepage_trial_pages, opts.hugepage_floor_pages),
            opts.run_dir.as_deref(),
        ),
        uffd: uffd(),
        thp: read_trim("/sys/kernel/mm/transparent_hugepage/enabled"),
        thp_size: crate::thp::size(),
        thp_aligned: crate::thp::aligns(),
        thp_collapse: crate::thp::collapses(),
        thp_shmem: read_trim(THP_SHMEM_SYSFS),
        dmesg_remote_tlb_flush,
        kvm_report_ignored_msrs: kvm_report_ignored_msrs(),
        compaction_paused_from: opts
            .run_dir
            .as_deref()
            .and_then(crate::thp::tidying::stopped_from),
    }
}

// <linux/kvm.h>
const KVM_GET_API_VERSION: libc::c_ulong = 0xAE00;
const KVM_CHECK_EXTENSION: libc::c_ulong = 0xAE03;

/// `KVM_CAP_*` Firecracker v1.18 requires (vmm/src/arch/*/kvm.rs).
fn required_extensions(arch: Arch) -> &'static [(&'static str, libc::c_ulong)] {
    match arch {
        Arch::X86_64 => &[
            ("KVM_CAP_IRQCHIP", 0),
            ("KVM_CAP_USER_MEMORY", 3),
            ("KVM_CAP_SET_TSS_ADDR", 4),
            ("KVM_CAP_EXT_CPUID", 7),
            ("KVM_CAP_MP_STATE", 14),
            ("KVM_CAP_IRQFD", 32),
            ("KVM_CAP_PIT2", 33),
            ("KVM_CAP_PIT_STATE2", 35),
            ("KVM_CAP_IOEVENTFD", 36),
            ("KVM_CAP_ADJUST_CLOCK", 39),
            ("KVM_CAP_VCPU_EVENTS", 41),
            ("KVM_CAP_DEBUGREGS", 50),
            ("KVM_CAP_XSAVE", 55),
            ("KVM_CAP_XCRS", 56),
        ],
        Arch::Aarch64 => &[
            ("KVM_CAP_IRQCHIP", 0),
            ("KVM_CAP_USER_MEMORY", 3),
            ("KVM_CAP_MP_STATE", 14),
            ("KVM_CAP_IRQFD", 32),
            ("KVM_CAP_IOEVENTFD", 36),
            ("KVM_CAP_ONE_REG", 70),
            ("KVM_CAP_DEVICE_CTRL", 89),
            ("KVM_CAP_ARM_PSCI_0_2", 102),
        ],
    }
}

fn kvm(arch: Arch) -> KvmFacts {
    // SAFETY: a NUL-terminated literal path; the fd is closed below.
    let fd = unsafe { libc::open(c"/dev/kvm".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        let access = match e.raw_os_error() {
            Some(libc::ENOENT) | Some(libc::ENXIO) | Some(libc::ENODEV) => KvmAccess::Missing,
            Some(libc::EACCES) | Some(libc::EPERM) => KvmAccess::PermissionDenied,
            _ => KvmAccess::Error {
                message: e.to_string(),
            },
        };
        return KvmFacts {
            access,
            api_version: None,
            missing_extensions: vec![],
        };
    }
    // SAFETY: both ioctls take an integer argument and only read it.
    let api = unsafe { libc::ioctl(fd, KVM_GET_API_VERSION as _, 0) };
    let missing_extensions = required_extensions(arch)
        .iter()
        .filter(|(_, cap)| unsafe { libc::ioctl(fd, KVM_CHECK_EXTENSION as _, *cap) } <= 0)
        .map(|(name, _)| (*name).to_owned())
        .collect();
    // SAFETY: fd is ours.
    unsafe { libc::close(fd) };
    KvmFacts {
        access: KvmAccess::Ok,
        api_version: (api >= 0).then_some(api),
        missing_extensions,
    }
}

#[cfg(target_arch = "x86_64")]
fn cpuid() -> Option<CpuidFacts> {
    use std::arch::x86_64::__cpuid;
    // CPUID is unprivileged and always present on x86_64.
    let leaf1 = __cpuid(1);
    let hypervisor_bit = leaf1.ecx & (1 << 31) != 0;
    if !hypervisor_bit {
        return Some(CpuidFacts {
            hypervisor_bit,
            signature: None,
            max_leaf: None,
            hyperv_recommendations_eax: None,
        });
    }
    let h = __cpuid(0x4000_0000);
    let signature = cpuid_signature(h.ebx, h.ecx, h.edx);
    let hyperv_recommendations_eax =
        (signature == "Microsoft Hv" && h.eax >= 0x4000_0004).then(|| __cpuid(0x4000_0004).eax);
    Some(CpuidFacts {
        hypervisor_bit,
        signature: Some(signature),
        max_leaf: Some(h.eax),
        hyperv_recommendations_eax,
    })
}

#[cfg(not(target_arch = "x86_64"))]
fn cpuid() -> Option<CpuidFacts> {
    None
}

fn detect_virt() -> Option<String> {
    // Exits 1 when it prints "none"; stdout is the answer either way.
    let out = Command::new("systemd-detect-virt").arg("--vm").output().ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (!s.is_empty()).then_some(s)
}

/// World-readable (mode 0644), so no root needed.
fn kvm_report_ignored_msrs() -> Option<bool> {
    let p = Path::new("/").join(crate::setup::KVM_REPORT_IGNORED_MSRS);
    kernel_bool(&std::fs::read_to_string(p).ok()?)
}

fn dmesg_remote_tlb_flush() -> Option<bool> {
    let out = Command::new("dmesg").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let log = String::from_utf8_lossy(&out.stdout);
    Some(log.contains("Using hypercall for remote TLB flush"))
}

/// Defers SIGINT/SIGTERM/SIGHUP/SIGQUIT on this thread until dropped, so an interrupted trial
/// can't leave the host's pool grown: blocked signals stay pending (they don't interrupt the
/// sysfs write) and are delivered once the pool is restored. Covers the single-threaded CLI; a
/// multi-threaded caller must route these signals through its own handling.
struct DeferSignals(libc::sigset_t);

impl DeferSignals {
    fn new() -> Self {
        // SAFETY: both sigsets are initialised (zeroed, then sigemptyset) before use.
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            let mut old: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            for s in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT] {
                libc::sigaddset(&mut set, s);
            }
            libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut old);
            DeferSignals(old)
        }
    }
}

impl Drop for DeferSignals {
    fn drop(&mut self) {
        // SAFETY: restores the mask saved by `new`.
        unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &self.0, std::ptr::null_mut()) };
    }
}

/// `HUGETLBFS_MAGIC` (`<linux/magic.h>`).
const HUGETLBFS_MAGIC: i64 = 0x9584_58f6;

/// Pages the hot files in Propel's hugetlbfs mount `dir` hold; `None` when `dir` isn't a mounted
/// hugetlbfs (a plain directory holds no hugepages).
fn propel_hot_pages(dir: &Path) -> Option<u64> {
    let c = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()).ok()?;
    // SAFETY: statfs fills the zeroed struct from a NUL-terminated path.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    // `f_type` is `i64` on glibc x86_64 and `u64` on musl/aarch64: both hold the magic.
    #[allow(clippy::unnecessary_cast)]
    let magic = st.f_type as i64;
    (magic == HUGETLBFS_MAGIC).then(|| crate::hugepool::files_pages(dir))
}

/// [`crate::hugepool::defragment`]. Before the page cache is dropped, what is dirty of it is
/// written back, so all of it can go (an admission doesn't wait for that: it holds the hot-tier
/// lock).
fn defragment(how: Defragment) -> bool {
    if how == Defragment::DropCaches {
        // SAFETY: sync(2) takes nothing and can't fail.
        unsafe { libc::sync() };
    }
    crate::hugepool::defragment(Path::new(crate::hugepool::PROC_VM), how)
}

/// `(need, floor)`: [`CollectOptions::hugepage_trial_pages`] and `hugepage_floor_pages`.
fn hugetlb(is_root: bool, (need, floor): (u64, u64), run_dir: Option<&Path>) -> HugetlbFacts {
    let fs_listed = std::fs::read_to_string("/proc/filesystems").is_ok_and(|s| {
        s.lines()
            .any(|l| l.split_whitespace().last() == Some("hugetlbfs"))
    });
    let dir = Path::new(HUGEPAGES_2M);
    let sysfs_2m = dir.is_dir();
    let nr = dir.join("nr_hugepages");
    let free = || {
        let resv = read_u64(dir.join("resv_hugepages")).unwrap_or(0);
        read_u64(dir.join("free_hugepages")).map(|f| crate::hugepool::usable(f, resv))
    };
    let persistent = || crate::hugepool::persistent(dir).ok();
    let hot_dir = run_dir.map(|r| crate::store::Store::new(Path::new(""), r).hugetlbfs());
    let hot = || hot_dir.as_deref().and_then(propel_hot_pages);
    let mut f = HugetlbFacts {
        fs_listed,
        sysfs_2m,
        nr_hugepages: read_u64(&nr),
        free_hugepages: free(),
        trial: None,
        trial_error: None,
        propel_hot_pages: hot(),
    };
    if !(is_root && sysfs_2m && need > 0) {
        return f;
    }
    let mut reclaimed = false;
    let mut ways = Defragment::ALL.into_iter();
    // What the last try got, and until when tries that still gain go on, as a grow's do.
    let (mut had, mut until) = (None::<u64>, None::<std::time::Instant>);
    loop {
        let pool_lock = match run_dir.map(|r| crate::fsx::lock_file(&crate::store::hot_lock_path(r))) {
            Some(Err(e)) => {
                f.trial_error = Some(e.to_string());
                return f;
            }
            Some(Ok(l)) => Some(l),
            None => None,
        };
        // Re-read under the lock: an admission may have grown the pool since, a build may have
        // added a hot file.
        f.nr_hugepages = read_u64(&nr);
        f.free_hugepages = free();
        f.propel_hot_pages = hot();
        let (Some(baseline), Some(free_before), Some(kept)) =
            (f.nr_hugepages, f.free_hugepages, persistent())
        else {
            f.trial_error = Some(format!("{} unreadable", dir.display()));
            return f;
        };
        let want = crate::backing::trial_pages(need, f.propel_hot_pages.unwrap_or(0), floor);
        if free_before >= want {
            f.trial = Some(HugepageTrial {
                baseline,
                surplus: baseline.saturating_sub(kept),
                free_before,
                requested: baseline,
                granted: baseline,
                free_after: free_before,
                restored: true,
                reclaimed,
            });
            return f;
        }
        // The trial measures whether `want` fits: no slack.
        let requested = crate::hugepool::grow_target(baseline, free_before, want, 0).unwrap_or(baseline);
        // Never grown, even for a moment, into RAM live 4 KiB guests or sandboxes were promised
        // (a doctor run beside a running daemon): not measured instead.
        let promised = run_dir.map_or(0, |r| {
            crate::instance::host::outstanding_here(&crate::store::instances_dir(r), &[]).1
        });
        let avail = crate::instance::available();
        if promised > 0
            && let Some(avail) = avail
            && !crate::hugepool::grow_leaves_ram(avail, requested.saturating_sub(baseline), promised)
        {
            f.trial_error = Some(format!(
                "not measured: growing the pool by {} pages would take RAM live 4 KiB guests were promised ({} MiB)",
                requested.saturating_sub(baseline),
                promised >> 20
            ));
            return f;
        }
        let (grown, granted, free_after, restored) = {
            let _deferred = DeferSignals::new();
            let grown = std::fs::write(&nr, requested.to_string());
            let granted = read_u64(&nr).unwrap_or(0);
            let free_after = free().unwrap_or(0);
            let restored = std::fs::write(&nr, kept.to_string()).is_ok() && persistent() == Some(kept);
            (grown, granted, free_after, restored)
        };
        // Short: memory may only be fragmented (a page cache full of a rootfs just built).
        // Defragment and measure again, each way once, and compacting as long as it gains pages —
        // with the pool back at its baseline, signals delivered and `hot.lock` released meanwhile,
        // since writing the dirty cache back can take long.
        if free_after < want && restored {
            drop(pool_lock);
            let now = std::time::Instant::now();
            let until = *until.get_or_insert(now + crate::hugepool::DEFRAGMENT_FOR);
            let gained = had.replace(granted).is_some_and(|had| granted > had);
            if gained && now < until && defragment(Defragment::Compact) {
                continue;
            }
            if let Some(how) = ways.find(|&how| defragment(how)) {
                reclaimed |= how == Defragment::DropCaches;
                continue;
            }
        }
        if let Err(e) = grown {
            f.trial_error = Some(format!("write {}: {e}", nr.display()));
        }
        f.trial = Some(HugepageTrial {
            baseline,
            surplus: baseline.saturating_sub(kept),
            free_before,
            requested,
            granted,
            free_after,
            restored,
            reclaimed,
        });
        return f;
    }
}

#[repr(C)]
struct UffdioApi {
    api: u64,
    features: u64,
    ioctls: u64,
}

fn uffd() -> UffdFacts {
    // SAFETY: userfaultfd takes only flags and returns an fd or -1.
    let fd =
        unsafe { libc::syscall(libc::SYS_userfaultfd, libc::O_CLOEXEC | libc::O_NONBLOCK) } as libc::c_int;
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        return match e.raw_os_error() {
            Some(libc::EPERM) | Some(libc::EACCES) => UffdFacts::Denied {
                message: format!("{e} (vm.unprivileged_userfaultfd=0; the daemon runs as root)"),
            },
            _ => UffdFacts::Unavailable {
                message: e.to_string(),
            },
        };
    }
    // features = 0 asks the kernel to report everything it supports.
    let mut api = UffdioApi {
        api: UFFD_API,
        features: 0,
        ioctls: 0,
    };
    // SAFETY: UFFDIO_API reads and writes exactly one uffdio_api.
    let rc = unsafe { libc::ioctl(fd, UFFDIO_API as _, &mut api as *mut UffdioApi) };
    let err = std::io::Error::last_os_error();
    // SAFETY: fd is ours.
    unsafe { libc::close(fd) };
    if rc != 0 {
        return UffdFacts::Unavailable {
            message: format!("UFFDIO_API: {err}"),
        };
    }
    UffdFacts::Ok {
        features: api.features,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sysfs_pool_is_the_backing_page_size() {
        let kib = crate::backing::HUGEPAGE_MIB * 1024;
        assert!(HUGEPAGES_2M.ends_with(&format!("/hugepages-{kib}kB")));
    }

    #[test]
    fn deferred_signals_are_restored() {
        let mask = || unsafe {
            let mut cur: libc::sigset_t = std::mem::zeroed();
            libc::pthread_sigmask(libc::SIG_SETMASK, std::ptr::null(), &mut cur);
            libc::sigismember(&cur, libc::SIGTERM)
        };
        let before = mask();
        {
            let _d = DeferSignals::new();
            assert_eq!(mask(), 1);
        }
        assert_eq!(mask(), before);
    }

    /// Runs on any Linux test host: whatever it finds must be self-consistent, and the probe must
    /// leave the hugepage pool where it was (no trial without root).
    #[test]
    fn collect_runs_and_is_self_consistent() {
        let before = read_u64(Path::new(HUGEPAGES_2M).join("nr_hugepages"));
        let f = collect(CollectOptions::default());
        assert!(!f.kernel_release.is_empty());
        assert_eq!(f.arch, Arch::host().unwrap());
        assert!(f.hugetlb.trial.is_none());
        // No hot tier is mounted on a test host (or it is a real daemon's, holding whole pages).
        assert!(propel_hot_pages(Path::new("/nonexistent/hugetlbfs")).is_none());
        assert_eq!(
            propel_hot_pages(&std::env::temp_dir()),
            None,
            "tmp is not hugetlbfs"
        );
        assert_eq!(read_u64(Path::new(HUGEPAGES_2M).join("nr_hugepages")), before);
        if f.kvm.access != KvmAccess::Ok {
            assert_eq!(f.kvm.api_version, None);
        }
        if cfg!(target_arch = "x86_64") {
            assert!(f.cpuid.is_some());
        }
        // Classification never panics on real facts.
        assert_eq!(classify(&f).env, env());
    }
}
