//! `propel-engine doctor` (spec §5.1, §6): the host probe and backing decision as a list of checks,
//! each with a plain-English summary and, when it fails, the one command that fixes it. Building
//! the report is pure; the CLI renders it as text or as the `propel.doctor/v1` JSON below.

use crate::PropelError;
use crate::assets::installed::InstalledAssets;
use crate::assets::{AssetLock, AssetPlan, AssetStore, GuestPayload};
use crate::backing::{self, BackingDecision, BackingInput, BackingRequest, GuestPages, HugetlbVerdict};
use crate::digest::Digest;
use crate::macos::{self, MacFacts};
use crate::manifest::Arch;
use crate::probe::{self, EnvClass, HostFacts, KvmVerdict, UffdFacts};
use serde::{Deserialize, Serialize};

pub const SCHEMA: &str = "propel.doctor/v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Pass,
    Warn,
    Fail,
    Skip,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    pub id: String,
    pub title: String,
    pub status: Status,
    pub summary: String,
    /// The exact command (or action) that fixes a `fail`/`warn`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
    /// Internals shown with `-v` (CPUID values, sysfs paths, …).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

fn check(id: &str, title: &str, status: Status, summary: impl Into<String>) -> Check {
    Check::new(id, title, status, summary)
}

impl Check {
    pub fn new(id: &str, title: &str, status: Status, summary: impl Into<String>) -> Check {
        Check {
            id: id.into(),
            title: title.into(),
            status,
            summary: summary.into(),
            fix: None,
            detail: None,
        }
    }
    #[must_use]
    pub fn fix(mut self, f: impl Into<String>) -> Self {
        self.fix = Some(f.into());
        self
    }
    #[must_use]
    pub fn detail(mut self, d: impl Into<String>) -> Self {
        self.detail = Some(d.into());
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Os {
    Linux,
    Macos,
    Windows,
}

impl Os {
    pub fn as_str(self) -> &'static str {
        match self {
            Os::Linux => "linux",
            Os::Macos => "macos",
            Os::Windows => "windows",
        }
    }
}

impl std::fmt::Display for Os {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorHost {
    pub os: Os,
    pub arch: String,
    pub kernel: Option<String>,
    pub cpu: Option<String>,
    pub env: Option<EnvClass>,
    pub evidence: Option<String>,
    /// CPUID 0x40000004 EAX bit 2 under Hyper-V (`None` elsewhere).
    pub hyperv_remote_tlb_flush: Option<bool>,
    pub root: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AssetsState {
    Installed,
    Missing,
    Outdated,
    /// This binary embeds the stub guest init and can't install assets.
    DevBuild,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetsStatus {
    pub state: AssetsState,
    pub provider: crate::assets::ProviderKind,
    /// The `assets_hash` this build installs (`None` for a dev build).
    pub expected: Option<Digest>,
    pub installed: Option<Digest>,
    pub summary: String,
    pub detail: Option<String>,
}

impl AssetsStatus {
    /// Compares what `store` holds with what this build would install.
    pub fn evaluate(
        store: &AssetStore,
        lock: &AssetLock,
        arch: Arch,
        payload: crate::Result<GuestPayload>,
    ) -> AssetsStatus {
        AssetsStatus::evaluate_for(
            store,
            lock,
            arch,
            payload,
            propel_proto::api::BackendId::Firecracker,
        )
    }

    /// [`AssetsStatus::evaluate`] for `backend`'s install.
    pub fn evaluate_for(
        store: &AssetStore,
        lock: &AssetLock,
        arch: Arch,
        payload: crate::Result<GuestPayload>,
        backend: propel_proto::api::BackendId,
    ) -> AssetsStatus {
        let installed = InstalledAssets::read_for(store, backend);
        let base = |state, expected, summary: String, detail| AssetsStatus {
            state,
            provider: lock.provider,
            expected,
            installed: installed.as_ref().map(|i| i.assets_hash),
            summary,
            detail,
        };
        let payload = match payload {
            Ok(p) => p,
            Err(_) => {
                return base(
                    AssetsState::DevBuild,
                    None,
                    "dev build without the guest init; it can't install runtime assets".into(),
                    None,
                );
            }
        };
        let plan = match AssetPlan::for_backend(lock, arch, payload, backend) {
            Ok(p) => p,
            Err(e) => return base(AssetsState::Missing, None, e.to_string(), None),
        };
        let want = plan.assets_hash();
        match &installed {
            None => base(AssetsState::Missing, Some(want), "not installed".into(), None),
            Some(i) => match i.mismatch(&plan) {
                None => base(
                    AssetsState::Installed,
                    Some(want),
                    format!("installed: {}", plan.summary()),
                    Some(format!("assets_hash {want} under {}", store.runtime.display())),
                ),
                Some(why) => base(AssetsState::Outdated, Some(want), "out of date".into(), Some(why)),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReport {
    pub schema: String,
    /// No check failed.
    pub ok: bool,
    pub version: String,
    pub host: DoctorHost,
    pub checks: Vec<Check>,
    /// The `--backend auto` decision the daemon would make (Linux): Firecracker where KVM
    /// works, else gVisor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<propel_proto::api::BackendId>,
    /// The `--memory-backing auto` decision the daemon would make (Linux).
    pub memory_backing: Option<BackingDecision>,
    pub assets: Option<AssetsStatus>,
    /// Raw probe values (Linux).
    pub facts: Option<HostFacts>,
    /// Raw requirement values (macOS).
    pub macos: Option<MacFacts>,
    /// Raw requirement values (Windows).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub windows: Option<crate::windows::WinFacts>,
}

impl DoctorReport {
    fn new(host: DoctorHost, checks: Vec<Check>) -> Self {
        DoctorReport {
            schema: SCHEMA.into(),
            ok: !checks.iter().any(|c| c.status == Status::Fail),
            version: crate::VERSION.into(),
            host,
            checks,
            backend: None,
            memory_backing: None,
            assets: None,
            facts: None,
            macos: None,
            windows: None,
        }
    }

    /// Adds checks made outside the probe (the daemon's, by the CLI), keeping `ok` in step.
    pub fn extend(&mut self, checks: impl IntoIterator<Item = Check>) {
        self.checks.extend(checks);
        self.ok = !self.checks.iter().any(|c| c.status == Status::Fail);
    }

    /// The first failure as an error (`env_unsupported`, exit 8), for the exit status.
    pub fn failure(&self) -> Option<PropelError> {
        let c = self.checks.iter().find(|c| c.status == Status::Fail)?;
        Some(PropelError::EnvUnsupported {
            message: format!("{}: {}", c.title, c.summary),
            remedy: c.fix.clone(),
        })
    }
}

fn gib(pages: u64) -> String {
    format!("{:.1} GiB", (pages * backing::HUGEPAGE_MIB) as f64 / 1024.0)
}

fn kvm_check(f: &HostFacts, env: Option<EnvClass>) -> Check {
    let c = |status, summary: String| check("kvm", "KVM", status, summary);
    match probe::kvm_verdict(f, env) {
        KvmVerdict::Usable => c(
            Status::Pass,
            format!("/dev/kvm is usable (API {})", probe::KVM_API_VERSION),
        ),
        KvmVerdict::RootOnly => c(
            Status::Warn,
            "/dev/kvm is root-only here (fine for the daemon, which runs as root)".into(),
        )
        .fix("sudo propel-engine doctor"),
        KvmVerdict::Unusable { summary, fix } => Check {
            fix,
            ..c(Status::Fail, summary)
        },
    }
}

fn env_label(env: EnvClass) -> &'static str {
    match env {
        EnvClass::BareMetal => "bare metal",
        EnvClass::HypervNested => "nested under Hyper-V",
        EnvClass::KvmNested => "nested under KVM",
        EnvClass::OtherNested => "nested under another hypervisor",
        EnvClass::AppleVzNested => "nested under Apple Virtualization",
        EnvClass::ArmNested => "nested arm64 VM",
    }
}

/// What the daemon that runs here was told, or chose: no fact of the host's.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DaemonChoices {
    /// The 2 MiB pool is set aside for it (`--hugepages static`).
    pub static_pool: bool,
    /// Its servers map the snapshots in RAM (`file-4k`).
    pub maps_snapshots: bool,
}

impl DaemonChoices {
    pub fn of(h: &propel_proto::api::Health) -> DaemonChoices {
        DaemonChoices {
            static_pool: h.hugepages.policy == propel_proto::api::HugepagePolicy::Static,
            maps_snapshots: h.memory_backing.mode == backing::MemoryBacking::File4k,
        }
    }
}

/// Whether the servers of a snapshot share its memory on this host as `auto` has it: they then take
/// nothing from the 2 MiB pool, and nobody has to try how far it grows.
pub fn shares_snapshots(f: &HostFacts, daemon: DaemonChoices) -> bool {
    BackingInput::from_facts(f, &probe::classify(f))
        .set_aside(daemon.static_pool)
        .auto_takes_file_4k()
}

/// How much of the snapshots in RAM is in 2 MiB pages, for the `daemon` whose run directory is `run`.
/// `None` when none is, or when its servers don't map them.
pub fn hot_files_check(run: &std::path::Path, daemon: DaemonChoices) -> Option<Check> {
    let store = crate::store::Store::new(std::path::Path::new(""), run);
    daemon
        .maps_snapshots
        .then(|| hot_files_row(crate::snapshots::hot::mapped_share(&store)))
        .flatten()
}

fn hot_files_row(share: std::io::Result<crate::snapshots::hot::Share>) -> Option<Check> {
    let row = |status, summary: String| check("hot_files", "Snapshots in RAM", status, summary);
    Some(match share {
        Ok(s) if s.blocks == 0 => return None,
        // A few that aren't make no difference.
        Ok(s) if s.huge * 10 >= s.blocks * 9 => row(Status::Pass, s.to_string()),
        Ok(s) => row(Status::Warn, format!("{s}: servers start slower from the rest")).detail(
            "too little of the host's free memory was in pieces of 2 MiB when the snapshot was loaded; Propel \
             asks for them again each time it loads one",
        ),
        Err(e) => row(Status::Skip, "readable by root only".into())
            .detail(e.to_string())
            .fix("sudo propel-engine doctor"),
    })
}

/// What it means that the kernel doesn't count each server's memory by itself ([`MemoryInfo::uncounted`]).
///
/// [`MemoryInfo::uncounted`]: propel_proto::api::MemoryInfo::uncounted
pub const UNCOUNTED: &str = "the kernel doesn't count each server's memory by itself here: one that it ends \
     for want of memory is told as a crash, and saving one isn't slowed down when little is left";

/// What else can happen in a container.
const UNSPARED: &str = "In a container without CAP_SYS_RESOURCE it may also end the daemon, and all servers with \
     it (the daemon's log says so as it starts)";

/// How the daemon whose health is `h` counts its servers' memory, and whether there is any left. `None`
/// from one that predates `--room`.
pub fn room_check(h: &propel_proto::api::Health) -> Option<Check> {
    use propel_proto::api::{BackendId, RoomPolicy};
    let m = h.memory.as_ref()?;
    let how = match (m.room, h.memory_backing.mode) {
        _ if h.backend == BackendId::Gvisor => "a server needs all of its memory free to start",
        _ if h.backend == BackendId::Hvf => "on a Mac no server is refused for want of memory",
        (RoomPolicy::Full, _) => "a server needs all of its memory free to start (--room full)",
        (RoomPolicy::Expected, backing::MemoryBacking::Hugetlb2m) => {
            "a server needs all of its memory free to start, in 2 MiB pages; one that wakes, what it had and a \
             quarter (at least 256 MiB) to grow (--room expected)"
        }
        (RoomPolicy::Expected, _) => {
            "a server needs what its start loads and a quarter of its memory (at least 256 MiB) to grow (--room \
             expected)"
        }
    };
    let row = |status, summary: String| check("room", "Room for servers", status, summary);
    let mut promised = format!("{} MiB promised to what runs, not yet used", m.promised_mib);
    if let Some(why) = &m.uncounted {
        promised.push_str(&format!("; {UNCOUNTED} ({why}). {UNSPARED}"));
    }
    Some(match m.available_mib {
        Some(left) if m.short => row(
            Status::Warn,
            format!("nearly out of memory: {left} MiB available"),
        )
        .detail(format!("{how}; {promised}"))
        .fix("stop a server (`propel-engine kill <name>`), or the kernel may end one"),
        Some(left) => row(Status::Pass, how.into()).detail(format!("{left} MiB available, {promised}")),
        None => row(Status::Pass, how.into()),
    })
}

/// What the daemon whose health is `h` couldn't copy to the disk, if there is any.
pub fn disk_tiers_check(h: &propel_proto::api::Health) -> Option<Check> {
    let n = h.disk_tiers_failed.filter(|n| *n > 0)?;
    let summary = format!("{n} snapshot(s) couldn't be copied from RAM to the disk");
    Some(
        check("disk_tiers", "Snapshots on disk", Status::Warn, summary)
            .detail(
                "they are only in RAM, and lost with it; `propel-engine snapshots ls` says which, and why",
            )
            .fix("free some space if the disk is full, then `propel-engine snapshots prune` tries again"),
    )
}

/// The checkpoints among `all` that lost their memory with the machine's RAM, if there are any.
pub fn lost_checkpoints_check(all: &[propel_proto::api::Snapshot]) -> Option<Check> {
    let lost: Vec<&propel_proto::api::Snapshot> = all
        .iter()
        .filter(|s| s.manifest.contains_key(crate::checkpoint::LINEAGE))
        .filter(|s| crate::snapshots::Row::from_api(s).lost)
        .collect();
    let field = |s: &propel_proto::api::Snapshot, k| Some(s.manifest.get(k)?.as_str()?.to_owned());
    let ids: Vec<String> = lost.iter().filter_map(|s| field(s, "id")).collect();
    let names: Vec<String> = lost
        .iter()
        .filter_map(|s| field(s, "name").or_else(|| field(s, "id")))
        .collect();
    (!lost.is_empty()).then(|| {
        check(
            "lost_checkpoints",
            "Lost checkpoints",
            Status::Warn,
            format!("{}: only in RAM when the machine went off", names.join(", ")),
        )
        // By id: a name may mean an older one that still starts.
        .fix(
            ids.iter()
                .map(|id| format!("propel-engine snapshots rm {id}"))
                .collect::<Vec<_>>()
                .join("; "),
        )
    })
}

/// That the last request of the daemon whose health is `h` for more 2 MiB pages than its pool had is in 4 KiB pages
/// instead, as the host couldn't make them, nor can now. `None` if it can, or the daemon isn't on those. Smaller
/// requests may well get theirs.
pub fn pool_check(h: &propel_proto::api::Health) -> Option<Check> {
    let on = h.memory_backing.instead?;
    let what = format!(
        "the host has the memory, but can't make enough 2 MiB pages of it: the last server or snapshot that needed \
         more than there were is in 4 KiB pages ({on}); {}",
        backing::IN_SMALL_PAGES
    );
    Some(
        check("huge_page_pool", "2 MiB pages", Status::Warn, what)
            .detail(
                "its free memory is in small pieces, most of them around pages of the kernel's own, which don't \
                 move; each new server and snapshot tries again, and a smaller one may get its pages",
            )
            .fix(
                "nothing at first: it often passes. If it stays so for hours, reboot the host; for good, set the \
                 pages aside at its boot (`hugepages=<number>` on the kernel's command line, and `serve --hugepages \
                 static`)",
            ),
    )
}

fn hugepages_check(f: &HostFacts, input: &BackingInput) -> Check {
    let h = &f.hugetlb;
    // A shortfall fails the check only where nothing else can back guest memory.
    let short = if backing::hugetlb_required(input.env) {
        Status::Fail
    } else {
        Status::Warn
    };
    let ch = |status, summary: String| check("hugepages", "Hugepages", status, summary);
    let hot = input.hot_pages;
    let mut detail = format!(
        "nr_hugepages={:?} free={:?}; need {} free pages for 1 snapshot + 1 instance of {} MiB",
        h.nr_hugepages,
        h.free_hugepages,
        input.need_pages,
        crate::recipe::DEFAULT_MEMORY_MIB
    );
    if hot > 0 {
        detail.push_str(&format!(
            "; Propel's hot snapshots hold {hot} pages ({}) in its hugetlbfs, which count towards it",
            gib(hot)
        ));
    }
    if h.trial.as_ref().is_some_and(|t| t.reclaimed) {
        detail.push_str("; the trial dropped the page cache and compacted memory to find them");
    }
    let held = if hot > 0 {
        format!(" + {hot} held by Propel's hot snapshots")
    } else {
        String::new()
    };
    if let Some(t) = h.trial.as_ref().filter(|t| !t.restored) {
        return ch(
            Status::Fail,
            format!(
                "the trial grew the pool to {} pages and couldn't shrink it back to {}",
                t.granted,
                t.restores_to()
            ),
        )
        .fix(format!(
            "echo {} | sudo tee {}/nr_hugepages",
            t.restores_to(),
            probe::HUGEPAGES_2M_SYSFS
        ))
        .detail(detail);
    }
    if input.auto_takes_file_4k() {
        return ch(
            Status::Pass,
            "not needed with --memory-backing auto: the servers of a snapshot share its memory (file-4k)"
                .into(),
        )
        .detail(format!("for --memory-backing hugetlb: {detail}"));
    }
    match backing::hugetlb_verdict(input) {
        HugetlbVerdict::Unavailable(why) if !input.hugetlb_available => ch(short, why)
            .fix("use a kernel with CONFIG_HUGETLBFS")
            .detail(format!(
                "hugetlbfs in /proc/filesystems: {}; hugepages-2048kB in sysfs: {}",
                h.fs_listed, h.sysfs_2m
            )),
        HugetlbVerdict::Unavailable(why) => ch(short, why).detail(detail),
        HugetlbVerdict::Short { free, .. } => ch(
            short,
            format!(
                "only {free} of {} pages ({}) could be freed{}: memory is short or fragmented",
                input.need_pages,
                gib(free),
                if hot > 0 {
                    format!(", {hot} of them held by Propel's hot snapshots")
                } else {
                    String::new()
                }
            ),
        )
        .detail(detail),
        HugetlbVerdict::Ok(_) => match &h.trial {
            None => ch(
                Status::Skip,
                "available; pool size not measured without root".into(),
            )
            .fix("sudo propel-engine doctor")
            .detail(detail),
            Some(t) => ch(
                Status::Pass,
                format!(
                    "{} pages ({}) free at peak{held}; restored to {}",
                    t.free_after,
                    gib(t.free_after),
                    t.restores_to()
                ),
            )
            .detail(detail),
        },
    }
}

/// Transparent hugepages. Under nested virtualization every 4 KiB host page behind a guest's
/// memory is a separate fault through two levels of page tables; 2 MiB pages are what makes a cold boot
/// and a wake fast. Propel asks the kernel for them, whatever its setting; a nested host whose kernel
/// can't give them is warned ([`GuestPages`]). Apple's nested KVM needs `always` (a cold boot takes
/// over 10 minutes without): a failure there. Bare metal passes either way. `None`: an x86 host whose
/// THP setting isn't readable (no THP in the kernel) and that has no use for it.
fn thp_check(f: &HostFacts, env: EnvClass) -> Option<Check> {
    let sel = f.thp.as_deref().and_then(probe::sysfs_choice);
    let pages = GuestPages::of(f, env);
    if sel.is_none() && f.arch == Arch::X86_64 && !matches!(pages, GuestPages::Small { .. }) {
        return None;
    }
    let sel = sel.unwrap_or("none");
    let row = |status, summary: String| check("thp", "Transparent hugepages", status, summary);
    let slow = |summary: String, fix: &str| {
        row(Status::Warn, summary)
            .detail(format!(
                "{env}: each 4 KiB host page behind guest memory faults through two levels of page tables; \
                 one of 2 MiB does so once"
            ))
            .fix(fix)
    };
    let always = backing::thp_always(f.thp.as_deref());
    Some(match pages {
        _ if env == EnvClass::AppleVzNested && !always => row(
            Status::Fail,
            format!("{sel}: cold boots take over 10 minutes on Apple nested KVM without `always`"),
        )
        .fix(backing::THP_FIX),
        GuestPages::Small { why, fix } => slow(
            format!("{sel}: nested guests get only small pages and can take minutes to start: {why}"),
            fix,
        ),
        GuestPages::Huge => row(Status::Pass, format!("{sel}; guests get theirs on request")),
        GuestPages::Any if backing::small_pages_slow(env) && !always => slow(
            format!("{sel}: nested guests boot and fault in memory slowly without `always`"),
            backing::THP_FIX,
        ),
        GuestPages::Any => row(Status::Pass, sel.to_owned()),
    })
}

fn uffd_check(f: &HostFacts, shares_snapshots: bool) -> Check {
    const T: &str = "userfaultfd";
    match &f.uffd {
        UffdFacts::Ok { features } => check("userfaultfd", T, Status::Pass, "available").detail(format!(
            "UFFDIO_API features {features:#x} (MISSING_HUGETLBFS: {})",
            features & probe::UFFD_FEATURE_MISSING_HUGETLBFS != 0
        )),
        UffdFacts::Denied { .. } if !f.is_root => check(
            "userfaultfd",
            T,
            Status::Skip,
            "root-only here (fine: the daemon runs as root)",
        )
        .fix("sudo propel-engine doctor"),
        UffdFacts::Denied { message } | UffdFacts::Unavailable { message } => check(
            "userfaultfd",
            T,
            Status::Warn,
            if shares_snapshots {
                "unavailable (a server asleep boots when it wakes, instead of going on where it was)"
            } else {
                "unavailable (only needed without hugepages)"
            },
        )
        .detail(message.clone()),
    }
}

/// The daemon has set the owner's `vm.compaction_proactiveness` to 0, which was `was`: that can stay so for days,
/// so there has to be more to find about it than an old line in the log.
fn compaction_check(was: &str) -> Check {
    let summary = format!(
        "vm.compaction_proactiveness is 0 while a server that booted on small pages runs, it was {was}: set back \
         once the last such server is gone"
    );
    check("compaction", "Memory compaction", Status::Pass, summary).detail(
        "the kernel would take those pages from the server to move them, and its ticks would stall for seconds; after \
         a crash the next start of the daemon sets it back",
    )
}

/// KVM's ignored-MSR reports (an x86 KVM parameter). Nested KVM logs two per restore, and once
/// they fill the framebuffer console each one scrolls it on a host CPU: a warning there. On bare
/// metal the reports were never seen, so "on" only notes the value, like the THP row off Apple.
fn msr_reports_check(f: &HostFacts, env: EnvClass) -> Check {
    let c = |status, summary: &str| check("kvm_msr_reports", "KVM MSR reports", status, summary);
    let value = match f.kvm_report_ignored_msrs {
        Some(true) => "Y",
        Some(false) => "N",
        None => "unreadable",
    };
    let detail = format!("/{} = {value}", crate::setup::KVM_REPORT_IGNORED_MSRS);
    match f.kvm_report_ignored_msrs {
        Some(false) => c(Status::Pass, "off"),
        Some(true) if env == EnvClass::BareMetal => c(
            Status::Pass,
            "on (only nested KVM was seen logging them on every restore)",
        ),
        Some(true) => c(
            Status::Warn,
            "on: nested KVM logs two per restore, and once they fill the console each one slows later restores",
        )
        .fix("sudo propel-engine setup"),
        None => c(Status::Skip, "unknown: the kvm module parameter isn't readable"),
    }
    .detail(detail)
}

/// The backend `--backend auto` picks on `f`: Firecracker where KVM works (or works for root),
/// else gVisor.
pub fn auto_backend(f: &HostFacts) -> propel_proto::api::BackendId {
    match probe::kvm_verdict(f, Some(probe::classify(f).env)) {
        KvmVerdict::Usable | KvmVerdict::RootOnly => propel_proto::api::BackendId::Firecracker,
        KvmVerdict::Unusable { .. } => propel_proto::api::BackendId::Gvisor,
    }
}

/// The Linux report for the backend `--backend auto` picks here.
pub fn linux_report(f: &HostFacts, assets: AssetsStatus) -> DoctorReport {
    linux_report_for(f, assets, auto_backend(f), DaemonChoices::default())
}

/// The Linux report for `backend` (`propel-engine doctor --backend`): gVisor is checked as gVisor
/// even where KVM works; Firecracker fails without KVM. Beside a running `daemon` it says what that one
/// would find.
pub fn linux_report_for(
    f: &HostFacts,
    assets: AssetsStatus,
    backend: propel_proto::api::BackendId,
    daemon: DaemonChoices,
) -> DoctorReport {
    let c = probe::classify(f);
    if backend == propel_proto::api::BackendId::Gvisor {
        return gvisor_report(f, c, assets);
    }
    let mut checks = vec![kvm_check(f, Some(c.env))];

    let mut env =
        check("environment", "Environment", Status::Pass, env_label(c.env)).detail(c.evidence.clone());
    if !c.corroborated {
        env.status = Status::Warn;
        env.summary = format!("{} (DMI vendor doesn't confirm the hypervisor)", env_label(c.env));
    }
    checks.push(env);

    if c.env == EnvClass::HypervNested {
        let eax = f.cpuid.as_ref().and_then(|x| x.hyperv_recommendations_eax);
        let dmesg = match f.dmesg_remote_tlb_flush {
            Some(true) => "; dmesg confirms \"Using hypercall for remote TLB flush\"",
            Some(false) => "; dmesg doesn't mention it",
            None => "",
        };
        let (summary, d) = match (c.hyperv_remote_tlb_flush, eax) {
            (Some(true), Some(eax)) => (
                "Hyper-V flushes guest TLBs by hypercall: 4 KiB copy-on-write memory (file-4k) is refused here",
                format!("CPUID 0x40000004 EAX={eax:#x}, bit 2 (remote TLB flush recommended) = 1{dmesg}"),
            ),
            (_, Some(eax)) => (
                "Hyper-V doesn't recommend remote TLB flush hypercalls",
                format!("CPUID 0x40000004 EAX={eax:#x}, bit 2 = 0{dmesg}"),
            ),
            _ => (
                "Hyper-V recommendation leaf not readable",
                format!("CPUID max leaf below 0x40000004{dmesg}"),
            ),
        };
        checks.push(check("hyperv_tlb_flush", "Hyper-V TLB flush", Status::Pass, summary).detail(d));
    }

    let input = BackingInput::from_facts(f, &c).set_aside(daemon.static_pool);
    checks.push(hugepages_check(f, &input));
    checks.push(uffd_check(f, input.auto_takes_file_4k()));

    if let Some(t) = thp_check(f, c.env) {
        checks.push(t);
    }
    checks.extend(f.compaction_paused_from.as_deref().map(compaction_check));
    if f.arch == Arch::X86_64 {
        checks.push(msr_reports_check(f, c.env));
    }

    let decision = backing::decide(BackingRequest::Auto, &input);
    let memory_backing = match &decision {
        Ok(d) => {
            checks.push(
                check("memory_backing", "Memory backing", Status::Pass, d.mode.as_str())
                    .detail(d.reason.clone()),
            );
            Some(d.clone())
        }
        Err(e) => {
            let (msg, fix) = match e {
                PropelError::EnvUnsupported { message, remedy } => (message.clone(), remedy.clone()),
                other => (other.to_string(), None),
            };
            let mut ch = check("memory_backing", "Memory backing", Status::Fail, msg);
            ch.fix = fix;
            checks.push(ch);
            None
        }
    };

    checks.push(assets_check(&assets, SETUP));

    let host = DoctorHost {
        os: Os::Linux,
        arch: f.arch.as_str().into(),
        kernel: Some(f.kernel_release.clone()),
        cpu: f.cpu_model.clone(),
        env: Some(c.env),
        evidence: Some(c.evidence),
        hyperv_remote_tlb_flush: c.hyperv_remote_tlb_flush,
        root: f.is_root,
    };
    DoctorReport {
        backend: Some(propel_proto::api::BackendId::Firecracker),
        memory_backing,
        assets: Some(assets),
        facts: Some(f.clone()),
        ..DoctorReport::new(host, checks)
    }
}

/// A host without usable KVM: the gVisor backend runs there, so the KVM, hugepage and
/// userfaultfd checks (Firecracker's) don't decide anything; KVM's absence is a warning.
fn gvisor_report(f: &HostFacts, c: probe::Classification, assets: AssetsStatus) -> DoctorReport {
    let mut kvm = kvm_check(f, Some(c.env));
    // Without KVM: a warning, its fix how to get Firecracker back (gVisor runs here meanwhile).
    // With KVM (root-only for this user included: the daemon is root), gVisor was asked for
    // (`--backend gvisor`).
    let forced = kvm.status != Status::Fail;
    let summary = if forced {
        crate::gvisor::FORCED
    } else {
        kvm.status = Status::Warn;
        kvm.summary = format!("{}: Firecracker can't run here", kvm.summary);
        crate::gvisor::SUMMARY
    };
    let mut checks = vec![
        kvm,
        check("backend", "Backend", Status::Pass, summary)
            .detail("gVisor's runsc (systrap): sandboxes restore from checkpoints; every instance holds all of its memory"),
        check(
            "environment",
            "Environment",
            Status::Pass,
            env_label(c.env),
        )
        .detail(c.evidence.clone()),
        check("memory_backing", "Memory backing", Status::Pass, propel_proto::api::MemoryBacking::Memfd.as_str())
            .detail(summary),
    ];
    // Where KVM works a plain `setup` installs Firecracker: gVisor has to be asked for there too.
    checks.push(assets_check(
        &assets,
        if forced {
            "sudo propel-engine setup --backend gvisor"
        } else {
            SETUP
        },
    ));
    let host = DoctorHost {
        os: Os::Linux,
        arch: f.arch.as_str().into(),
        kernel: Some(f.kernel_release.clone()),
        cpu: f.cpu_model.clone(),
        env: Some(c.env),
        evidence: Some(c.evidence),
        hyperv_remote_tlb_flush: c.hyperv_remote_tlb_flush,
        root: f.is_root,
    };
    DoctorReport {
        backend: Some(propel_proto::api::BackendId::Gvisor),
        memory_backing: Some(BackingDecision::only(
            propel_proto::api::MemoryBacking::Memfd,
            summary,
        )),
        assets: Some(assets),
        facts: Some(f.clone()),
        ..DoctorReport::new(host, checks)
    }
}

/// What installs the runtime assets `auto` picks.
const SETUP: &str = "sudo propel-engine setup";
/// The same on a Mac.
const MAC_SETUP: &str = "propel-engine setup";

/// The runtime assets' check; `setup` is the command that installs them.
fn assets_check(assets: &AssetsStatus, setup: &str) -> Check {
    let a = match assets.state {
        AssetsState::Installed => check("assets", "Runtime assets", Status::Pass, assets.summary.clone()),
        AssetsState::Missing => check("assets", "Runtime assets", Status::Fail, "not installed").fix(setup),
        AssetsState::Outdated => check(
            "assets",
            "Runtime assets",
            Status::Fail,
            "out of date for this propel-engine build",
        )
        .fix(setup),
        AssetsState::DevBuild => {
            check("assets", "Runtime assets", Status::Warn, assets.summary.clone()).fix("cargo xtask dist")
        }
    };
    match &assets.detail {
        Some(d) => a.detail(d.clone()),
        None => a,
    }
}

/// What Propel needs of a Mac itself: `serve` refuses one without ([`require_mac`]).
/// `vms`: [`crate::macos::hypervisor`].
fn mac_requirements(m: &MacFacts, vms: bool) -> [Check; 3] {
    let chip = m.chip.as_deref().unwrap_or("unknown CPU");
    let apple = m.chip.as_deref().and_then(macos::apple_chip_generation);
    let chip = match apple {
        Some(_) => check("apple_silicon", "Apple silicon", Status::Pass, chip.to_owned()),
        None => check(
            "apple_silicon",
            "Apple silicon",
            Status::Fail,
            format!("{chip}: Propel on macOS needs Apple silicon"),
        )
        .fix("use a Linux host with KVM"),
    };
    let version = m.macos_version.as_deref();
    let system = match version.and_then(macos::parse_version) {
        Some(v) if v >= macos::MIN_MACOS => check(
            "macos",
            "macOS",
            Status::Pass,
            version.unwrap_or_default().to_owned(),
        ),
        _ => check(
            "macos",
            "macOS",
            Status::Fail,
            format!(
                "macOS {}: Propel needs macOS {} or later",
                version.unwrap_or("of an unknown version"),
                macos::MIN_MACOS.0
            ),
        )
        .fix("update macOS (System Settings → General → Software Update)"),
    };
    let hypervisor = if vms {
        check(
            "hypervisor",
            "Virtual machines",
            Status::Pass,
            "Propel's own microVMs (Hypervisor.framework)",
        )
    } else {
        check(
            "hypervisor",
            "Virtual machines",
            Status::Fail,
            "this Mac runs no virtual machines (is it one itself?)",
        )
        .fix("run Propel on the Mac that hosts it")
    };
    [chip, system, hypervisor]
}

/// Refuses a Mac on which Propel can't run ([`crate::macos::hypervisor`]: `vms`).
pub fn require_mac(m: &MacFacts, vms: bool) -> crate::Result<()> {
    let missing = mac_requirements(m, vms)
        .into_iter()
        .find(|c| c.status == Status::Fail);
    match missing {
        None => Ok(()),
        Some(c) => Err(crate::PropelError::EnvUnsupported {
            message: c.summary,
            remedy: c.fix,
        }),
    }
}

/// What a server or two take of the disk.
const SERVERS_DISK: u64 = 4 << 30;

/// The macOS report: what Propel needs of a Mac ([`mac_requirements`]), and what it has here: the
/// e2fsprogs (and what became of Propel's own, `installed`), the disk of the daemon's home, its runtime
/// assets. The CLI adds the daemon's own row.
pub fn macos_report(
    m: &MacFacts,
    vms: bool,
    e2fsprogs: Option<&crate::tool::Source>,
    installed: Option<&crate::assets::installed::InstalledE2fsprogs>,
    disk: Option<crate::snapshots::hot::FsSpace>,
    assets: AssetsStatus,
) -> DoctorReport {
    let mut checks = Vec::from(mac_requirements(m, vms));
    let missing = installed.and_then(|e| Some((&e.version, e.missing.as_ref()?)));
    checks.push(match e2fsprogs {
        Some(s) if let Some((version, why)) = missing => check(
            "e2fsprogs",
            "e2fsprogs",
            Status::Warn,
            format!("{s}, not Propel's own {version}: {why}"),
        )
        .detail(s.dir().display().to_string())
        .fix(MAC_SETUP),
        Some(s) => {
            check("e2fsprogs", "e2fsprogs", Status::Pass, s.to_string()).detail(s.dir().display().to_string())
        }
        None => check(
            "e2fsprogs",
            "e2fsprogs",
            Status::Fail,
            "none: servers' disks are made with them",
        )
        .fix(MAC_SETUP),
    });
    if let Some(s) = disk {
        // With less, a server's saved memory is dropped to make room before long.
        let kept_free = crate::daemon::keeper::Limits::of_disk(s.total).reserve;
        let (status, what) = if s.free < kept_free + SERVERS_DISK {
            (Status::Warn, ": little for servers, whose memory is kept on disk")
        } else {
            (Status::Pass, "")
        };
        let gib = s.free >> 30;
        checks.push(check("disk", "Disk", status, format!("{gib} GiB free{what}")));
    }
    checks.push(assets_check(&assets, MAC_SETUP));
    let host = DoctorHost {
        os: Os::Macos,
        arch: std::env::consts::ARCH.into(),
        kernel: None,
        cpu: m.chip.clone(),
        env: None,
        evidence: None,
        hyperv_remote_tlb_flush: None,
        root: false,
    };
    DoctorReport {
        backend: Some(propel_proto::api::BackendId::Hvf),
        assets: Some(assets),
        macos: Some(m.clone()),
        ..DoctorReport::new(host, checks)
    }
}

/// The Windows client's requirements (spec §5.6): Windows 11 on x86_64 and WSL ≥ 2.0; the
/// bridge's rows (the distro, its daemon and backend) are added by the CLI.
pub fn windows_report(w: &crate::windows::WinFacts) -> DoctorReport {
    use crate::windows::{self as win, MIN_WIN11_BUILD, MIN_WSL, MIN_WSL2_BUILD};
    let mut checks = Vec::new();
    let build = w.windows_version.as_deref().and_then(win::build_of);
    checks.push(match (build, w.windows_version.as_deref()) {
        (Some(b), Some(v)) if b >= MIN_WIN11_BUILD => {
            check("windows", "Windows", Status::Pass, format!("Windows 11 ({v})"))
        }
        (Some(b), Some(v)) if b >= MIN_WSL2_BUILD => check(
            "windows",
            "Windows",
            Status::Warn,
            format!("Windows 10 ({v}): WSL2 has no nested virtualization here, so the daemon runs gVisor"),
        )
        .detail("Firecracker in WSL2 needs /dev/kvm, which Windows 11 gives WSL2 (nestedVirtualization=true in .wslconfig). gVisor has no page sharing (~1.5 GiB per Paper instance).")
        .fix("upgrade to Windows 11 for Firecracker"),
        (_, v) => check(
            "windows",
            "Windows",
            Status::Fail,
            format!(
                "{}: WSL2 needs Windows 10 build {MIN_WSL2_BUILD} or later (Windows 11 for Firecracker)",
                v.unwrap_or("unknown version")
            ),
        )
        .fix("update Windows (Settings → Windows Update)"),
    });
    let native = w.native_arch.as_deref().unwrap_or(&w.arch);
    checks.push(if w.arch == "x86_64" && native == "x86_64" {
        check("x86_64", "x86_64", Status::Pass, "x86_64")
    } else if w.arch == "x86_64" {
        // Windows on Arm runs this x86_64 propel-engine.exe emulated, but its WSL2 runs arm64
        // Linux.
        check(
            "x86_64",
            "x86_64",
            Status::Fail,
            format!(
                "Windows on {native}: this x86_64 propel-engine.exe runs emulated, and WSL2 here runs {native} Linux, which the x86_64 daemon Propel installs can't"
            ),
        )
        .fix("use an x86_64 Windows PC, a Mac, or a Linux host with KVM")
    } else {
        check(
            "x86_64",
            "x86_64",
            Status::Fail,
            format!("{}: the daemon Propel installs into WSL2 is x86_64-only", w.arch),
        )
        .fix("use an x86_64 Windows PC, a Mac, or a Linux host with KVM")
    });
    let v = w.wsl.as_deref().and_then(win::wsl_version);
    checks.push(match (v, w.wsl.as_deref()) {
        (Some(v), Some(s)) if v >= MIN_WSL => check("wsl", "WSL", Status::Pass, s.to_owned()),
        (Some(_), Some(s)) => check(
            "wsl",
            "WSL",
            Status::Fail,
            format!("{s}: Propel needs WSL {}.{} or later", MIN_WSL.0, MIN_WSL.1),
        )
        .fix("wsl --update"),
        (None, Some(s)) => check(
            "wsl",
            "WSL",
            Status::Fail,
            format!(
                "can't read the WSL version from {s:?}; Propel needs WSL {}.{} or later",
                MIN_WSL.0, MIN_WSL.1
            ),
        )
        .fix("wsl --update"),
        (_, None) if w.wsl_exe => check(
            "wsl",
            "WSL",
            Status::Fail,
            "WSL is not installed (or is the old inbox WSL without `wsl --version`)",
        )
        .fix("wsl --install --no-distribution (as administrator), reboot, then `propel-engine setup`"),
        (_, None) => check("wsl", "WSL", Status::Fail, "wsl.exe is not available")
            .fix("enable the Windows Subsystem for Linux: wsl --install --no-distribution (as administrator), then reboot"),
    });
    let host = DoctorHost {
        os: Os::Windows,
        arch: w.arch.clone(),
        kernel: w.windows_version.clone(),
        cpu: None,
        env: None,
        evidence: None,
        hyperv_remote_tlb_flush: None,
        root: false,
    };
    DoctorReport {
        windows: Some(w.clone()),
        ..DoctorReport::new(host, checks)
    }
}

#[cfg(test)]
mod tests;
