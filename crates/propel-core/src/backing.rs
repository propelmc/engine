//! Memory-backing decision (spec §6.2): decided once at daemon start from the host probe, then
//! fixed for the daemon's lifetime, but for the snapshots and servers that the host can't make enough 2 MiB
//! pages for later ([`BackingDecision::first_or`]). Pure, so every row of the decision table is a unit test.
//!
//! ```text
//! auto: bare metal, tmpfs files can be in 2 MiB pages, no static pool → file-4k
//!       else hugetlb usable and the pool holds 1 hot snapshot + 1 instance → hugetlb-2m
//!       else apple-vz-nested                                          → env_unsupported
//!       else userfaultfd usable                                       → uffd-4k
//!       else                                                          → env_unsupported
//! file-4k asked for explicitly is allowed only on bare-metal and kvm-nested hosts that don't
//! advertise Hyper-V remote TLB flush (spec §6.2).
//! ```
//!
//! With `file-4k` a server copies the 4 KiB it writes to, with `hugetlb-2m` the 2 MiB around it: an idle
//! server then has a fraction of the memory to itself. The file they share still has to be in 2 MiB pages,
//! or each server maps all of it 4 KiB at a time. In a VM each small copy is work for both hypervisors,
//! which makes a start take seconds: `auto` never takes it there.
//!
//! It is about the snapshots' memory that many instances share. Memory of a guest's own (a boot's, a
//! wake's, and uffd-4k's) is ordinary memory, and gets its 2 MiB pages from the kernel one by one
//! ([`GuestPages`]).

use crate::PropelError;
use crate::probe::{Classification, EnvClass, HostFacts, THP_SHMEM_SYSFS, UffdFacts, sysfs_choice};
use serde::{Deserialize, Serialize};
use std::time::Duration;

pub use propel_proto::api::MemoryBacking;

/// `--memory-backing`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BackingRequest {
    Auto,
    Hugetlb,
    Uffd,
    #[serde(rename = "file-4k")]
    File4k,
}

/// Size of one hugetlb page.
pub const HUGEPAGE_MIB: u64 = 2;
/// Pages kept above the reservation when growing the pool (spec §3.3).
pub const POOL_SLACK_PAGES: u64 = 64;

/// Hugetlb pages one guest of `memory_mib` needs.
pub fn pages_for(memory_mib: u64) -> u64 {
    memory_mib.div_ceil(HUGEPAGE_MIB)
}

/// Pages for one hot snapshot plus one instance of the default recipe size: the bar `auto` sets for
/// hugetlb-2m. Pages Propel's own hot snapshots already hold count towards it
/// ([`BackingInput::hot_pages`]). Without the slack the pool grows with, which a restore does without
/// too when it can't be had ([`crate::hugepool::ensure_usable`]).
pub fn min_pool_pages() -> u64 {
    2 * pages_for(crate::recipe::DEFAULT_MEMORY_MIB.into())
}

/// The pages the probe's trial asks for: [`min_pool_pages`] with the slack.
pub fn trial_pool_pages() -> u64 {
    min_pool_pages() + POOL_SLACK_PAGES
}

/// Pages one instance of the default recipe size takes: what must be free beyond the hot snapshots for
/// a restore to be admitted, which does without the slack where it can't be had. The daemon makes this
/// much room at start by evicting hot tiers that have a disk tier to re-warm from.
pub fn instance_pool_pages() -> u64 {
    pages_for(crate::recipe::DEFAULT_MEMORY_MIB.into())
}

/// The free pages the probe's trial grows the pool for: what [`trial_pool_pages`] still needs
/// beyond the `hot` pages Propel's hot snapshots hold, but never less than `floor` (one
/// instance's room), so a restart with hot snapshots in place still learns whether one more
/// restore fits.
pub fn trial_pages(need: u64, hot: u64, floor: u64) -> u64 {
    need.saturating_sub(hot).max(floor.min(need))
}

/// Whether this environment has no fallback from hugetlb-2m: 4 KiB guest memory stalls for
/// minutes on Apple nested KVM, and uffd-4k is unproven there.
pub fn hugetlb_required(env: EnvClass) -> bool {
    env == EnvClass::AppleVzNested
}

/// Whether a guest on 4 KiB pages is slow here: where KVM is nested, the first touch of each may trap to
/// the hypervisor below, all of which together can take minutes (`thp`'s module doc). Hyper-V is the
/// exception: a guest's start takes 0.3 s with small pages there, and 0.5 s with huge ones.
pub fn small_pages_slow(env: EnvClass) -> bool {
    !matches!(env, EnvClass::BareMetal | EnvClass::HypervNested)
}

/// What a block of 2 MiB in small pages costs a guest's start where they are slow ([`small_pages_slow`]): 512
/// first touches of 42 µs each, which is what they take on one CPU.
pub const SMALL_BLOCK: Duration = Duration::from_millis(21);

/// What it costs the start of a guest that too little of the host's free memory is in pieces of 2 MiB.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Shortage {
    /// How long the guest waited while the host made room, from the first block on that it had none for.
    pub held: Duration,
    /// How much longer its start takes for what is still in small pieces.
    pub missing: Duration,
}

impl Shortage {
    /// What nobody notices isn't said.
    const SAID_FROM: Duration = Duration::from_secs(2);

    /// The most it can be for a guest of `bytes`: a guest is held only as long as that gains it more than it
    /// takes.
    pub fn worst(bytes: u64) -> Shortage {
        let blocks = u32::try_from(bytes / (HUGEPAGE_MIB << 20)).unwrap_or(u32::MAX);
        Shortage {
            held: Duration::ZERO,
            missing: SMALL_BLOCK.saturating_mul(blocks),
        }
    }

    /// How much longer the start takes in all.
    pub fn longer(&self) -> Duration {
        self.held + self.missing
    }

    /// How long a start may take that gets `allowed` on any other host: what this one costs it isn't the
    /// server's fault, and may be twice that on a busy one.
    pub fn allow(&self, allowed: Duration) -> Duration {
        allowed + 2 * self.longer()
    }

    /// That it takes longer, for whoever waits for the server. Not how much: one host takes half of
    /// [`Shortage::longer`], another three times as long.
    pub fn line(&self) -> Option<&'static str> {
        (self.longer() >= Shortage::SAID_FROM).then_some(
            "this start takes longer than usual: the host has enough free memory, but only in small pieces, and a \
             server starts slower on those",
        )
    }
}

/// What the probe learned about the pool's capacity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PoolMeasure {
    /// No trial (not root): assumed sufficient, the daemon grows it at start.
    Unmeasured,
    /// The trial was attempted and failed: capacity unknown, so never assumed.
    Failed(String),
    /// Pages free at the trial's peak.
    Free(u64),
}

/// Whether userfaultfd can serve faults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UffdUse {
    Usable,
    /// Denied to this user but not to root (`vm.unprivileged_userfaultfd=0`): the daemon runs as root.
    RootOnly,
    Unavailable,
}

/// The pages a guest's own memory gets where it matters ([`small_pages_slow`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestPages {
    /// It doesn't, or this isn't known.
    Any,
    /// 2 MiB, as far as the host has memory free in one piece.
    Huge,
    /// 4 KiB, on whatever memory.
    Small { why: &'static str, fix: &'static str },
}

/// Makes the kernel back memory with 2 MiB pages unasked: now, and for every boot.
pub const THP_FIX: &str = "echo always | sudo tee /sys/kernel/mm/transparent_hugepage/enabled; to keep it, boot with transparent_hugepage=always";

impl GuestPages {
    pub fn of(f: &HostFacts, env: EnvClass) -> GuestPages {
        if !small_pages_slow(env) {
            return GuestPages::Any;
        }
        match (f.thp_aligned, f.thp_collapse) {
            _ if f.thp_size.is_some_and(|s| s != HUGEPAGE_MIB << 20) => GuestPages::Small {
                why: "a huge page of this kernel isn't 2 MiB",
                fix: "run a kernel with pages of 4 KiB on this machine, or Propel on one that isn't a VM",
            },
            (None, Some(false)) if f.thp.is_none() => GuestPages::Small {
                why: "this kernel has no transparent huge pages",
                fix: "run one that has (CONFIG_TRANSPARENT_HUGEPAGE), or Propel on a machine that isn't a VM",
            },
            (Some(false), _) => GuestPages::Small {
                why: "this kernel puts a guest's memory on no 2 MiB boundary (Linux does since 6.7)",
                fix: "run Linux 6.7 or newer on this machine, or Propel on one that isn't a VM",
            },
            (_, Some(true)) => GuestPages::Huge,
            (_, Some(false)) if !thp_always(f.thp.as_deref()) => GuestPages::Small {
                why: "transparent huge pages aren't `always`, and this kernel makes none when asked (Linux does \
                      since 6.1)",
                fix: THP_FIX,
            },
            _ => GuestPages::Any,
        }
    }
}

/// Whether the kernel can put a tmpfs file into 2 MiB pages: its huge pages are 2 MiB, and its setting
/// for those of tmpfs is there and isn't `deny`. Which files get them, the mount says
/// ([`crate::snapshots::hot::SHM_MAPPED`]).
pub fn tmpfs_huge(f: &HostFacts) -> bool {
    f.thp_size.is_none_or(|s| s == HUGEPAGE_MIB << 20)
        && f.thp_shmem
            .as_deref()
            .and_then(sysfs_choice)
            .is_some_and(|c| c != "deny")
}

/// The facts the decision reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackingInput {
    pub env: EnvClass,
    pub hyperv_remote_tlb_flush: bool,
    /// [`tmpfs_huge`].
    pub tmpfs_huge: bool,
    /// The kernel makes 2 MiB pages when asked (`MADV_COLLAPSE`, Linux 6.1): without that most of a file
    /// that was just written stays in small ones ([`crate::snapshots::hot::huge`]).
    pub collapses: bool,
    /// The 2 MiB pool was set aside for Propel (`--hugepages static`): no fact of the host's, so whoever
    /// knows says so ([`BackingInput::set_aside`]).
    pub static_pool: bool,
    /// hugetlbfs is registered and the 2 MiB pool exists.
    pub hugetlb_available: bool,
    pub pool: PoolMeasure,
    pub need_pages: u64,
    /// Pages Propel's own hot snapshots hold: they count towards `need_pages` (they hold a
    /// snapshot already), on top of what the pool could free.
    pub hot_pages: u64,
    pub uffd: UffdUse,
    pub guest_pages: GuestPages,
}

impl BackingInput {
    pub fn from_facts(f: &HostFacts, c: &Classification) -> Self {
        let h = &f.hugetlb;
        let pool = match (&h.trial_error, &h.trial) {
            (Some(e), _) => PoolMeasure::Failed(e.clone()),
            (None, Some(t)) => PoolMeasure::Free(t.free_after),
            (None, None) => PoolMeasure::Unmeasured,
        };
        let uffd = match f.uffd {
            UffdFacts::Ok { .. } => UffdUse::Usable,
            UffdFacts::Denied { .. } if !f.is_root => UffdUse::RootOnly,
            _ => UffdUse::Unavailable,
        };
        BackingInput {
            env: c.env,
            hyperv_remote_tlb_flush: c.hyperv_remote_tlb_flush == Some(true),
            tmpfs_huge: tmpfs_huge(f),
            collapses: f.thp_collapse == Some(true),
            static_pool: false,
            hugetlb_available: h.fs_listed && h.sysfs_2m,
            pool,
            need_pages: min_pool_pages(),
            hot_pages: h.propel_hot_pages.unwrap_or(0),
            uffd,
            guest_pages: GuestPages::of(f, c.env),
        }
    }

    /// The same with the 2 MiB pool set aside for Propel, or not.
    pub fn set_aside(self, static_pool: bool) -> Self {
        BackingInput { static_pool, ..self }
    }

    /// Whether `auto` takes `file-4k`: on bare metal, once the file that servers share can be in 2 MiB
    /// pages, all of it. Not beside a pool set aside for Propel: that memory would lie idle, and servers be
    /// refused for want of it. Asks for nothing the pool's trial finds out, so nobody has to run it first.
    pub fn auto_takes_file_4k(&self) -> bool {
        self.env == EnvClass::BareMetal && self.why_not_file_4k().is_none() && file_4k_refusal(self).is_none()
    }

    /// Why `auto` doesn't take `file-4k` where it otherwise would: on bare metal.
    fn why_not_file_4k(&self) -> Option<&'static str> {
        if self.env != EnvClass::BareMetal {
            None
        } else if self.static_pool {
            Some("--hugepages static set this memory aside")
        } else {
            self.small_pages_only()
        }
    }

    /// Why a file on tmpfs isn't in 2 MiB pages here, or not all of it.
    fn small_pages_only(&self) -> Option<&'static str> {
        if !self.tmpfs_huge {
            Some("this kernel puts no tmpfs file into 2 MiB pages")
        } else if !self.collapses {
            Some("this kernel makes no 2 MiB pages when asked (Linux does since 6.1)")
        } else {
            None
        }
    }

    /// Whether a restore through userfaultfd gets its memory in blocks of 2 MiB, each a huge page: where
    /// small ones are slow and the kernel can make huge ones.
    pub fn huge_blocks(&self) -> bool {
        self.uffd != UffdUse::Unavailable && self.guest_pages == GuestPages::Huge
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackingDecision {
    pub mode: MemoryBacking,
    /// One sentence: why this mode (`Health.memory_backing.reason`).
    pub reason: String,
    pub warnings: Vec<String>,
    /// What a snapshot or a server gets instead where the 2 MiB pool can't grow for it although the memory
    /// is there ([`BackingDecision::first_or`]). `None`: it is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<MemoryBacking>,
    /// What to do about such a refusal, for whom it is one: the end of its message, for nobody else.
    #[serde(skip)]
    pub way_out: Option<String>,
}

/// What it costs a server to be in small pages where the daemon has 2 MiB ones, which `auto` chooses in VMs
/// and on old kernels (measured: docs/v0.1-spec.md §6.2).
pub const IN_SMALL_PAGES: &str = "in a VM each start takes about 0.3 s longer then";

/// What a server is on, or is to be, and if that isn't the daemon's backing for want of 2 MiB pages, why
/// ([`propel_proto::api::Instance::memory_backing_reason`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct On {
    pub backing: MemoryBacking,
    pub reason: Option<String>,
}

impl On {
    /// What server `i` is on.
    pub fn of(i: &propel_proto::api::Instance) -> On {
        On {
            backing: i.memory_backing,
            reason: i.memory_backing_reason.clone(),
        }
    }
}

/// Whom a restore is for, by which the backing is chosen that it is tried on first
/// ([`BackingDecision::first`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum For<'a> {
    /// New servers. `in_use`: others run from the snapshot.
    New { in_use: bool },
    /// Servers for which room is held on this backing, before the server ends that has it: one that starts
    /// over, a checkpoint's successor and its forks.
    Held(&'a On),
}

/// Why a server is in small pages whose snapshot is.
pub const ITS_SNAPSHOT: &str = "the host could make too few 2 MiB pages for its snapshot";
/// The same of one in the place of a server that was, which didn't say why.
pub const AS_BEFORE: &str = "the server it follows was in them";

/// Something that has its memory: on which backing, and if that isn't the one it was asked for on, why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Got<T> {
    pub it: T,
    pub on: MemoryBacking,
    /// The pool's refusal ([`crate::hugepool::in_pieces`]).
    pub instead: Option<String>,
}

/// The hot-tier filesystem a restore with `mode` needs: Firecracker maps the file for
/// hugetlb-2m (hugetlbfs) and file-4k (tmpfs); the UFFD handler reads either (`None`).
pub fn hot_need(mode: MemoryBacking) -> Option<crate::manifest::HotKind> {
    match mode {
        MemoryBacking::Hugetlb2m => Some(crate::manifest::HotKind::Hugetlbfs),
        // gVisor restores from the uncompressed checkpoint, a plain file on tmpfs.
        MemoryBacking::File4k | MemoryBacking::Memfd => Some(crate::manifest::HotKind::file()),
        MemoryBacking::Uffd4k => None,
    }
}

impl BackingDecision {
    /// `mode` for the reason `reason`, with nothing else to fall back to.
    pub fn only(mode: MemoryBacking, reason: impl Into<String>) -> BackingDecision {
        BackingDecision {
            mode,
            reason: reason.into(),
            warnings: Vec::new(),
            fallback: None,
            way_out: None,
        }
    }

    /// What a restore is tried on first, from a snapshot whose hot tier is `hot` (if there is one): on this
    /// decision's backing, but for two that are on the [fallback](BackingDecision::fallback) at once.
    ///
    /// - A server that follows one on it. What that one had is all that is sure to be there for it, and in 2 MiB
    ///   pages it counts whole: they may be refused, for a real lack of memory, once the old server is gone.
    /// - One of a snapshot whose hot tier was made in small pages for want of others. To have that in 2 MiB pages
    ///   it is copied, which takes its memory once more: not while it is in use, nor while players wait.
    pub fn first(&self, hot: Option<&crate::manifest::HotKind>, whose: For<'_>) -> On {
        let small = self.moves(hot, self.mode);
        let why = match whose {
            For::Held(was) if Some(was.backing) == self.fallback => {
                Some(was.reason.as_deref().unwrap_or(AS_BEFORE))
            }
            For::Held(_) | For::New { in_use: true } if small => Some(ITS_SNAPSHOT),
            _ => None,
        };
        match self.fallback.zip(why) {
            Some((backing, why)) => On {
                backing,
                reason: Some(why.to_owned()),
            },
            None => On {
                backing: self.mode,
                reason: None,
            },
        }
    }

    /// What servers are tried on first in the place of one on `was`, which ends before they start
    /// (`spawn --replace`), where it would be `first` for others: if that one was on the fallback for want of 2 MiB
    /// pages, they are only for them if there is room for them now (`beside`), beside it. What it leaves may not do.
    pub fn in_place_of(
        &self,
        was: &On,
        first: On,
        beside: &mut dyn FnMut(MemoryBacking) -> crate::Result<()>,
    ) -> crate::Result<On> {
        if was.reason.is_none() || Some(was.backing) != self.fallback || first.backing == was.backing {
            return Ok(first);
        }
        match beside(first.backing) {
            Ok(()) => Ok(first),
            Err(e) if e.code() == propel_proto::ErrorCode::CapacityExhausted => Ok(was.clone()),
            Err(e) => Err(e),
        }
    }

    /// Whether a restore on `on` moves the snapshot's hot tier `hot` out of the small pages that it was made in for
    /// want of others. It is copied, which takes its memory once more, and a server on the
    /// [fallback](BackingDecision::fallback) can have it as it is: nothing is evicted or waited for to do so.
    pub fn moves(&self, hot: Option<&crate::manifest::HotKind>, on: MemoryBacking) -> bool {
        self.fallback.is_some_and(|other| other != on) && hot.is_some_and(|h| *h != hot_kind(on))
    }

    /// [`BackingDecision::first_or`] for the hot tier that `count` servers restore from and those servers with it.
    ///
    /// - Where there aren't 2 MiB pages for all of that, it is enough that there are for one: each of the others is
    ///   let in by itself later, on small pages if need be.
    /// - Where one that is there (`hot`) would be [moved](BackingDecision::moves), any lack of room for that will do
    ///   to leave it: beside it the servers may well fit. It is asked for after the refusal, as another start of the
    ///   same may have made it while this one waited for that.
    pub fn first_or_for<T>(
        &self,
        first: MemoryBacking,
        hot: &dyn Fn() -> Option<crate::manifest::HotKind>,
        count: u32,
        take: &mut dyn FnMut(MemoryBacking, u32) -> crate::Result<T>,
    ) -> crate::Result<Got<T>> {
        let falls_back = self.fallback.is_some_and(|on| on != first);
        self.first_or_if(
            first,
            &|e| match crate::hugepool::in_pieces(e) {
                None if e.code() == propel_proto::ErrorCode::CapacityExhausted => {
                    self.moves(hot().as_ref(), first).then(|| ITS_SNAPSHOT.to_owned())
                }
                why => why,
            },
            &mut |on| match take(on, count) {
                Err(e) if falls_back && count > 1 && crate::hugepool::in_pieces(&e).is_some() => take(on, 1),
                r => r,
            },
        )
    }

    /// What `take` gets on `first`, or where the 2 MiB pool can't grow for that although the memory is
    /// there, on the [fallback](BackingDecision::fallback). Every other refusal stays one, a real lack of
    /// memory first of all: that is waited out, or told, as without a fallback. So is what the fallback is
    /// refused for.
    ///
    /// It is for one snapshot, or for one server: the next is tried on `first` again.
    pub fn first_or<T>(
        &self,
        first: MemoryBacking,
        take: &mut dyn FnMut(MemoryBacking) -> crate::Result<T>,
    ) -> crate::Result<Got<T>> {
        self.first_or_if(first, &crate::hugepool::in_pieces, take)
    }

    /// [`BackingDecision::first_or`] for the refusals that `why` says one falls back for, and why that is.
    fn first_or_if<T>(
        &self,
        first: MemoryBacking,
        why: &dyn Fn(&crate::PropelError) -> Option<String>,
        take: &mut dyn FnMut(MemoryBacking) -> crate::Result<T>,
    ) -> crate::Result<Got<T>> {
        let e = match take(first) {
            Err(e) => e,
            Ok(it) => {
                return Ok(Got {
                    it,
                    on: first,
                    instead: None,
                });
            }
        };
        let Some(why) = why(&e) else {
            return Err(e);
        };
        match self.fallback.filter(|on| *on != first) {
            Some(on) => Ok(Got {
                it: take(on)?,
                on,
                instead: Some(why),
            }),
            None => Err(match &self.way_out {
                Some(way_out) => e.noting(way_out),
                None => e,
            }),
        }
    }

    /// The hot tier snapshots are kept on under this backing ([`hot_kind`]).
    pub fn hot_kind(&self) -> crate::manifest::HotKind {
        hot_kind(self.mode)
    }
}

/// The hot tier a snapshot is kept on for restores with `mode`: hugetlbfs for 2 MiB hugepages, a plain
/// file otherwise.
pub fn hot_kind(mode: MemoryBacking) -> crate::manifest::HotKind {
    hot_need(mode).unwrap_or(crate::manifest::HotKind::file())
}

/// For whoever asked for hugetlb-2m where `auto` has something to fall back to.
const WITH_AUTO: &str = "with --memory-backing auto the daemon uses 4 KiB pages then";

const STALL: &str = "4 KiB copy-on-write memory turns into remote TLB flushes there (10–44 s stalls)";

fn unsupported(message: impl Into<String>, remedy: impl Into<String>) -> PropelError {
    PropelError::EnvUnsupported {
        message: message.into(),
        remedy: Some(remedy.into()),
    }
}

/// Why file-4k is refused here, if it is: only bare metal and KVM nesting without the Hyper-V
/// enlightenment are measured safe (on the latter it is slow all the same: [`file_4k_warning`]).
fn file_4k_refusal(i: &BackingInput) -> Option<String> {
    if matches!(i.env, EnvClass::HypervNested | EnvClass::AppleVzNested) {
        Some(format!("{}: {STALL}", i.env))
    } else if i.hyperv_remote_tlb_flush {
        Some(format!("a host advertising Hyper-V remote TLB flush: {STALL}"))
    } else if matches!(i.env, EnvClass::BareMetal | EnvClass::KvmNested) {
        None
    } else {
        Some(format!(
            "{}: 4 KiB copy-on-write memory is measured safe only on bare-metal and kvm-nested hosts",
            i.env
        ))
    }
}

/// What whoever asks for file-4k should know of this host, where it is allowed but does badly.
fn file_4k_warning(i: &BackingInput) -> Option<String> {
    if i.env != EnvClass::BareMetal {
        return Some(format!(
            "file-4k is slow where KVM is nested: each 4 KiB a server copies is work for both hypervisors, and a \
             start takes seconds; prefer --memory-backing auto on {}",
            i.env
        ));
    }
    i.small_pages_only().map(|why| {
        let setting = match i.tmpfs_huge {
            true => String::new(),
            false => format!(" ({THP_SHMEM_SYSFS} is missing or says deny)"),
        };
        format!("{why}{setting}: servers map a snapshot's memory 4 KiB at a time, which is slower")
    })
}

/// Whether hugetlb-2m can serve, and if not, why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HugetlbVerdict {
    Ok(String),
    /// hugetlbfs is missing, or the pool's capacity is unknown.
    Unavailable(String),
    /// The pool can't hold the working set.
    Short {
        /// Pages free at the trial's peak plus those Propel's hot snapshots hold.
        free: u64,
        reason: String,
    },
}

/// `, and Propel's hot snapshots hold N` when they hold any.
fn hot_note(hot: u64) -> String {
    if hot == 0 {
        String::new()
    } else {
        format!(" (plus {hot} held by Propel's hot snapshots)")
    }
}

pub fn hugetlb_verdict(i: &BackingInput) -> HugetlbVerdict {
    if !i.hugetlb_available {
        return HugetlbVerdict::Unavailable("hugetlbfs with 2 MiB pages is not available".into());
    }
    match &i.pool {
        PoolMeasure::Failed(e) => {
            HugetlbVerdict::Unavailable(format!("the 2 MiB pool couldn't be trial-grown ({e})"))
        }
        PoolMeasure::Free(p) if p + i.hot_pages < i.need_pages => HugetlbVerdict::Short {
            free: p + i.hot_pages,
            reason: format!(
                "only {p} 2 MiB pages could be freed{} of the {} one snapshot + one instance need",
                hot_note(i.hot_pages),
                i.need_pages
            ),
        },
        PoolMeasure::Free(p) => HugetlbVerdict::Ok(format!(
            "hugetlbfs available; {p} 2 MiB pages free after growing the pool{}",
            hot_note(i.hot_pages)
        )),
        PoolMeasure::Unmeasured => {
            HugetlbVerdict::Ok("hugetlbfs available (pool size not measured without root)".into())
        }
    }
}

pub fn decide(req: BackingRequest, i: &BackingInput) -> Result<BackingDecision, PropelError> {
    let ok = |mode, mut reason: String, mut warnings: Vec<String>| {
        if let GuestPages::Small { why, fix } = i.guest_pages {
            reason.push_str("; boots and wakes get only small pages, which nested KVM is slow with");
            warnings.push(format!("starts can take minutes: KVM is nested and {why}; {fix}"));
        }
        Ok(BackingDecision {
            mode,
            reason,
            warnings,
            fallback: None,
            way_out: None,
        })
    };
    // A pool set aside for Propel never grows: what it lacks isn't in pieces, but taken.
    let falls_back = i.uffd != UffdUse::Unavailable && !i.static_pool && !hugetlb_required(i.env);
    let uffd_pages = match i.huge_blocks() {
        true => "userfaultfd with 2 MiB pages as far as the host has them",
        false => "userfaultfd with 4 KiB pages",
    };
    let uffd_note = match i.uffd {
        UffdUse::RootOnly => " (root-only here; the daemon runs as root)",
        _ => "",
    };
    let uffd_ok = i.uffd != UffdUse::Unavailable;
    let verdict = hugetlb_verdict(i);
    match req {
        BackingRequest::Auto if i.auto_takes_file_4k() => ok(
            MemoryBacking::File4k,
            "bare metal, and tmpfs files can be in 2 MiB pages: servers share the snapshot's file and copy 4 KiB \
             at a time"
                .into(),
            vec![],
        ),
        BackingRequest::Auto => {
            let noting = |reason: String| match i.why_not_file_4k() {
                Some(why) => format!("{reason}; not file-4k: {why}"),
                None => reason,
            };
            let why = match verdict {
                HugetlbVerdict::Ok(reason) => {
                    return ok(MemoryBacking::Hugetlb2m, noting(reason), vec![]).map(|d| BackingDecision {
                        fallback: falls_back.then_some(MemoryBacking::Uffd4k),
                        ..d
                    });
                }
                HugetlbVerdict::Unavailable(why) | HugetlbVerdict::Short { reason: why, .. } => why,
            };
            if hugetlb_required(i.env) {
                Err(unsupported(
                    format!(
                        "2 MiB hugepages are required on Apple nested KVM ({why}); 4 KiB memory stalls for over 9.5 minutes there"
                    ),
                    "give this VM 6 GiB of memory or more (the 2 MiB pool of one instance takes 4), then retry",
                ))
            } else if uffd_ok {
                ok(
                    MemoryBacking::Uffd4k,
                    noting(format!("{why}; falling back to {uffd_pages}{uffd_note}")),
                    vec![],
                )
            } else {
                Err(unsupported(
                    format!("no usable memory backing: {why}, and userfaultfd is unavailable"),
                    "run the daemon as root on a kernel with hugetlbfs or userfaultfd",
                ))
            }
        }
        BackingRequest::Hugetlb => match verdict {
            HugetlbVerdict::Ok(reason) => {
                ok(MemoryBacking::Hugetlb2m, reason, vec![]).map(|d| BackingDecision {
                    way_out: falls_back.then(|| WITH_AUTO.to_owned()),
                    ..d
                })
            }
            HugetlbVerdict::Short { free, .. } => Err(PropelError::CapacityExhausted {
                unit: "pages".into(),
                resource: "hugepages".into(),
                need: i.need_pages,
                available: free,
                retry_after_s: propel_proto::error::DEFAULT_RETRY_AFTER_S,
            }),
            HugetlbVerdict::Unavailable(why) => Err(unsupported(
                format!("--memory-backing hugetlb: {why}"),
                "use --memory-backing auto, or enable hugetlbfs (CONFIG_HUGETLBFS)",
            )),
        },
        BackingRequest::Uffd => {
            if hugetlb_required(i.env) {
                Err(unsupported(
                    "--memory-backing uffd is refused on apple-vz-nested: 4 KiB guest memory is unproven on Apple nested KVM",
                    "use --memory-backing auto (hugetlb-2m)",
                ))
            } else if !uffd_ok {
                Err(unsupported(
                    "--memory-backing uffd: userfaultfd is unavailable",
                    "run the daemon as root, or use --memory-backing auto",
                ))
            } else {
                ok(
                    MemoryBacking::Uffd4k,
                    format!("{uffd_pages} (requested){uffd_note}"),
                    vec![],
                )
            }
        }
        BackingRequest::File4k => match file_4k_refusal(i) {
            Some(why) => Err(unsupported(
                format!("--memory-backing file-4k is refused on {why}"),
                "use --memory-backing auto",
            )),
            None => ok(
                MemoryBacking::File4k,
                "servers share the snapshot's file and copy 4 KiB at a time (requested)".into(),
                file_4k_warning(i).into_iter().collect(),
            ),
        },
    }
}

/// THP is `always` — required for the cold boot on apple-vz-nested (spec §6.1).
pub fn thp_always(raw: Option<&str>) -> bool {
    raw.and_then(sysfs_choice) == Some("always")
}

#[cfg(test)]
mod tests;
